//! End-to-end tests of the telemetry export. The real binary runs a job
//! against a local git repo (as in `e2e.rs`), with `telemetry` pointed at a
//! local OTLP/HTTP receiver that decodes the protobuf it gets. `claude` is a
//! stub that replays a stream recorded from the real tool.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use prost::Message;

const BIN: &str = env!("CARGO_BIN_EXE_traceway-sre-agent");
const HASH: &str = "927eb0316311e138";
const PROJECT: &str = "11111111-2222-3333-4444-555555555555";
const TOKEN: &str = "otel-e2e-token-5f3a9c0d71b24e68";
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/claude-stream.jsonl"
);

const CODEX_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/codex-stream.jsonl"
);

const KIND_INTERNAL: i32 = 1;
const KIND_CLIENT: i32 = 3;
const KIND_CONSUMER: i32 = 5;
const STATUS_ERROR: i32 = 2;

const TRACEWAY_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/traceway.log"
case "$1 $2" in
  "version "*) echo '{"version":"2.0.20"}' ;;
  "profiles list") echo '{"current":"test","data":[{"name":"test","url":"http://localhost:1","username":"sre@example.com","current":true}]}' ;;
  "projects list") echo '[{"id":"11111111-2222-3333-4444-555555555555","name":"Demo","role":"owner"}]' ;;
  "pages list") if [ -f "$STUB_DIR/no-pages" ]; then echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}'; else cat "$STUB_DIR/pages.json"; fi ;;
  "pages show") cat "$STUB_DIR/page.json" ;;
  "exceptions show") cat "$STUB_DIR/exception.json" ;;
  "exceptions list") echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}' ;;
  "notification-history list") echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}' ;;
  *) echo '{"error":"usage_error","message":"unknown command","exit_code":2}' >&2; exit 2 ;;
esac
"#;

const TRACEWAY_WRITE_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/traceway-write.log"
case "$1 $2" in
  "version "*) echo '{"version":"2.0.20"}' ;;
  "profiles list") echo '{"current":"default","data":[{"name":"default","url":"http://localhost:1","username":"sre@example.com","current":true}]}' ;;
  "projects list") echo '[{"id":"11111111-2222-3333-4444-555555555555","name":"Demo","role":"owner"}]' ;;
  "pages ack") echo '{"action":"acknowledge","id":42,"message":"Acknowledged page 42."}' ;;
  *) echo '{"error":"usage_error","message":"unknown command","exit_code":2}' >&2; exit 2 ;;
esac
"#;

const GH_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/gh.log"
case "$1 $2" in
  "--version "*) echo "gh version 2.96.0 (stub)" ;;
  "auth status") exit 0 ;;
  "repo view") echo '{"nameWithOwner":"acme/demo","url":"https://github.com/acme/demo","viewerPermission":"WRITE"}' ;;
  "label create") exit 0 ;;
  "pr list") echo '[]' ;;
  "issue list") echo '[]' ;;
  "pr create") cat > "$STUB_DIR/pr-body.md"; echo "https://github.com/acme/demo/pull/7" ;;
  "issue create") cat > "$STUB_DIR/issue-body.md"; echo "https://github.com/acme/demo/issues/8" ;;
  *) exit 1 ;;
esac
"#;

/// Replays the recorded stream of a real Claude Code run, with the job's
/// key in place of the recorded one. `leak.txt`, when present, is put into
/// the report title, as a tool that read the config file might do.
const CLAUDE_STUB: &str = r#"#!/bin/sh
case "$1" in
  --version) echo "9.9.9 (Claude Code stub)"; exit 0 ;;
  --help)
    echo "help" >> "$STUB_DIR/claude-help.log"
    printf '  --include-partial-messages  Include partial message chunks\n'
    printf '  --forward-subagent-text     Forward subagent text and thinking\n'
    exit 0 ;;
esac
prompt=$(cat)
printf '%s\n' "$@" > "$STUB_DIR/claude-args.log"
env > "$STUB_DIR/claude-env.txt"
evidence=$(printf '%s\n' "$prompt" | sed -n 's/^- evidence folder: //p')
key=$(printf '%s\n' "$prompt" | sed -n 's/^- key: //p')
leak=
if [ -f "$STUB_DIR/leak.txt" ]; then leak=" $(cat "$STUB_DIR/leak.txt")"; fi
replay() { sed -e "s/abc123/$key/g" -e "s/App text was broken/App text was broken$leak/g" "$STUB_FIXTURE"; }
case "$STUB_SCENARIO" in
  stream_fixed)
    printf '$ cat app.txt\nbroken\n' > "$evidence/01-before.txt"
    echo "fixed" > app.txt
    replay ;;
  stream_token_in_fix)
    cat "$STUB_DIR/leak.txt" > app.txt
    replay ;;
  stream_crash)
    replay | head -n 14
    echo "boom" >&2
    exit 1 ;;
  stream_hang)
    replay | head -n 14
    touch "$STUB_DIR/hanging"
    sleep 300 ;;
  json_fixed)
    echo "fixed" > app.txt
    echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"structured_output\":{\"status\":\"fixed\",\"key\":\"$key\",\"title\":\"App text was broken\"}}" ;;
esac
"#;

/// Replays the recorded event stream of a real `codex exec --json` run and
/// writes the report where `-o` says.
const CODEX_STUB: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.167.2"; exit 0; fi
printf '%s\n' "$@" > "$STUB_DIR/codex-args.log"
prompt=$(cat)
key=$(printf '%s\n' "$prompt" | sed -n 's/^- key: //p')
last=
previous=
for arg in "$@"; do
  if [ "$previous" = "-o" ]; then last=$arg; fi
  previous=$arg
done
echo "fixed" > app.txt
printf '{"status":"fixed","key":"%s","title":"App text was broken"}' "$key" > "$last"
cat "$STUB_CODEX_FIXTURE"
"#;

