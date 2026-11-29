//! The two units of work the daemon traces, and the subprocess spans under
//! them.
//!
//! A job is one trace: a CONSUMER root span (a Traceway Task) with one child
//! per phase, exported as it happens. A poll cycle is recorded in memory and
//! only becomes a trace when it did something, failed, or a heartbeat is due,
//! so a 30 second poll loop does not write thousands of empty traces a day.
//!
//! Scopes travel in the OpenTelemetry context of the future that does the
//! work, so `exec.rs` can find the right parent without being handed one.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use opentelemetry::context::{FutureExt, WithContext};
use opentelemetry::trace::{
    Event, Link, Span as _, SpanBuilder, SpanContext, SpanId, SpanKind, Status, TraceContextExt,
    TraceFlags, TraceId, TraceState, Tracer,
};
use opentelemetry::{Context, KeyValue, Value};

use super::export::{ForcibleIdGenerator, with_forced_ids};
use super::{Pipeline, exception_attributes, one_line, redact};
use crate::exec::{Output, tail};

/// Span names are stable: Traceway groups Tasks by name.
pub const JOB_SPAN: &str = "sre-job";
pub const POLL_SPAN: &str = "sre-poll";

/// An idle poll cycle is still exported this often, as a sign of life.
const POLL_HEARTBEAT: Duration = Duration::from_secs(600);
const MAX_STDERR_TAIL: usize = 2000;
const MAX_COMMAND_LINE: usize = 2000;

/// The poll cycle that started a job, so the job's trace can link back.
#[derive(Clone)]
struct PollLink(SpanContext);

/// What a job is about. Also names the conversation of its coding tool.
#[derive(Debug, Clone, Default)]
pub struct JobMeta {
    pub job_id: String,
    pub key: String,
    pub project_id: String,
    pub project_name: String,
    pub tool: String,
    pub model: Option<String>,
}

struct Phase {
    name: &'static str,
    cx: Context,
    /// An exception event is already on this phase span.
    has_exception: bool,
}

#[derive(Default)]
struct JobState {
    phase: Option<Phase>,
    finished: bool,
    panicked: bool,
}

struct JobInner {
    pipeline: Arc<Pipeline>,
    root: Context,
    meta: JobMeta,
    state: Mutex<JobState>,
}

/// One job's trace. Cheap to clone. Does nothing when telemetry is off.
#[derive(Clone, Default)]
pub struct JobScope {
    inner: Option<Arc<JobInner>>,
}

