//! The agent's own telemetry, exported to Traceway over OTLP/HTTP.
//!
//! Three signals, so a production run can be reconstructed afterwards:
//! - traces: one trace per job (a Traceway Task with a span per phase and
//!   per subprocess), sampled poll cycles, and the coding tool's conversation
//!   as GenAI spans (Traceway AI Traces, see `genai`);
//! - logs: every `tracing` line, carrying the trace id of the job or poll
//!   that wrote it;
//! - issues: errors recorded as `exception` events on the span where they
//!   happened, plus panics and worker crashes.
//!
//! Telemetry never fails or stalls the work. Spans and logs go through
//! bounded queues to a background thread, exports time out, and everything
//! here is a no-op when the config has no `telemetry` section.

mod claude_stream;
mod codex_stream;
mod config;
#[cfg(test)]
mod contract_tests;
mod export;
pub mod genai;
pub use codex_stream::tool_of as codex_tool;
mod recorder;
mod scope;
#[cfg(test)]
pub(crate) mod testing;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer, TracerProvider as _};
use opentelemetry::{Context, KeyValue, Value};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{Compression, Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{BatchLogProcessor, SdkLoggerProvider};
use opentelemetry_sdk::trace::{BatchSpanProcessor, SdkTracer, SdkTracerProvider};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;

pub use config::TelemetryConfig;
pub use genai::RunFailure;
pub use recorder::RecorderHandle;
pub use scope::{JobMeta, JobScope, PollScope, ProcSpan};

use crate::agent::AgentFailure;
use crate::exec::{head, tail};
use crate::job::{JobCtx, ResolvedProject};
use crate::traceway::sources::Notification;

/// One export request may take this long, retries included.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the last flush may take when the process exits. A job's model
/// calls are exported at its end, so `--once` needs room for them.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_QUEUED_SPANS: usize = 8192;
const MAX_QUEUED_LOGS: usize = 4096;
/// Spans per request. `SizeCappedExporter` splits further by bytes.
const MAX_SPANS_PER_BATCH: usize = 256;
const SCHEDULED_DELAY: Duration = Duration::from_secs(2);
/// Hard cap passed to the exporter. Traceway's own limit is 10 MB.
const MAX_REQUEST_BYTES: usize = 9 * 1024 * 1024;
const REDACTED: &str = "[redacted-telemetry-token]";

/// Environment variables the OTLP exporter would read. The config file is
/// the only source of the endpoint and the token, so these are removed: a
/// stray `OTEL_EXPORTER_OTLP_HEADERS` must not replace the token, and no
/// child process needs them.
const OTLP_ENV: &[&str] = &[
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TIMEOUT",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
    "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
    "OTEL_EXPORTER_OTLP_LOGS_COMPRESSION",
];

static PIPELINE: OnceLock<Arc<Pipeline>> = OnceLock::new();
static SECRET: OnceLock<String> = OnceLock::new();

/// Tracer, logger and the switches that shape what they record.
pub struct Pipeline {
    tracer: SdkTracer,
    tracer_provider: SdkTracerProvider,
    logger_provider: Option<SdkLoggerProvider>,
    capture_content: bool,
    /// When a poll cycle was last exported, for the heartbeat.
    last_poll_export: Mutex<Option<Instant>>,
}

impl Pipeline {
    fn new(
        tracer_provider: SdkTracerProvider,
        logger_provider: Option<SdkLoggerProvider>,
        capture_content: bool,
    ) -> Pipeline {
        Pipeline {
            tracer: tracer_provider.tracer("traceway-sre-agent"),
            tracer_provider,
            logger_provider,
            capture_content,
            last_poll_export: Mutex::new(None),
        }
    }

    fn build(cfg: &TelemetryConfig, role: &'static str) -> Result<Pipeline> {
        let headers = HashMap::from([(
            "Authorization".to_string(),
            format!("Bearer {}", cfg.token.trim()),
        )]);
        let span_exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(cfg.traces_url())
            .with_protocol(Protocol::HttpBinary)
            .with_timeout(EXPORT_TIMEOUT)
            .with_headers(headers.clone())
            .with_compression(Compression::Gzip)
            .with_max_request_body_size(MAX_REQUEST_BYTES)
            .build()
            .context("cannot build the OTLP trace exporter")?;
        let log_exporter = opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .with_endpoint(cfg.logs_url())
            .with_protocol(Protocol::HttpBinary)
            .with_timeout(EXPORT_TIMEOUT)
            .with_headers(headers)
            .with_compression(Compression::Gzip)
            .with_max_request_body_size(MAX_REQUEST_BYTES)
            .build()
            .context("cannot build the OTLP log exporter")?;

        let resource = Resource::builder_empty()
            .with_attributes([
                KeyValue::new("service.name", cfg.service_name.trim().to_string()),
                KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                KeyValue::new("deployment.environment.name", cfg.environment.clone()),
                KeyValue::new("host.name", hostname()),
                KeyValue::new("process.pid", std::process::id() as i64),
                KeyValue::new("sre.process.role", role),
                KeyValue::new("telemetry.sdk.language", "rust"),
                KeyValue::new("telemetry.sdk.name", "opentelemetry"),
            ])
            .build();

        let spans = BatchSpanProcessor::builder(export::SizeCappedExporter::new(span_exporter))
            .with_batch_config(
                opentelemetry_sdk::trace::BatchConfigBuilder::default()
                    .with_max_queue_size(MAX_QUEUED_SPANS)
                    .with_max_export_batch_size(MAX_SPANS_PER_BATCH)
                    .with_scheduled_delay(SCHEDULED_DELAY)
                    .build(),
            )
            .build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_span_processor(spans)
            .with_id_generator(export::ForcibleIdGenerator::default())
            .with_resource(resource.clone())
            .build();

        let logs = BatchLogProcessor::builder(log_exporter)
            .with_batch_config(
                opentelemetry_sdk::logs::BatchConfigBuilder::default()
                    .with_max_queue_size(MAX_QUEUED_LOGS)
                    .with_scheduled_delay(SCHEDULED_DELAY)
                    .build(),
            )
            .build();
        let logger_provider = SdkLoggerProvider::builder()
            .with_log_processor(logs)
            .with_resource(resource)
            .build();

        Ok(Pipeline::new(
            tracer_provider,
            Some(logger_provider),
            cfg.capture_content,
        ))
    }

    /// Push out what is queued. Blocks for a few seconds at most.
    fn flush(&self) {
        let _ = self.tracer_provider.force_flush();
        if let Some(logs) = &self.logger_provider {
            let _ = logs.force_flush();
        }
    }

    fn shutdown(&self) {
        // Traces first: they are the bulk, and ending them may log.
        let _ = self.tracer_provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
        if let Some(logs) = &self.logger_provider {
            let _ = logs.shutdown_with_timeout(Duration::from_secs(5));
        }
    }

    /// A span of its own, for an error that belongs to no job and no poll.
    /// Traceway files the exception as an Issue.
    fn error_span(&self, kind: &str, message: &str, location: &str, attributes: Vec<KeyValue>) {
        let mut span = self.tracer.build_with_context(
            SpanBuilder::from_name("sre.error")
                .with_kind(SpanKind::Internal)
                .with_attributes(attributes),
            &Context::new(),
        );
        span.add_event("exception", exception_attributes(kind, message, location));
        span.set_status(Status::error(one_line(message, 200)));
        span.end();
    }
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `len` bytes into a buffer we own.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    if !ok {
        return "unknown".into();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

/// Replace the telemetry token wherever it shows up. The coding tool can
/// read files, so whatever it prints is cleaned before it is saved to a log,
/// put in a pull request or exported.
pub fn redact(text: &str) -> Cow<'_, str> {
    match SECRET.get() {
        Some(secret) if !secret.is_empty() && text.contains(secret.as_str()) => {
            Cow::Owned(text.replace(secret.as_str(), REDACTED))
        }
        _ => Cow::Borrowed(text),
    }
}

/// `text` on one line, without the token, at most `max` bytes.
fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    head(&redact(&joined), max).to_string()
}

/// The attributes of an `exception` event. Traceway groups Issues by the
/// stack trace with messages stripped, so the trace is the error kind plus
/// where it happened: one Issue per kind and place, not one per message.
fn exception_attributes(kind: &str, message: &str, location: &str) -> Vec<KeyValue> {
    let message = one_line(message, 800);
    vec![
        KeyValue::new("exception.type", kind.to_string()),
        KeyValue::new(
            "exception.stacktrace",
            format!("{kind}: {message}\n    at {location} (traceway-sre-agent)"),
        ),
        KeyValue::new("exception.message", message),
    ]
}

/// What `init` hands back to `main`: the log layer, and the final flush.
pub struct Telemetry {
    pipeline: Option<Arc<Pipeline>>,
    /// Why telemetry is off although the config asked for it.
    pub startup_error: Option<String>,
}

/// Set up export. Call once, before the async runtime starts and before any
/// other thread exists.
pub fn init(cfg: Option<&TelemetryConfig>, role: &'static str) -> Telemetry {
    let Some(cfg) = cfg else {
        return Telemetry {
            pipeline: None,
            startup_error: None,
        };
    };
    for name in OTLP_ENV {
        // SAFETY: `main` calls this before it starts a runtime or a thread,
        // so nothing else reads the environment concurrently.
        unsafe { std::env::remove_var(name) };
    }
    let _ = SECRET.set(cfg.token.trim().to_string());
    // reqwest is built without a TLS provider of its own.
    let _ = rustls::crypto::ring::default_provider().install_default();
    match Pipeline::build(cfg, role) {
        Ok(pipeline) => {
            let pipeline = Arc::new(pipeline);
            let _ = PIPELINE.set(pipeline.clone());
            install_panic_hook();
            Telemetry {
                pipeline: Some(pipeline),
                startup_error: None,
            }
        }
        Err(err) => Telemetry {
            pipeline: None,
            startup_error: Some(format!("{err:#}")),
        },
    }
}

/// Libraries on the export path. Their own log lines stay out of the
/// export, or every request would produce lines that cause the next one.
fn is_transport_target(target: &str) -> bool {
    ["opentelemetry", "hyper", "reqwest", "h2", "rustls", "tower"]
        .iter()
        .any(|prefix| target.starts_with(prefix))
}

impl Telemetry {
    /// The layer that copies `tracing` events to Traceway's Logs page. A
    /// line logged inside a job or poll carries that trace's id.
    pub fn log_layer<S>(&self) -> Option<impl Layer<S> + use<S>>
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        let logs = self.pipeline.as_ref()?.logger_provider.as_ref()?;
        Some(
            OpenTelemetryTracingBridge::new(logs)
                .with_filter(filter_fn(|meta| !is_transport_target(meta.target()))),
        )
    }

    /// The last flush. Call after the runtime is gone, on every exit path.
    pub fn shutdown(&self) {
        if let Some(pipeline) = &self.pipeline {
            pipeline.shutdown();
        }
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic with a non-string payload".to_string());
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        record_panic(&message, &location);
        previous(info);
    }));
}