/// One request the receiver got.
struct Request {
    path: String,
    authorization: String,
    content_type: String,
    /// The body after gzip, if any, was undone.
    body: Vec<u8>,
}

/// A local stand-in for Traceway's OTLP/HTTP endpoints. Like the real
/// thing, it answers 401 to a token it does not know.
struct Receiver {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .unwrap_or_default()
}

fn serve(stream: TcpStream, requests: Arc<Mutex<Vec<Request>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    // One connection carries many requests.
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                headers.push((key.trim().to_string(), value.trim().to_string()));
            }
        }
        let length: usize = header(&headers, "content-length").parse().unwrap_or(0);
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        if header(&headers, "content-encoding").eq_ignore_ascii_case("gzip") {
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(&body[..])
                .read_to_end(&mut plain)
                .expect("the body is not valid gzip");
            body = plain;
        }
        // Like Traceway, anything but the OTLP paths is a 404. That also
        // keeps a stray probe of the port out of what the tests look at.
        if path != "/api/otel/v1/traces" && path != "/api/otel/v1/logs" {
            let _ = writer.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            continue;
        }
        let authorization = header(&headers, "authorization").to_string();
        let known = authorization == format!("Bearer {TOKEN}");
        requests.lock().unwrap().push(Request {
            path,
            authorization,
            content_type: header(&headers, "content-type").to_string(),
            body,
        });
        let response = if known {
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\n\r\n"
                .to_string()
        } else {
            let body = r#"{"error":"invalid project token"}"#;
            format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        if writer.write_all(response.as_bytes()).is_err() {
            return;
        }
    }
}

impl Receiver {
    fn start() -> Receiver {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let requests = shared.clone();
                std::thread::spawn(move || serve(stream, requests));
            }
        });
        Receiver { port, requests }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Every span received so far.
    fn spans(&self) -> Vec<Span> {
        let mut spans = Vec::new();
        for request in self.requests.lock().unwrap().iter() {
            if request.path != "/api/otel/v1/traces" || request.content_type.contains("json") {
                continue;
            }
            assert_eq!(request.content_type, "application/x-protobuf");
            let decoded = ExportTraceServiceRequest::decode(&request.body[..])
                .expect("the body is not an OTLP trace export");
            for resource_spans in decoded.resource_spans {
                let resource = resource_spans
                    .resource
                    .map(|r| r.attributes)
                    .unwrap_or_default();
                for scope in resource_spans.scope_spans {
                    for span in scope.spans {
                        spans.push(Span {
                            name: span.name,
                            kind: span.kind,
                            trace_id: hex(&span.trace_id),
                            span_id: hex(&span.span_id),
                            parent_id: hex(&span.parent_span_id),
                            start: span.start_time_unix_nano,
                            attributes: span.attributes,
                            events: span
                                .events
                                .into_iter()
                                .map(|e| (e.name, e.attributes))
                                .collect(),
                            links: span.links.iter().map(|l| hex(&l.span_id)).collect(),
                            error: span.status.is_some_and(|s| s.code == STATUS_ERROR),
                            resource: resource.clone(),
                        });
                    }
                }
            }
        }
        spans.sort_by_key(|s| s.start);
        spans
    }

    /// Every log record received so far.
    fn logs(&self) -> Vec<Log> {
        let mut logs = Vec::new();
        for request in self.requests.lock().unwrap().iter() {
            if request.path != "/api/otel/v1/logs" || request.content_type.contains("json") {
                continue;
            }
            let decoded = ExportLogsServiceRequest::decode(&request.body[..])
                .expect("the body is not an OTLP logs export");
            for resource_logs in decoded.resource_logs {
                for scope in resource_logs.scope_logs {
                    for record in scope.log_records {
                        let body = match record.body.and_then(|b| b.value) {
                            Some(any_value::Value::StringValue(text)) => text,
                            other => format!("{other:?}"),
                        };
                        logs.push(Log {
                            body,
                            severity: record.severity_text,
                            trace_id: hex(&record.trace_id),
                            attributes: record.attributes,
                        });
                    }
                }
            }
        }
        logs
    }

    /// Everything received, as text, to look for what must not be there.
    fn everything(&self) -> String {
        format!("{:?}{:?}", self.spans(), self.logs())
    }

    fn wait_for(&self, what: &str, found: impl Fn(&Receiver) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !found(self) {
            assert!(Instant::now() < deadline, "the receiver never got {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone)]
struct Span {
    name: String,
    kind: i32,
    trace_id: String,
    span_id: String,
    parent_id: String,
    start: u64,
    attributes: Vec<KeyValue>,
    events: Vec<(String, Vec<KeyValue>)>,
    links: Vec<String>,
    error: bool,
    resource: Vec<KeyValue>,
}

#[derive(Debug)]
struct Log {
    body: String,
    severity: String,
    trace_id: String,
    attributes: Vec<KeyValue>,
}

fn value<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a any_value::Value> {
    attributes
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|v| v.value.as_ref())
}

fn string(attributes: &[KeyValue], key: &str) -> String {
    match value(attributes, key) {
        Some(any_value::Value::StringValue(text)) => text.clone(),
        other => panic!("{key} is not a string attribute: {other:?}"),
    }
}

impl Span {
    fn text(&self, key: &str) -> String {
        match value(&self.attributes, key) {
            Some(any_value::Value::StringValue(text)) => text.clone(),
            other => panic!("{key} on `{}` is not a string: {other:?}", self.name),
        }
    }

    /// The attribute as an OTLP integer. A number sent as a string would be
    /// stored as 0 by Traceway.
    fn int(&self, key: &str) -> i64 {
        match value(&self.attributes, key) {
            Some(any_value::Value::IntValue(n)) => *n,
            other => panic!("{key} on `{}` is not an integer: {other:?}", self.name),
        }
    }

    fn double(&self, key: &str) -> f64 {
        match value(&self.attributes, key) {
            Some(any_value::Value::DoubleValue(n)) => *n,
            other => panic!("{key} on `{}` is not a double: {other:?}", self.name),
        }
    }

    fn has(&self, key: &str) -> bool {
        value(&self.attributes, key).is_some()
    }

    fn exceptions(&self) -> Vec<String> {
        self.events
            .iter()
            .filter(|(name, _)| name == "exception")
            .map(|(_, attributes)| string(attributes, "exception.type"))
            .collect()
    }
}

fn named<'a>(spans: &'a [Span], name: &str) -> &'a Span {
    spans.iter().find(|s| s.name == name).unwrap_or_else(|| {
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        panic!("no span named `{name}` in {names:?}")
    })
}