fn camel(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

impl JobScope {
    pub(super) fn start(
        pipeline: Option<&Arc<Pipeline>>,
        meta: JobMeta,
        mut attributes: Vec<KeyValue>,
    ) -> JobScope {
        let Some(pipeline) = pipeline else {
            return JobScope::default();
        };
        attributes.extend([
            KeyValue::new("sre.job.id", meta.job_id.clone()),
            KeyValue::new("sre.job.key", meta.key.clone()),
            KeyValue::new("sre.traceway.project.id", meta.project_id.clone()),
            KeyValue::new("sre.traceway.project.name", meta.project_name.clone()),
            KeyValue::new("sre.agent.tool", meta.tool.clone()),
            KeyValue::new(
                "sre.agent.model",
                meta.model.clone().unwrap_or_else(|| "default".into()),
            ),
        ]);
        // CONSUMER is what makes Traceway list the job as a Task. A root
        // INTERNAL span would be stored and shown nowhere.
        let mut builder = SpanBuilder::from_name(JOB_SPAN)
            .with_kind(SpanKind::Consumer)
            .with_attributes(attributes);
        if let Some(PollLink(poll)) = Context::map_current(|cx| cx.get::<PollLink>().cloned()) {
            builder = builder.with_links(vec![Link::new(poll, Vec::new(), 0)]);
        }
        let span = pipeline.tracer.build_with_context(builder, &Context::new());
        JobScope {
            inner: Some(Arc::new(JobInner {
                pipeline: pipeline.clone(),
                root: Context::new().with_span(span),
                meta,
                state: Mutex::new(JobState::default()),
            })),
        }
    }

    /// The scope of the job the current future belongs to, if any.
    pub fn current() -> JobScope {
        Context::map_current(|cx| cx.get::<JobScope>().cloned()).unwrap_or_default()
    }

    pub fn is_recording(&self) -> bool {
        self.inner.is_some()
    }

    fn cx(&self) -> Context {
        match &self.inner {
            Some(inner) => inner.root.with_value(self.clone()),
            None => Context::current(),
        }
    }

    /// Run a future as part of this job: its log lines carry the trace id,
    /// and the subprocesses it starts become child spans.
    pub fn run<F: Future>(&self, future: F) -> WithContext<F> {
        future.with_context(self.cx())
    }

    pub(super) fn pipeline(&self) -> Option<&Arc<Pipeline>> {
        self.inner.as_ref().map(|inner| &inner.pipeline)
    }

    pub(super) fn meta(&self) -> Option<&JobMeta> {
        self.inner.as_ref().map(|inner| &inner.meta)
    }

    /// Where a child span goes: the current phase, else the job itself.
    pub(super) fn parent_cx(&self) -> Option<Context> {
        let inner = self.inner.as_ref()?;
        let state = inner.state.lock().ok()?;
        Some(match &state.phase {
            Some(phase) => phase.cx.clone(),
            None => inner.root.clone(),
        })
    }

    /// Start the next phase. The phase before it ends here, so one line per
    /// phase boundary is all the job code needs.
    pub fn phase(&self, name: &'static str) {
        let Some(inner) = &self.inner else { return };
        let Ok(mut state) = inner.state.lock() else {
            return;
        };
        if state.finished {
            return;
        }
        if let Some(previous) = state.phase.take() {
            previous.cx.span().end();
        }
        let span = inner.pipeline.tracer.build_with_context(
            SpanBuilder::from_name(format!("sre.{name}")).with_kind(SpanKind::Internal),
            &inner.root,
        );
        state.phase = Some(Phase {
            name,
            cx: inner.root.with_span(span),
            has_exception: false,
        });
    }

    /// An attribute on the job span.
    pub fn set(&self, key: &'static str, value: impl Into<Value>) {
        if let Some(inner) = &self.inner {
            inner.root.span().set_attribute(KeyValue::new(key, value));
        }
    }

    /// Record an error where it happened, as an `exception` event (never as
    /// `exception.*` attributes: an INTERNAL span carrying those is taken
    /// for a browser error span). Traceway turns the event into an Issue
    /// linked to the job's Task.
    pub fn exception(&self, kind: &str, message: &str, detail: Vec<KeyValue>) {
        let Some(inner) = &self.inner else { return };
        let Ok(mut state) = inner.state.lock() else {
            return;
        };
        let (cx, location) = match &mut state.phase {
            Some(phase) => {
                phase.has_exception = true;
                (phase.cx.clone(), format!("sre.{}", phase.name))
            }
            None => (inner.root.clone(), JOB_SPAN.to_string()),
        };
        let span = cx.span();
        span.set_attributes(detail);
        span.add_event("exception", exception_attributes(kind, message, &location));
        span.set_status(Status::error(one_line(message, 200)));
    }

    /// The job failed with `err`. The exception goes on the phase that was
    /// running, unless that phase already recorded the cause.
    pub fn fail(&self, err: &anyhow::Error) {
        let Some(inner) = &self.inner else { return };
        let message = format!("{err:#}");
        let (phase_name, recorded) = match inner.state.lock() {
            Ok(state) => match &state.phase {
                Some(phase) => (phase.name, phase.has_exception),
                None => ("job", false),
            },
            Err(_) => return,
        };
        let kind = format!("{}Failed", camel(phase_name));
        if !recorded {
            self.exception(&kind, &message, Vec::new());
        }
        let root = inner.root.span();
        root.set_attribute(KeyValue::new("error.type", kind));
        root.set_attribute(KeyValue::new(
            "sre.job.error",
            one_line(&redact(&message), 600),
        ));
        root.set_status(Status::error(one_line(&message, 200)));
    }

    /// A panic happened while this job was running.
    pub(super) fn panicked(&self, message: &str, location: &str) {
        let Some(inner) = &self.inner else { return };
        if let Ok(mut state) = inner.state.lock() {
            state.panicked = true;
            let cx = match &mut state.phase {
                Some(phase) => {
                    phase.has_exception = true;
                    phase.cx.clone()
                }
                None => inner.root.clone(),
            };
            let span = cx.span();
            span.add_event(
                "exception",
                exception_attributes("Panic", message, location),
            );
            span.set_status(Status::error(one_line(message, 200)));
        }
        let root = inner.root.span();
        root.set_attribute(KeyValue::new("error.type", "Panic"));
        root.set_status(Status::error(one_line(message, 200)));
    }

    /// End the job span. `outcome` is `pr`, `issue` or `failed`.
    pub fn finish(&self, outcome: &'static str) {
        if let Some(inner) = &self.inner {
            inner.end(outcome);
        }
    }
}

impl JobInner {
    fn end(&self, outcome: &'static str) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.finished {
            return;
        }
        state.finished = true;
        if let Some(phase) = state.phase.take() {
            phase.cx.span().end();
        }
        let root = self.root.span();
        root.set_attribute(KeyValue::new("sre.job.outcome", outcome));
        root.end();
    }
}