/// Record a panic on the job or poll it happened in (or on a span of its
/// own), then flush: the process may be about to die.
fn record_panic(message: &str, location: &str) {
    thread_local! {
        static IN_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    let Some(pipeline) = PIPELINE.get() else {
        return;
    };
    if IN_HOOK.with(|flag| flag.replace(true)) {
        return; // a panic while reporting a panic
    }
    let job = JobScope::current();
    let poll = PollScope::current();
    if job.is_recording() {
        job.panicked(message, location);
    } else if poll.is_recording() {
        poll.panicked(message, location);
    } else {
        pipeline.error_span("Panic", message, location, Vec::new());
    }
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    tracing::error!(
        panic.location = location,
        panic.backtrace = head(&backtrace, 8000),
        "panic: {message}"
    );
    pipeline.flush();
    IN_HOOK.with(|flag| flag.set(false));
}

/// True when prompts, answers, tool arguments and tool results may be sent.
pub fn captures_content() -> bool {
    PIPELINE
        .get()
        .is_some_and(|pipeline| pipeline.capture_content)
}

/// True when `bytes` hold the telemetry token.
pub fn contains_secret(bytes: &[u8]) -> bool {
    match SECRET.get() {
        Some(secret) if !secret.is_empty() => bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        _ => false,
    }
}

/// A job from an earlier run of the worker was still registered at startup
/// or shutdown: the worker died or was stopped in the middle of it. That
/// job's own span never ended, so this is what says it was cut short.
pub fn job_interrupted(job_id: &str, key: &str, started_at: chrono::DateTime<chrono::Utc>) {
    let Some(pipeline) = PIPELINE.get() else {
        return;
    };
    pipeline.error_span(
        "JobInterrupted",
        &format!("job {job_id} was interrupted before it finished and was cleaned up"),
        "sweep_leftovers",
        vec![
            KeyValue::new("sre.job.id", job_id.to_string()),
            KeyValue::new("sre.job.key", key.to_string()),
            KeyValue::new("sre.job.started_at", started_at.to_rfc3339()),
        ],
    );
}

/// An error outside any job or poll: a worker that cannot start, for one.
pub fn report_error(kind: &str, err: &anyhow::Error) {
    if let Some(pipeline) = PIPELINE.get() {
        pipeline.error_span(kind, &format!("{err:#}"), "worker", Vec::new());
    }
}

/// The supervisor saw its worker end. Anything but a clean exit is an
/// Issue, and is flushed at once because the supervisor mostly sleeps.
pub fn worker_exited(pid: u32, code: Option<i32>, signal: Option<i32>, lived: Duration) {
    let Some(pipeline) = PIPELINE.get() else {
        return;
    };
    if code == Some(0) {
        return;
    }
    let (kind, message) = match (code, signal) {
        (Some(code), _) => (
            "WorkerExited",
            format!(
                "the worker exited with code {code} after {}s",
                lived.as_secs()
            ),
        ),
        (None, Some(signal)) => (
            "WorkerKilled",
            format!(
                "the worker was killed by signal {signal} after {}s",
                lived.as_secs()
            ),
        ),
        (None, None) => (
            "WorkerKilled",
            format!("the worker died after {}s", lived.as_secs()),
        ),
    };
    let mut attributes = vec![
        KeyValue::new("sre.worker.pid", pid as i64),
        KeyValue::new("sre.worker.lived_seconds", lived.as_secs() as i64),
    ];
    if let Some(code) = code {
        attributes.push(KeyValue::new("process.exit.code", code as i64));
    }
    if let Some(signal) = signal {
        attributes.push(KeyValue::new("sre.worker.signal", signal as i64));
    }
    pipeline.error_span(kind, &message, "supervisor", attributes);
    pipeline.flush();
}

/// Start the trace of one job. The returned scope is inert when telemetry
/// is off.
pub fn start_job(
    ctx: &JobCtx,
    project: &ResolvedProject,
    n: &Notification,
    job_id: &str,
    attempt: u32,
) -> JobScope {
    let Some(pipeline) = PIPELINE.get() else {
        return JobScope::default();
    };
    let cfg = &ctx.cfg;
    let meta = JobMeta {
        job_id: job_id.to_string(),
        key: n.key.clone(),
        project_id: project.id.clone(),
        project_name: project.name.clone(),
        tool: cfg.agent.tool.label().to_string(),
        model: cfg.agent.model.clone(),
    };
    let repos: Vec<String> = project.repos.iter().map(|r| r.name()).collect();
    let mut attributes = vec![
        KeyValue::new("sre.job.attempt", attempt as i64),
        KeyValue::new("sre.notification.uid", n.uid.clone()),
        KeyValue::new("sre.notification.source", n.source.label()),
        KeyValue::new("sre.notification.rule_type", n.rule_type.clone()),
        KeyValue::new("sre.notification.severity", n.severity.clone()),
        KeyValue::new("sre.repo", repos.first().cloned().unwrap_or_default()),
        KeyValue::new("sre.repos", repos.join(",")),
        KeyValue::new(
            "sre.agent.effort",
            cfg.agent.effort.clone().unwrap_or_else(|| "default".into()),
        ),
        KeyValue::new("sre.agent.tool_version", ctx.agent_version.clone()),
        KeyValue::new(
            "sre.agent.permission_mode",
            format!("{:?}", cfg.agent.permission_mode).to_lowercase(),
        ),
        KeyValue::new(
            "sre.traceway.server_url",
            cfg.traceway.server_url().to_string(),
        ),
    ];
    if let Some(hash) = &n.issue_hash {
        attributes.push(KeyValue::new("sre.issue.hash", hash.clone()));
    }
    if let Some(page_id) = n.page_id {
        attributes.push(KeyValue::new("sre.page.id", page_id));
    }
    if let Some(rule_id) = n.rule_id {
        attributes.push(KeyValue::new("sre.notification.rule_id", rule_id));
    }
    JobScope::start(Some(pipeline), meta, attributes)
}

/// Start the next phase of the current job.
pub fn phase(name: &'static str) {
    JobScope::current().phase(name);
}

/// Set an attribute on the current job's span.
pub fn job_attr(key: &'static str, value: impl Into<Value>) {
    JobScope::current().set(key, value);
}

/// The coding tool run failed. Recorded on the agent run phase with the
/// kind of failure and the end of the tool's stderr, whether or not the
/// job goes on to open an issue about it.
pub fn agent_failed(err: &anyhow::Error) {
    let job = JobScope::current();
    if !job.is_recording() {
        return;
    }
    let message = format!("{err:#}");
    match err.downcast_ref::<AgentFailure>() {
        Some(failure) => {
            let mut detail = Vec::new();
            if !failure.stderr_tail.trim().is_empty() {
                detail.push(KeyValue::new(
                    "sre.agent.stderr_tail",
                    redact(tail(failure.stderr_tail.trim(), 2000)).into_owned(),
                ));
            }
            if let Some(code) = failure.exit_code {
                detail.push(KeyValue::new("sre.agent.exit_code", code as i64));
            }
            job.exception(failure.kind.exception_type(), &message, detail);
            job.set("sre.agent.failure", failure.kind.exception_type());
        }
        None => {
            job.exception("CodingToolFailed", &message, Vec::new());
            job.set("sre.agent.failure", "CodingToolFailed");
        }
    }
}

/// The coding tool answered, but not with a report the job can use.
pub fn agent_rejected(kind: &'static str, message: &str) {
    let job = JobScope::current();
    job.exception(kind, message, Vec::new());
    job.set("sre.agent.failure", kind);
}

pub fn begin_poll() -> PollScope {
    PollScope::begin(PIPELINE.get())
}

/// Note something the current poll cycle did. Makes the cycle exported.
pub fn poll_event(name: &'static str, fields: &[(&'static str, &str)]) {
    let attributes = fields
        .iter()
        .map(|(key, value)| KeyValue::new(*key, redact(value).into_owned()))
        .collect();
    PollScope::current().event(name, attributes);
}