fn chats(spans: &[Span]) -> Vec<&Span> {
    spans
        .iter()
        .filter(|s| s.name.starts_with("chat "))
        .collect()
}

struct Env {
    _root: tempfile::TempDir,
    dir: PathBuf,
    repo: PathBuf,
    bare: PathBuf,
    stubs: PathBuf,
    config: PathBuf,
}

fn sh(dir: &Path, command: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`{command}` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn write_stub(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The same world as `e2e.rs`: a repo with a bare remote, one open page
/// about one issue, and stubs for every tool. `telemetry` is the YAML of
/// the telemetry section, or empty for none.
fn setup(telemetry: &str, extra_runtime: &str) -> Env {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let repo = dir.join("demo");
    let bare = dir.join("origin.git");
    let stubs = dir.join("stubs");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&stubs).unwrap();

    sh(&dir, "git init --bare --quiet -b main origin.git");
    sh(
        &repo,
        "git init --quiet -b main && git config user.email sre@example.com && \
         git config user.name 'SRE Test' && git config commit.gpgsign false && \
         echo broken > app.txt && git add -A && git commit --quiet -m init && \
         git remote add origin ../origin.git && git push --quiet origin main",
    );

    write_stub(&stubs, "traceway", TRACEWAY_STUB);
    write_stub(&stubs, "traceway-write", TRACEWAY_WRITE_STUB);
    write_stub(&stubs, "gh", GH_STUB);
    write_stub(&stubs, "claude", CLAUDE_STUB);
    write_stub(&stubs, "codex", CODEX_STUB);

    let page = format!(
        r#"{{"id":42,"organizationId":3,"projectId":"{PROJECT}","ruleId":7,"ruleName":"New errors","ruleType":"new_error","subject":"New error in Demo","body":"New error\n\nHash: {HASH}","url":"/issues/{HASH}","severity":"critical","urgency":"high","status":"open","eventCount":1,"createdAt":"2026-11-25T21:56:00Z","issueHash":"{HASH}"}}"#
    );
    fs::write(
        stubs.join("pages.json"),
        format!(r#"{{"data":[{page}],"pagination":{{"page":1,"pageSize":100,"total":1,"totalPages":1}}}}"#),
    )
    .unwrap();
    fs::write(
        stubs.join("page.json"),
        format!(r#"{{"page":{page},"notifications":[],"users":{{}}}}"#),
    )
    .unwrap();
    fs::write(
        stubs.join("exception.json"),
        format!(
            r#"{{"group":{{"exceptionHash":"{HASH}","stackTrace":"boom\nmain()","firstSeen":"2026-11-25T21:55:32Z","lastSeen":"2026-11-25T23:10:00Z","count":9}},"occurrences":[{{"id":"0b7e7d0c-1111-2222-3333-444455556666","exceptionHash":"{HASH}","stackTrace":"boom\nmain() app.txt:1","recordedAt":"2026-11-25T23:10:00Z"}}],"pagination":{{"page":1,"pageSize":100,"total":1,"totalPages":1}}}}"#
        ),
    )
    .unwrap();

    let config = dir.join("config.yaml");
    fs::write(
        &config,
        format!(
            r#"agent:
  tool: claude-code
  model: opus
  timeout_minutes: 2
  binary: {stubs}/claude
traceway:
  server_url: http://localhost:1
  profile: test
  poll_interval_seconds: 5
  binary: {stubs}/traceway
  write_binary: {stubs}/traceway-write
  skills_dir: {dir}/no-skill-here
forge:
  binary: {stubs}/gh
projects:
  - traceway_project: Demo
    repos:
      - path: {repo}
runtime:
  work_dir: {dir}/work
  state_file: {dir}/state/state.json
  log_dir: {dir}/logs
{extra_runtime}
{telemetry}
"#,
            stubs = stubs.display(),
            dir = dir.display(),
            repo = repo.display(),
        ),
    )
    .unwrap();

    Env {
        _root: root,
        dir,
        repo,
        bare,
        stubs,
        config,
    }
}

fn telemetry_section(url: &str, token: &str, extra: &str) -> String {
    format!(
        "telemetry:\n  url: {url}\n  token: {token}\n  service_name: sre-agent-e2e\n  \
         environment: test\n{extra}"
    )
}

impl Env {
    /// Switch the config from Claude Code to Codex.
    fn use_codex(&self) {
        let config = fs::read_to_string(&self.config)
            .unwrap()
            .replace("tool: claude-code", "tool: codex")
            .replace("model: opus", "model: gpt-5.5-codex")
            .replace("stubs/claude\n", "stubs/codex\n");
        assert!(config.contains("stubs/codex\n"));
        fs::write(&self.config, config).unwrap();
    }

    fn command(&self, scenario: &str, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env("STUB_DIR", &self.stubs)
            .env("STUB_SCENARIO", scenario)
            .env("STUB_FIXTURE", FIXTURE)
            .env("STUB_CODEX_FIXTURE", CODEX_FIXTURE)
            // The config file is the only source of the endpoint and token.
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
            .env(
                "OTEL_EXPORTER_OTLP_HEADERS",
                "Authorization=Bearer from-the-environment",
            );
        command
    }

    fn run(&self, scenario: &str, args: &[&str]) -> Output {
        self.command(scenario, args).output().unwrap()
    }

    /// Start the binary and leave it running. Its stderr goes to a file.
    fn spawn(&self, scenario: &str, args: &[&str]) -> Child {
        let stderr = fs::File::create(self.dir.join("stderr.log")).unwrap();
        self.command(scenario, args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default()
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.stubs.join(name)).unwrap_or_default()
    }

    fn state(&self) -> serde_json::Value {
        let text = fs::read_to_string(self.dir.join("state/state.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn saved_logs(&self) -> String {
        fs::read_dir(self.dir.join("logs"))
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn signal(pid: u32, name: &str) {
    let status = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "kill -{name} {pid} failed");
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_job_is_exported_as_a_task_with_its_logs_and_its_conversation() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    // The tool quotes the telemetry token in its report, as one that read
    // the config file could.
    fs::write(env.stubs.join("leak.txt"), TOKEN).unwrap();

    let out = env.run("stream_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));

    // With telemetry on, the tool is asked for its event stream, with the
    // optional flags its `--help` lists.
    let args = env.log("claude-args.log");
    for flag in [
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--forward-subagent-text",
    ] {
        assert!(
            args.lines().any(|l| l == flag),
            "claude was not given {flag}"
        );
    }

    // Every request went to a Traceway OTLP path with the token from the
    // config file, as protobuf.
    {
        let requests = receiver.requests.lock().unwrap();
        assert!(!requests.is_empty());
        for path in ["/api/otel/v1/traces", "/api/otel/v1/logs"] {
            assert!(
                requests.iter().any(|r| r.path == path),
                "nothing sent to {path}"
            );
        }
        for request in requests.iter() {
            assert_eq!(request.authorization, format!("Bearer {TOKEN}"));
            assert_eq!(request.content_type, "application/x-protobuf");
            assert!(request.body.len() < 10 * 1024 * 1024);
        }
    }

    let spans = receiver.spans();
    // The job is one trace with a CONSUMER root (a Traceway Task).
    let job = named(&spans, "sre-job");
    assert_eq!(job.kind, KIND_CONSUMER);
    assert_eq!(job.parent_id, "");
    assert_eq!(job.text("sre.job.outcome"), "pr");
    assert_eq!(job.text("sre.job.key"), HASH);
    assert_eq!(job.text("sre.traceway.project.id"), PROJECT);
    assert_eq!(job.text("sre.agent.tool"), "Claude Code");
    assert_eq!(
        job.text("sre.job.urls"),
        "https://github.com/acme/demo/pull/7"
    );
    assert_eq!(job.text("sre.agent.status"), "fixed");
    assert!(!job.error);
    assert_eq!(string(&job.resource, "service.name"), "sre-agent-e2e");
    assert_eq!(string(&job.resource, "deployment.environment.name"), "test");
    assert_eq!(
        string(&job.resource, "service.version"),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(string(&job.resource, "sre.process.role"), "worker");
    let job_id = job.text("sre.job.id");

    // A span per phase, in the job's trace, under the job.
    for phase in [
        "sre.collect_facts",
        "sre.worktree",
        "sre.agent_run",
        "sre.validate",
        "sre.publish",
        "sre.acknowledge",
        "sre.cleanup",
    ] {
        let span = named(&spans, phase);
        assert_eq!(span.kind, KIND_INTERNAL);
        assert_eq!(span.trace_id, job.trace_id, "{phase}");
        assert_eq!(span.parent_id, job.span_id, "{phase}");
    }
    // Subprocesses are spans under the phase that ran them.
    let agent_run = named(&spans, "sre.agent_run");
    let claude = spans
        .iter()
        .find(|s| {
            s.name == "exec claude"
                && s.has("sre.process.stdout_bytes")
                && s.int("sre.process.stdout_bytes") > 1000
        })
        .expect("no span for the claude run");
    assert_eq!(claude.parent_id, agent_run.span_id);
    assert_eq!(claude.int("process.exit.code"), 0);
    assert_eq!(
        named(&spans, "exec gh pr create").parent_id,
        named(&spans, "sre.publish").span_id
    );
    assert_eq!(named(&spans, "exec git push").trace_id, job.trace_id);
    assert_eq!(agent_run.int("sre.agent.model_calls"), 11);
    assert_eq!(agent_run.int("sre.agent.subagents"), 1);
    assert_eq!(agent_run.text("sre.agent.result"), "success");

    // The conversation: one CLIENT span per model call, in the job's trace,
    // all with the job id as the conversation and the project as the user.
    let calls = chats(&spans);
    assert_eq!(calls.len(), 11);
    let mut names: Vec<String> = Vec::new();
    for call in &calls {
        assert_eq!(call.kind, KIND_CLIENT);
        assert_eq!(call.trace_id, job.trace_id);
        assert_eq!(call.text("gen_ai.conversation.id"), job_id);
        assert_eq!(call.text("user.id"), PROJECT);
        assert_eq!(call.text("gen_ai.operation.name"), "chat");
        assert_eq!(call.text("gen_ai.provider.name"), "anthropic");
        assert_eq!(call.text("gen_ai.response.model"), "claude-haiku-5-5");
        assert!(call.int("gen_ai.usage.input_tokens") > 0);
        assert!(call.int("gen_ai.usage.output_tokens") > 0);
        assert!(call.double("gen_ai.usage.input_cost") > 0.0);
        assert!(call.double("gen_ai.usage.output_cost") > 0.0);
        let prompt: serde_json::Value = serde_json::from_str(&call.text("gen_ai.prompt")).unwrap();
        assert!(prompt["messages"].as_array().is_some_and(|m| !m.is_empty()));
        let completion: serde_json::Value =
            serde_json::from_str(&call.text("gen_ai.completion")).unwrap();
        assert!(completion["content"].is_array());
        assert!(!call.has("gen_ai.input.messages") && !call.has("gen_ai.output.messages"));
        names.push(call.text("trace.name"));
    }
    names.sort();
    names.dedup();
    assert_eq!(
        names,
        ["SRE Agent", "SRE Agent / general-purpose sub-agent"]
    );
    // The main agent was asked for `opus`, and that names its spans.
    assert!(calls.iter().any(|c| c.name == "chat opus"));

    // Tools are plain spans, and nothing but a model call carries `gen_ai.*`.
    let tools: Vec<&Span> = spans
        .iter()
        .filter(|s| s.name.starts_with("execute_tool "))
        .collect();
    assert_eq!(tools.len(), 11);
    for tool in &tools {
        assert_eq!(tool.kind, KIND_INTERNAL);
        assert_eq!(tool.trace_id, job.trace_id);
        assert!(tool.has("tool.name") && tool.has("tool.call.id"));
    }
    for span in &spans {
        let model_call = span.name.starts_with("chat ");
        for kv in &span.attributes {
            assert!(
                model_call || !kv.key.starts_with("gen_ai."),
                "{} on `{}`",
                kv.key,
                span.name
            );
            assert!(
                !kv.key.starts_with("exception."),
                "{} as an attribute",
                kv.key
            );
        }
    }

    // The poll cycle that found the page is a Task too, and the job links
    // back to it.
    let poll = spans
        .iter()
        .find(|s| s.name == "sre-poll" && s.events.iter().any(|(name, _)| name == "job.started"))
        .expect("no poll span that started the job");
    assert_eq!(poll.kind, KIND_CONSUMER);
    assert_ne!(poll.trace_id, job.trace_id);
    assert_eq!(job.links, std::slice::from_ref(&poll.span_id));
    assert!(
        spans
            .iter()
            .any(|s| s.parent_id == poll.span_id && s.name.starts_with("exec traceway"))
    );

    // The daemon's log lines arrive as OTLP logs, and the ones written by
    // the job carry the job's trace id.
    let logs = receiver.logs();
    let starting = logs
        .iter()
        .find(|l| l.body == "starting job")
        .unwrap_or_else(|| panic!("no `starting job` line in {logs:?}"));
    assert_eq!(starting.severity, "INFO");
    assert_eq!(starting.trace_id, job.trace_id);
    assert_eq!(string(&starting.attributes, "job"), job_id);
    let finished = logs.iter().find(|l| l.body == "job finished").unwrap();
    assert_eq!(finished.trace_id, job.trace_id);
    assert!(logs.iter().any(|l| l.body.starts_with("polling every")));

    // The token the tool quoted is nowhere: not in what was exported, not
    // in the pull request, the commit, the saved log or the daemon's output.
    assert!(
        !receiver.everything().contains(TOKEN),
        "the token was exported"
    );
    assert!(receiver.everything().contains("[redacted-telemetry-token]"));
    assert!(!env.log("pr-body.md").contains(TOKEN));
    assert!(!env.log("gh.log").contains(TOKEN));
    assert!(!env.saved_logs().contains(TOKEN));
    assert!(env.saved_logs().contains("[redacted-telemetry-token]"));
    assert!(!sh(&env.bare, "git log --all --format=%B").contains(TOKEN));
    assert!(!text(&out).contains(TOKEN));
    assert!(
        !fs::read_to_string(env.dir.join("state/state.json"))
            .unwrap()
            .contains(TOKEN)
    );
    // And the coding tool's environment holds no telemetry credentials.
    let tool_env = env.log("claude-env.txt");
    assert!(!tool_env.contains(TOKEN));
    assert!(!tool_env.contains("OTEL_EXPORTER_OTLP"), "{tool_env}");
}

#[test]
fn a_fix_that_contains_the_telemetry_token_is_never_pushed() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    // The tool read the config file and wrote the token into its change.
    fs::write(env.stubs.join("leak.txt"), TOKEN).unwrap();
    let out = env.run("stream_token_in_fix", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));

    // No branch, no pull request: an issue that says why.
    let gh = env.log("gh.log");
    assert!(!gh.contains("pr create"), "{gh}");
    assert!(gh.contains("issue create"), "{}", text(&out));
    assert_eq!(
        sh(&env.bare, "git branch --list --format='%(refname:short)'").trim(),
        "main"
    );
    let body = env.log("issue-body.md");
    assert!(body.contains("telemetry token"), "{body}");
    for place in [
        body,
        gh,
        env.saved_logs(),
        text(&out),
        receiver.everything(),
    ] {
        assert!(!place.contains(TOKEN));
    }
    assert_eq!(
        fs::read_to_string(env.repo.join("app.txt")).unwrap(),
        "broken\n"
    );

    // And it is on record as a failure of the run.
    let spans = receiver.spans();
    assert_eq!(
        named(&spans, "sre.validate").exceptions(),
        ["CodingToolLeakedToken"]
    );
    let job = named(&spans, "sre-job");
    assert_eq!(job.text("sre.job.outcome"), "issue");
    assert_eq!(job.text("sre.agent.failure"), "CodingToolLeakedToken");
}

#[test]
fn a_tool_that_crashes_still_exports_its_conversation_and_an_issue() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    let out = env.run("stream_crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.state()["handled"][HASH]["outcome"], "failed");

    let spans = receiver.spans();
    let job = named(&spans, "sre-job");
    assert_eq!(job.kind, KIND_CONSUMER);
    assert!(job.error);
    assert_eq!(job.text("sre.job.outcome"), "failed");
    assert_eq!(job.text("error.type"), "AgentRunFailed");
    assert_eq!(job.text("sre.agent.failure"), "CodingToolCrashed");

    // The failure is an exception event on the phase it happened in, which
    // Traceway files as an Issue linked to the job's Task.
    let agent_run = named(&spans, "sre.agent_run");
    assert!(agent_run.error);
    assert_eq!(agent_run.exceptions(), ["CodingToolCrashed"]);
    let (_, exception) = agent_run
        .events
        .iter()
        .find(|(name, _)| name == "exception")
        .unwrap();
    assert!(string(exception, "exception.message").contains("printed no result"));
    assert!(string(exception, "exception.stacktrace").starts_with("CodingToolCrashed: "));
    assert!(agent_run.text("sre.agent.stderr_tail").contains("boom"));
    assert_eq!(agent_run.int("sre.agent.exit_code"), 1);
    assert_eq!(agent_run.text("sre.agent.run_failure"), "CodingToolCrashed");

    // The tool never printed the result that prices its calls. They are
    // exported all the same, and say why they have no billed cost.
    let calls = chats(&spans);
    assert_eq!(calls.len(), 2, "the two calls made before the crash");
    for call in &calls {
        assert_eq!(call.kind, KIND_CLIENT);
        assert_eq!(call.trace_id, job.trace_id);
        assert_eq!(call.text("sre.agent.run_failure"), "CodingToolCrashed");
        assert_eq!(call.text("sre.cost.source"), "unknown");
        assert!(!call.has("gen_ai.usage.input_cost"));
        assert!(call.int("gen_ai.usage.input_tokens") > 0);
        assert!(call.has("gen_ai.prompt"));
    }
    assert!(spans.iter().any(|s| s.name == "execute_tool Bash"));

    // The warning the daemon logged about it is correlated with the job.
    let logs = receiver.logs();
    let failed = logs
        .iter()
        .find(|l| l.body.starts_with("job failed"))
        .unwrap_or_else(|| panic!("no `job failed` line in {logs:?}"));
    assert_eq!(failed.severity, "WARN");
    assert_eq!(failed.trace_id, job.trace_id);
}

#[test]
fn a_codex_job_is_exported_with_its_conversation() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    env.use_codex();
    let out = env.run("codex", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));
    // With telemetry on, Codex is asked for its events as JSON lines.
    assert!(env.log("codex-args.log").lines().any(|l| l == "--json"));

    let spans = receiver.spans();
    let job = named(&spans, "sre-job");
    assert_eq!(job.kind, KIND_CONSUMER);
    assert_eq!(job.text("sre.job.outcome"), "pr");
    assert_eq!(job.text("sre.agent.tool"), "Codex");
    let job_id = job.text("sre.job.id");
    let calls = chats(&spans);
    assert_eq!(calls.len(), 5);
    for call in &calls {
        assert_eq!(call.kind, KIND_CLIENT);
        assert_eq!(call.name, "chat gpt-5.5-codex");
        assert_eq!(call.trace_id, job.trace_id);
        assert_eq!(call.text("gen_ai.provider.name"), "openai");
        assert_eq!(call.text("gen_ai.conversation.id"), job_id);
        assert_eq!(call.text("user.id"), PROJECT);
        assert_eq!(call.text("trace.name"), "SRE Agent");
        assert!(call.int("gen_ai.usage.input_tokens") >= 0);
        // Codex prices nothing, so no cost is made up.
        assert!(!call.has("gen_ai.usage.input_cost"));
        assert!(call.has("gen_ai.prompt"));
    }
    // The turn's tokens are on its last call.
    assert_eq!(
        calls.last().unwrap().int("gen_ai.usage.input_tokens"),
        68738
    );
    assert_eq!(calls.last().unwrap().int("gen_ai.usage.output_tokens"), 149);
    let tools: Vec<&Span> = spans
        .iter()
        .filter(|s| s.name == "execute_tool shell")
        .collect();
    assert_eq!(tools.len(), 4);
    assert!(tools.iter().all(|t| t.trace_id == job.trace_id));
}

#[test]
fn sigterm_in_the_middle_of_a_job_flushes_what_was_recorded() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    // A long-running worker waits for alerts that fire close together
    // before it starts a job. This test wants the job now.
    let config = env.dir.join("config.yaml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("incidents:\n  group_window_seconds: 0\n");
    fs::write(&config, text).unwrap();
    let mut child = env.spawn("stream_hang", &["run"]);
    // The tool has made two model calls and now hangs in the third.
    wait_until("the coding tool to hang", || {
        env.stubs.join("hanging").exists()
    });
    std::thread::sleep(Duration::from_millis(300));
    signal(child.id(), "TERM");
    let status = child.wait().unwrap();
    assert!(status.success(), "{}", env.stderr());
    assert!(
        env.stderr().contains("received SIGTERM"),
        "{}",
        env.stderr()
    );
    // The worktree is gone and the page will be picked up again.
    assert_eq!(env.state()["active_jobs"], serde_json::json!({}));
    assert_eq!(sh(&env.repo, "git worktree list").lines().count(), 1);

    let spans = receiver.spans();
    let job = named(&spans, "sre-job");
    assert_eq!(job.text("sre.job.outcome"), "aborted");
    assert!(job.error);
    let calls = chats(&spans);
    assert_eq!(calls.len(), 2, "{}", env.stderr());
    for call in &calls {
        assert_eq!(call.trace_id, job.trace_id);
        assert_eq!(call.text("sre.agent.run_failure"), "CodingToolAborted");
        assert!(call.has("gen_ai.prompt"));
    }
    let claude = spans
        .iter()
        .find(|s| s.name == "exec claude" && s.has("sre.process.aborted"))
        .expect("no aborted claude span");
    assert_eq!(claude.trace_id, job.trace_id);
    assert!(
        receiver
            .logs()
            .iter()
            .any(|l| l.body == "received SIGTERM, shutting down")
    );
}

#[test]
fn a_dead_telemetry_endpoint_never_fails_or_stalls_a_job() {
    // Nothing listens here, and one endpoint answers 401 to everything.
    let rejecting = Receiver::start();
    for url in ["http://127.0.0.1:1".to_string(), rejecting.url()] {
        let env = setup(&telemetry_section(&url, "not-the-right-token-0000", ""), "");
        let started = Instant::now();
        let out = env.run("stream_fixed", &["--once"]);
        assert!(out.status.success(), "{}", text(&out));
        assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));
        assert_eq!(env.state()["handled"][HASH]["outcome"], "pr_opened");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the run took {:?}",
            started.elapsed()
        );
        assert!(!text(&out).contains("not-the-right-token-0000"));
    }
    // The endpoint that turned the token down was really asked.
    let requests = rejecting.requests.lock().unwrap();
    assert!(!requests.is_empty());
    let seen: Vec<(&str, &str, usize)> = requests
        .iter()
        .map(|r| (r.path.as_str(), r.authorization.as_str(), r.body.len()))
        .collect();
    assert!(
        requests
            .iter()
            .all(|r| r.authorization == "Bearer not-the-right-token-0000"),
        "{seen:?}"
    );
}

#[test]
fn without_a_telemetry_section_the_tool_runs_as_before() {
    let env = setup("", "");
    let out = env.run("json_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));
    let args = env.log("claude-args.log");
    let args: Vec<&str> = args.lines().collect();
    let format = args.iter().position(|a| *a == "--output-format").unwrap();
    assert_eq!(args[format + 1], "json");
    for flag in [
        "--verbose",
        "--include-partial-messages",
        "--forward-subagent-text",
    ] {
        assert!(!args.contains(&flag), "{flag} without telemetry");
    }
    assert!(
        env.log("claude-help.log").is_empty(),
        "`claude --help` was probed"
    );
}

#[test]
fn content_capture_can_be_turned_off() {
    let receiver = Receiver::start();
    let env = setup(
        &telemetry_section(&receiver.url(), TOKEN, "  capture_content: false\n"),
        "",
    );
    let out = env.run("stream_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    let spans = receiver.spans();
    let calls = chats(&spans);
    assert_eq!(calls.len(), 11);
    for span in &spans {
        for key in [
            "gen_ai.prompt",
            "gen_ai.completion",
            "tool.args",
            "tool.result",
            "agent.result",
        ] {
            assert!(!span.has(key), "{key} on `{}`", span.name);
        }
    }
    for call in &calls {
        assert!(call.int("gen_ai.usage.input_tokens") > 0);
        assert!(call.double("gen_ai.usage.input_cost") > 0.0);
    }
    // What the tool read and said stays out, in every signal.
    assert!(!receiver.everything().contains("notes.txt"));
}

#[test]
fn check_verifies_the_telemetry_url_and_token() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    let out = env.run("stream_fixed", &["--check", "--offline"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        stdout.contains(&format!(
            "PASS  telemetry: {} accepts the token for traces and logs",
            receiver.url()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("OpenTelemetry"), "{stdout}");
    // The check itself exports nothing.
    assert!(receiver.spans().is_empty() && receiver.logs().is_empty());

    let wrong = fs::read_to_string(&env.config)
        .unwrap()
        .replace(TOKEN, "a-token-traceway-does-not-know");
    fs::write(&env.config, wrong).unwrap();
    let out = env.run("stream_fixed", &["--check", "--offline"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.contains("FAIL  telemetry"), "{stdout}");
    assert!(stdout.contains("rejected the token (HTTP 401)"), "{stdout}");
    assert!(!text(&out).contains("a-token-traceway-does-not-know"));

    // A URL that is not a Traceway instance.
    let unreachable = fs::read_to_string(&env.config)
        .unwrap()
        .replace(&receiver.url(), "http://127.0.0.1:1");
    fs::write(&env.config, unreachable).unwrap();
    let out = env.run("stream_fixed", &["--check", "--offline"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("FAIL  telemetry: cannot reach"));
}

#[test]
fn the_supervisor_reports_a_worker_that_was_killed() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    // Nothing to work on: the worker only polls.
    fs::write(env.stubs.join("no-pages"), "").unwrap();
    let mut supervisor = env.spawn("stream_fixed", &["supervise"]);

    let worker_pid = || -> Option<u32> {
        env.stderr()
            .lines()
            .find_map(|l| l.split("worker started, pid ").nth(1)?.trim().parse().ok())
    };
    wait_until("the worker to start", || worker_pid().is_some());
    // Let it get as far as holding the lock, then kill it hard.
    wait_until("the worker to poll", || {
        env.log("traceway.log").contains("pages list")
    });
    signal(worker_pid().unwrap(), "KILL");

    // The supervisor files it at once, as an exception Traceway turns into
    // an Issue.
    receiver.wait_for("the worker crash", |r| {
        r.spans().iter().any(|s| s.name == "sre.error")
    });
    let spans = receiver.spans();
    let crash = named(&spans, "sre.error");
    assert_eq!(crash.exceptions(), ["WorkerKilled"]);
    assert!(crash.error);
    assert_eq!(crash.int("sre.worker.signal"), 9);
    assert_eq!(crash.int("sre.worker.pid"), worker_pid().unwrap() as i64);
    assert_eq!(string(&crash.resource, "sre.process.role"), "supervisor");

    signal(supervisor.id(), "TERM");
    let status = supervisor.wait().unwrap();
    assert_eq!(status.code(), Some(143), "{}", env.stderr());
    // Its own log lines were exported too.
    assert!(
        receiver
            .logs()
            .iter()
            .any(|l| l.body.starts_with("worker was killed by a signal"))
    );
}

#[test]
fn a_job_left_behind_by_a_dead_worker_is_reported_at_the_next_start() {
    let receiver = Receiver::start();
    let env = setup(&telemetry_section(&receiver.url(), TOKEN, ""), "");
    fs::write(env.stubs.join("no-pages"), "").unwrap();
    let job_dir = env.dir.join("work/deadbeefdeadbeef-20261101000000");
    fs::create_dir_all(&job_dir).unwrap();
    fs::create_dir_all(env.dir.join("state")).unwrap();
    fs::write(
        env.dir.join("state/state.json"),
        serde_json::json!({
            "version": 0,
            "handled": {},
            "active_jobs": {
                "deadbeefdeadbeef-20261101000000": {
                    "key": "deadbeefdeadbeef",
                    "started_at": "2026-11-01T00:00:00Z",
                    "job_dir": job_dir,
                    "worktrees": []
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let out = env.run("stream_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!job_dir.exists());
    let spans = receiver.spans();
    let interrupted = named(&spans, "sre.error");
    assert_eq!(interrupted.exceptions(), ["JobInterrupted"]);
    assert_eq!(
        interrupted.text("sre.job.id"),
        "deadbeefdeadbeef-20261101000000"
    );
    assert_eq!(interrupted.text("sre.job.key"), "deadbeefdeadbeef");
}

/// Not part of the normal suite: sends the same flow to a real Traceway
/// instance, so what the dashboard makes of it can be checked by hand or by
/// a script. Set `SRE_E2E_TRACEWAY_URL` and `SRE_E2E_TRACEWAY_TOKEN` (the
/// token of an OpenTelemetry project) and run
/// `cargo test --test telemetry_e2e -- --ignored --nocapture real_traceway`.
#[test]
#[ignore = "needs a running Traceway instance"]
fn real_traceway_receives_a_fixed_job_and_a_failed_one() {
    let url = std::env::var("SRE_E2E_TRACEWAY_URL").expect("SRE_E2E_TRACEWAY_URL is not set");
    let token = std::env::var("SRE_E2E_TRACEWAY_TOKEN").expect("SRE_E2E_TRACEWAY_TOKEN is not set");
    let section = format!(
        "telemetry:\n  url: {url}\n  token: {token}\n  service_name: sre-agent-e2e\n  \
         environment: test\n"
    );

    // The setup itself: `--check` must accept the URL and the token.
    let env = setup(&section, "");
    let out = env.run("stream_fixed", &["--check", "--offline"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("PASS  telemetry"), "{stdout}");

    // A job that ends in a pull request. The tool quotes the token.
    fs::write(env.stubs.join("leak.txt"), &token).unwrap();
    let out = env.run("stream_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));
    println!("fixed job: conversation {}", conversation_of(&out));

    // A job whose tool crashes. Job ids are stamped to the second, so the
    // two jobs must not start within the same one.
    std::thread::sleep(Duration::from_millis(1500));
    let env = setup(&section, "");
    let out = env.run("stream_crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.state()["handled"][HASH]["outcome"], "failed");
    println!("crashed job: conversation {}", conversation_of(&out));

    // The same with Codex.
    std::thread::sleep(Duration::from_millis(1500));
    let env = setup(&section, "");
    env.use_codex();
    let out = env.run("codex", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("gh.log").contains("pr create"), "{}", text(&out));
    println!("codex job: conversation {}", conversation_of(&out));

    // A worker that was killed in the middle of a job, seen at the next start.
    let env = setup(&section, "");
    fs::write(env.stubs.join("no-pages"), "").unwrap();
    fs::create_dir_all(env.dir.join("state")).unwrap();
    fs::write(
        env.dir.join("state/state.json"),
        serde_json::json!({"version": 0, "handled": {}, "active_jobs": {
            "deadbeefdeadbeef-20261101000000": {"key": "deadbeefdeadbeef",
                "started_at": "2026-11-01T00:00:00Z",
                "job_dir": env.dir.join("work/deadbeefdeadbeef-20261101000000"),
                "worktrees": []}}})
        .to_string(),
    )
    .unwrap();
    let out = env.run("stream_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
}

/// The job id (which is the conversation id) from the daemon's own log.
fn conversation_of(out: &Output) -> String {
    text(out)
        .lines()
        .find_map(|l| {
            l.split("job=")
                .nth(1)?
                .split_whitespace()
                .next()
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// Not part of the normal suite either: one small job run by the real
/// `claude` (it must be installed and logged in, and it costs a few cents),
/// exported to the real instance named by the same two variables. Everything
/// else is still a stub, so nothing is pushed anywhere.
#[test]
#[ignore = "needs a running Traceway instance and a logged-in claude"]
fn real_claude_session_reaches_a_real_traceway_instance() {
    let url = std::env::var("SRE_E2E_TRACEWAY_URL").expect("SRE_E2E_TRACEWAY_URL is not set");
    let token = std::env::var("SRE_E2E_TRACEWAY_TOKEN").expect("SRE_E2E_TRACEWAY_TOKEN is not set");
    let section = format!(
        "telemetry:\n  url: {url}\n  token: {token}\n  service_name: sre-agent-e2e\n  \
         environment: test\n"
    );
    let env = setup(&section, "");
    let config = fs::read_to_string(&env.config)
        .unwrap()
        .replace(
            "model: opus",
            "model: haiku\n  effort: low\n  max_budget_usd: 0.4",
        )
        .replace("timeout_minutes: 2", "timeout_minutes: 5")
        .replace(&format!("{}/claude\n", env.stubs.display()), "claude\n");
    assert!(config.contains("binary: claude\n"));
    fs::write(&env.config, config).unwrap();

    let out = env.run("unused", &["--once"]);
    println!("{}", text(&out).replace(&token, "[token]"));
    assert!(out.status.success());
    println!("real claude job: conversation {}", conversation_of(&out));
    println!("outcome: {}", env.state()["handled"][HASH]["outcome"]);
    println!("gh: {}", env.log("gh.log"));
}