impl Drop for JobInner {
    /// A job that never reached `finish` was aborted (the daemon is shutting
    /// down) or its task panicked. Its spans still end and get exported.
    fn drop(&mut self) {
        let (finished, panicked) = self
            .state
            .lock()
            .map(|s| (s.finished, s.panicked))
            .unwrap_or((true, false));
        if finished {
            return;
        }
        if !panicked {
            self.root
                .span()
                .set_status(Status::error("the job was aborted before it finished"));
        }
        self.end(if panicked { "crashed" } else { "aborted" });
    }
}

struct ChildRecord {
    name: String,
    start: SystemTime,
    end: SystemTime,
    attributes: Vec<KeyValue>,
    error: Option<String>,
}

#[derive(Default)]
struct PollState {
    keep: bool,
    finished: bool,
    attributes: Vec<KeyValue>,
    events: Vec<Event>,
    children: Vec<ChildRecord>,
    error: Option<String>,
}

struct PollInner {
    pipeline: Arc<Pipeline>,
    trace_id: TraceId,
    span_id: SpanId,
    started: SystemTime,
    state: Mutex<PollState>,
}

/// One pass over the notification sources.
#[derive(Clone, Default)]
pub struct PollScope {
    inner: Option<Arc<PollInner>>,
}

impl PollScope {
    pub(super) fn begin(pipeline: Option<&Arc<Pipeline>>) -> PollScope {
        let Some(pipeline) = pipeline else {
            return PollScope::default();
        };
        let (trace_id, span_id) = ForcibleIdGenerator::fresh_ids();
        let heartbeat_due = pipeline
            .last_poll_export
            .lock()
            .map(|last| last.is_none_or(|at| at.elapsed() >= POLL_HEARTBEAT))
            .unwrap_or(true);
        PollScope {
            inner: Some(Arc::new(PollInner {
                pipeline: pipeline.clone(),
                trace_id,
                span_id,
                started: SystemTime::now(),
                state: Mutex::new(PollState {
                    keep: heartbeat_due,
                    ..PollState::default()
                }),
            })),
        }
    }

    pub fn current() -> PollScope {
        Context::map_current(|cx| cx.get::<PollScope>().cloned()).unwrap_or_default()
    }

    pub fn is_recording(&self) -> bool {
        self.inner.is_some()
    }

    fn span_context(&self) -> Option<SpanContext> {
        let inner = self.inner.as_ref()?;
        Some(SpanContext::new(
            inner.trace_id,
            inner.span_id,
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        ))
    }

    /// Run the poll under this scope. The ids are fixed now, so log lines
    /// written during the poll already point at the trace it may become.
    pub fn run<F: Future>(&self, future: F) -> WithContext<F> {
        let cx = match self.span_context() {
            Some(span_context) => Context::new()
                .with_remote_span_context(span_context)
                .with_value(self.clone()),
            None => Context::current(),
        };
        future.with_context(cx)
    }

    /// Detach a job from the poll that starts it. The job is its own trace
    /// and only links back here.
    pub fn spawnable<F: Future>(&self, future: F) -> WithContext<F> {
        let cx = match self.span_context() {
            Some(span_context) => Context::new().with_value(PollLink(span_context)),
            None => Context::new(),
        };
        future.with_context(cx)
    }

    fn with_state(&self, f: impl FnOnce(&mut PollState)) {
        if let Some(inner) = &self.inner
            && let Ok(mut state) = inner.state.lock()
        {
            f(&mut state);
        }
    }

    /// Something worth seeing happened: export this cycle.
    pub fn event(&self, name: &'static str, attributes: Vec<KeyValue>) {
        self.with_state(|state| {
            state.keep = true;
            state
                .events
                .push(Event::new(name, SystemTime::now(), attributes, 0));
        });
    }

    /// The poll hit an error. Becomes an Issue linked to the poll's Task.
    pub fn error(&self, kind: &str, message: &str, attributes: Vec<KeyValue>) {
        self.with_state(|state| {
            state.keep = true;
            state.error = Some(one_line(message, 200));
            state.attributes.extend(attributes);
            state.events.push(Event::new(
                "exception",
                SystemTime::now(),
                exception_attributes(kind, message, POLL_SPAN),
                0,
            ));
        });
    }