pub fn poll_error(kind: &str, err: &anyhow::Error, fields: &[(&'static str, &str)]) {
    let attributes = fields
        .iter()
        .map(|(key, value)| KeyValue::new(*key, value.to_string()))
        .collect();
    PollScope::current().error(kind, &format!("{err:#}"), attributes);
}

/// The span for one subprocess. A child of the current job phase, a
/// deferred child of the current poll, or nothing.
pub fn process_span(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    display: &str,
) -> ProcSpan {
    if PIPELINE.get().is_none() {
        return ProcSpan::off();
    }
    let args: Vec<String> = args
        .iter()
        .take(5)
        .map(|a| a.to_string_lossy().to_string())
        .collect();
    ProcSpan::start(&program.to_string_lossy(), &args, display)
}

fn conversation(
    prompt: &str,
    provider: &'static str,
    default_model: Option<&str>,
) -> Option<genai::Conversation> {
    let job = JobScope::current();
    let pipeline = job.pipeline()?.clone();
    let meta = job.meta()?;
    let parent = job.parent_cx()?;
    let conversation_meta = genai::ConversationMeta {
        // One conversation per job attempt, shared by the main agent and
        // every sub-agent it starts.
        conversation_id: meta.job_id.clone(),
        // The Traceway project the job works for: the "customer" whose
        // incidents cost model spend. Stable, and never per-run.
        user_id: meta.project_id.clone(),
        agent_name: "SRE Agent".to_string(),
        provider,
        request_model: meta.model.clone().or(default_model.map(str::to_string)),
        attributes: vec![
            KeyValue::new("sre.job.id", meta.job_id.clone()),
            KeyValue::new("sre.job.key", meta.key.clone()),
            KeyValue::new("sre.traceway.project.name", meta.project_name.clone()),
            KeyValue::new("sre.agent.tool", meta.tool.clone()),
        ],
    };
    Some(genai::Conversation::new(
        pipeline,
        parent,
        conversation_meta,
        prompt,
        std::time::SystemTime::now(),
    ))
}

/// A recorder for the current job's Claude Code stream, or `None` when
/// telemetry is off. Feed it every stdout line as it arrives, and tell it
/// how the run ended.
pub fn claude_recorder(prompt: &str) -> Option<RecorderHandle> {
    conversation(prompt, "anthropic", None)
        .map(|c| RecorderHandle::new(claude_stream::ClaudeRecorder::new(c)))
}

/// The same for `codex exec --json`.
pub fn codex_recorder(prompt: &str) -> Option<RecorderHandle> {
    // Codex never names the model it used, so an unset model stays a label.
    conversation(prompt, "openai", Some("codex-default"))
        .map(|c| RecorderHandle::new(codex_stream::CodexRecorder::new(c)))
}

/// What the recorder is told about a run that produced no usable report.
pub fn run_failure(err: &anyhow::Error) -> RunFailure {
    let kind = match err.downcast_ref::<AgentFailure>() {
        Some(failure) => failure.kind.exception_type(),
        None => "CodingToolFailed",
    };
    RunFailure::new(kind, one_line(&format!("{err:#}"), 300))
}

/// `--check`: prove that the instance accepts the token on both OTLP
/// endpoints, by posting an empty payload. Nothing is stored.
pub async fn probe(cfg: &TelemetryConfig) -> Result<String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || probe_blocking(&cfg))
        .await
        .context("the telemetry check was interrupted")?
}

fn probe_blocking(cfg: &TelemetryConfig) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("cannot build an HTTP client")?;
    for (signal, url) in [("traces", cfg.traces_url()), ("logs", cfg.logs_url())] {
        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", cfg.token.trim()))
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            // The error text of a failed request can hold the URL but never
            // the header.
            .map_err(|err| anyhow::anyhow!("cannot reach {url}: {}", err.without_url()))?;
        let status = response.status().as_u16();
        match status {
            200..=299 => {}
            401 | 403 => bail!(
                "{url} rejected the token (HTTP {status}). Use the token of a project created \
                 with framework \"OpenTelemetry\", from its Connection page"
            ),
            404 => bail!(
                "{url} does not exist (HTTP 404). telemetry.url must be the Traceway instance \
                 base URL, for example https://cloud.tracewayapp.com"
            ),
            _ => bail!("{url} answered HTTP {status} for {signal}"),
        }
    }
    Ok(format!(
        "{} accepts the token for traces and logs",
        cfg.base_url()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exception_events_group_by_kind_and_place() {
        let attrs = exception_attributes(
            "CodingToolTimeout",
            "Claude Code did not\nfinish within 45 minutes",
            "sre.agent_run",
        );
        let get = |key: &str| {
            attrs
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.as_str().to_string())
                .unwrap()
        };
        assert_eq!(get("exception.type"), "CodingToolTimeout");
        assert_eq!(
            get("exception.message"),
            "Claude Code did not finish within 45 minutes"
        );
        // First line `Type: message` (Traceway strips the message when it
        // groups), second line the place.
        assert_eq!(
            get("exception.stacktrace"),
            "CodingToolTimeout: Claude Code did not finish within 45 minutes\n    at \
             sre.agent_run (traceway-sre-agent)"
        );
    }

    #[test]
    fn transport_logs_are_not_exported() {
        assert!(is_transport_target("opentelemetry_sdk"));
        assert!(is_transport_target("opentelemetry-otlp"));
        assert!(is_transport_target("hyper_util::client"));
        assert!(is_transport_target("reqwest::connect"));
        assert!(!is_transport_target("traceway_sre_agent::job"));
    }

    #[test]
    fn no_secret_means_no_redaction() {
        // The token is process-wide state, so this only checks the path
        // that every other test relies on: text passes through untouched.
        if SECRET.get().is_none() {
            assert_eq!(redact("nothing to hide"), "nothing to hide");
        }
    }
}