    pub(super) fn panicked(&self, message: &str, location: &str) {
        self.with_state(|state| {
            state.keep = true;
            state.error = Some(one_line(message, 200));
            state.events.push(Event::new(
                "exception",
                SystemTime::now(),
                exception_attributes("Panic", message, location),
                0,
            ));
        });
        // The poll future is being unwound, so `finish` will not run.
        self.finish(0);
    }

    /// End the cycle. It is exported only when it is worth keeping.
    pub fn finish(&self, jobs_started: usize) {
        let Some(inner) = &self.inner else { return };
        let state = {
            let Ok(mut state) = inner.state.lock() else {
                return;
            };
            if state.finished {
                return;
            }
            state.finished = true;
            std::mem::take(&mut *state)
        };
        if !(state.keep || jobs_started > 0) {
            return;
        }
        if let Ok(mut last) = inner.pipeline.last_poll_export.lock() {
            *last = Some(Instant::now());
        }
        let tracer = &inner.pipeline.tracer;
        let mut attributes = state.attributes;
        attributes.push(KeyValue::new("sre.poll.jobs_started", jobs_started as i64));
        attributes.push(KeyValue::new(
            "sre.poll.subprocesses",
            state.children.len() as i64,
        ));
        let builder = SpanBuilder::from_name(POLL_SPAN)
            .with_kind(SpanKind::Consumer)
            .with_start_time(inner.started)
            .with_attributes(attributes)
            .with_events(state.events);
        let mut root = with_forced_ids(inner.trace_id, inner.span_id, || {
            tracer.build_with_context(builder, &Context::new())
        });
        if let Some(message) = state.error {
            root.set_status(Status::error(message));
        }
        let root_cx = Context::new().with_span(root);
        for child in state.children {
            let mut span = tracer.build_with_context(
                SpanBuilder::from_name(child.name)
                    .with_kind(SpanKind::Internal)
                    .with_start_time(child.start)
                    .with_attributes(child.attributes),
                &root_cx,
            );
            if let Some(message) = child.error {
                span.set_status(Status::error(message));
            }
            span.end_with_timestamp(child.end);
        }
        root_cx.span().end();
    }
}

enum ProcTarget {
    Off,
    /// A live child span of a job phase.
    Live(Box<opentelemetry_sdk::trace::Span>),
    /// Kept in memory until the poll decides whether it is exported.
    Deferred {
        poll: PollScope,
        name: String,
        start: SystemTime,
        attributes: Vec<KeyValue>,
    },
}

/// The span of one subprocess the daemon runs.
pub struct ProcSpan {
    target: ProcTarget,
}

/// `exec git fetch`, `exec gh pr create`, `exec claude`: the program and the
/// subcommand words that follow it, so the name stays low in cardinality.
fn process_span_name(program: &str, args: &[String]) -> String {
    let base = program.rsplit('/').next().unwrap_or(program);
    let mut name = format!("exec {base}");
    // `git -C <dir> fetch` is a `git fetch`.
    let args = match args {
        [flag, _dir, rest @ ..] if base == "git" && flag == "-C" => rest,
        all => all,
    };
    for arg in args.iter().take(2) {
        let is_word = !arg.is_empty()
            && arg.len() <= 24
            && arg.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            && !arg.starts_with('-');
        if !is_word {
            break;
        }
        name.push(' ');
        name.push_str(arg);
    }
    name
}

/// Drop credentials from a command line: `scheme://user:secret@host` loses
/// its userinfo, and the telemetry token is never let through.
fn sanitize_command_line(display: &str) -> String {
    let mut out = String::with_capacity(display.len());
    for (i, word) in display.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match (word.find("://"), word.rfind('@')) {
            (Some(scheme), Some(at)) if at > scheme => {
                out.push_str(&word[..scheme + 3]);
                out.push_str("[redacted]");
                out.push_str(&word[at..]);
            }
            _ => out.push_str(word),
        }
    }
    let out = redact(&out).into_owned();
    crate::exec::head(&out, MAX_COMMAND_LINE).to_string()
}

impl ProcSpan {
    pub(super) fn off() -> ProcSpan {
        ProcSpan {
            target: ProcTarget::Off,
        }
    }

    pub(super) fn start(program: &str, args: &[String], display: &str) -> ProcSpan {
        let (job, poll) = Context::map_current(|cx| {
            (
                cx.get::<JobScope>().cloned(),
                cx.get::<PollScope>().cloned(),
            )
        });
        let name = process_span_name(program, args);
        let attributes = vec![
            KeyValue::new(
                "process.executable.name",
                program.rsplit('/').next().unwrap_or(program).to_string(),
            ),
            KeyValue::new("process.command_line", sanitize_command_line(display)),
        ];
        if let Some(job) = job
            && let (Some(pipeline), Some(parent)) = (job.pipeline(), job.parent_cx())
        {
            let span = pipeline.tracer.build_with_context(
                SpanBuilder::from_name(name)
                    .with_kind(SpanKind::Internal)
                    .with_attributes(attributes),
                &parent,
            );
            return ProcSpan {
                target: ProcTarget::Live(Box::new(span)),
            };
        }
        if let Some(poll) = poll
            && poll.inner.is_some()
        {
            return ProcSpan {
                target: ProcTarget::Deferred {
                    poll,
                    name,
                    start: SystemTime::now(),
                    attributes,
                },
            };
        }
        ProcSpan {
            target: ProcTarget::Off,
        }
    }

    fn close(&mut self, mut extra: Vec<KeyValue>, error: Option<String>) {
        match std::mem::replace(&mut self.target, ProcTarget::Off) {
            ProcTarget::Off => {}
            ProcTarget::Live(mut span) => {
                span.set_attributes(extra);
                if let Some(message) = error {
                    span.set_status(Status::error(message));
                }
                span.end();
            }
            ProcTarget::Deferred {
                poll,
                name,
                start,
                mut attributes,
            } => {
                attributes.append(&mut extra);
                poll.with_state(|state| {
                    state.children.push(ChildRecord {
                        name,
                        start,
                        end: SystemTime::now(),
                        attributes,
                        error,
                    });
                });
            }
        }
    }

    /// The process ended (or could not be started). A non-zero exit sets the
    /// span status but is not an exception: callers handle many of those.
    pub fn finish(mut self, result: &anyhow::Result<Output>) {
        if matches!(self.target, ProcTarget::Off) {
            return;
        }
        match result {
            Ok(out) => {
                let mut attributes = vec![
                    KeyValue::new("process.exit.code", out.code as i64),
                    KeyValue::new("sre.process.timed_out", out.timed_out),
                    KeyValue::new("sre.process.stdout_bytes", out.stdout.len() as i64),
                    KeyValue::new("sre.process.stderr_bytes", out.stderr.len() as i64),
                ];
                let error = if out.timed_out {
                    Some("timed out".to_string())
                } else if out.code != 0 {
                    Some(format!("exited with {}", out.code))
                } else {
                    None
                };
                if error.is_some() && !out.stderr.trim().is_empty() {
                    attributes.push(KeyValue::new(
                        "sre.process.stderr_tail",
                        redact(tail(out.stderr.trim(), MAX_STDERR_TAIL)).into_owned(),
                    ));
                }
                self.close(attributes, error);
            }
            Err(err) => {
                let message = one_line(&format!("{err:#}"), 300);
                self.close(
                    vec![KeyValue::new("sre.process.spawn_error", message.clone())],
                    Some(message),
                );
            }
        }
    }
}

impl Drop for ProcSpan {
    /// The future running the process was dropped: the job was aborted.
    fn drop(&mut self) {
        self.close(
            vec![KeyValue::new("sre.process.aborted", true)],
            Some("aborted".to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_spans_get_low_cardinality_names() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            process_span_name("/usr/bin/git", &args(&["fetch", "origin", "main"])),
            "exec git fetch origin"
        );
        assert_eq!(
            process_span_name("git", &args(&["-C", "/work/repo", "push", "--no-verify"])),
            "exec git push"
        );
        assert_eq!(
            process_span_name("gh", &args(&["pr", "create", "--title", "x"])),
            "exec gh pr create"
        );
        assert_eq!(
            process_span_name("claude", &args(&["-p", "--model", "opus"])),
            "exec claude"
        );
        assert_eq!(
            process_span_name(
                "traceway",
                &args(&["exceptions", "show", "927eb0316311e138"])
            ),
            "exec traceway exceptions show"
        );
    }

    #[test]
    fn command_lines_lose_credentials() {
        assert_eq!(
            sanitize_command_line("git push https://bot:hunter2@github.com/acme/demo.git main"),
            "git push https://[redacted]@github.com/acme/demo.git main"
        );
        assert_eq!(
            sanitize_command_line("git log --author=sre@example.com"),
            "git log --author=sre@example.com"
        );
    }

    #[test]
    fn phases_name_their_failures() {
        assert_eq!(camel("agent_run"), "AgentRun");
        assert_eq!(camel("worktree"), "Worktree");
    }
}
