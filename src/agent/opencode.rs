//! OpenCode in non-interactive (`opencode run`) mode.
//!
//! OpenCode has no output schema, so the schema of the final answer goes
//! into the prompt and the answer is read out of the last message. Its
//! permissions come from a config passed in `OPENCODE_CONFIG_CONTENT`, which
//! OpenCode merges over the user's own.

use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::{
    AgentFailure, AgentRequest, AgentRun, CodingAgent, FailureKind, SCRUBBED_ENV, failure_parts,
    parse_output, path_with_prefix, prompt_with_schema, save_log, timeout,
};
use crate::config::{AgentConfig, PermissionMode};
use crate::exec::{Cmd, head, tail};

pub struct OpenCode {
    cfg: AgentConfig,
}

impl OpenCode {
    pub fn new(cfg: &AgentConfig) -> Self {
        OpenCode { cfg: cfg.clone() }
    }

    fn base(&self) -> Cmd {
        let mut cmd = Cmd::new(self.cfg.binary()).args(["run", "--format", "json"]);
        if let Some(model) = &self.cfg.model {
            cmd = cmd.args(["-m", model]);
        }
        // OpenCode calls a model's reasoning levels variants. A level the
        // model does not list is ignored and the model's default applies.
        if let Some(effort) = &self.cfg.effort {
            cmd = cmd.args(["--variant", effort]);
        }
        cmd.env("OPENCODE_DISABLE_AUTOUPDATE", "1")
    }
}

/// The `permission` section for this job. Restricted mode allows what the
/// Claude Code allowlist allows: file tools, the read-only shell commands and
/// the user's own, files outside the worktree only in the job's folders, and
/// nothing on the web. A permission OpenCode would ask about is answered
/// here, because nobody is there to answer it.
pub fn permissions(mode: PermissionMode, request: &AgentRequest) -> Value {
    if mode == PermissionMode::Bypass {
        return json!({"*": "allow"});
    }
    let mut bash = Map::new();
    bash.insert("*".into(), json!("deny"));
    let commands = super::claude::READ_COMMANDS
        .iter()
        .map(|c| c.to_string())
        .chain(
            request
                .allowed_commands
                .iter()
                .map(|c| c.trim().to_string()),
        );
    for command in commands.filter(|c| !c.is_empty()) {
        bash.insert(command.clone(), json!("allow"));
        bash.insert(format!("{command} *"), json!("allow"));
    }
    let mut outside = Map::new();
    outside.insert("*".into(), json!("deny"));
    for dir in request.extra_dirs.iter().chain(&request.sandbox_writable) {
        let dir = dir.display().to_string();
        outside.insert(dir.clone(), json!("allow"));
        outside.insert(format!("{}/**", dir.trim_end_matches('/')), json!("allow"));
    }
    json!({
        "*": "deny",
        "read": "allow",
        "edit": "allow",
        "glob": "allow",
        "grep": "allow",
        "list": "allow",
        "todowrite": "allow",
        "todoread": "allow",
        "skill": "allow",
        "bash": bash,
        "external_directory": outside,
        // Repeating a call is the model's business; asking would stall.
        "doom_loop": "allow",
    })
}

/// What `opencode run --format json` printed, read back: the text of the
/// last message, the tokens and cost of every model request, and errors.
#[derive(Debug, Default, PartialEq)]
struct Stream {
    final_text: String,
    session_id: Option<String>,
    steps: u64,
    cost_usd: f64,
    errors: Vec<String>,
}

fn read_stream(stdout: &str) -> Stream {
    let mut stream = Stream::default();
    let mut last_message = String::new();
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if stream.session_id.is_none() {
            stream.session_id = event
                .get("sessionID")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        let part = event.get("part").cloned().unwrap_or(Value::Null);
        match event.get("type").and_then(Value::as_str) {
            Some("text") => {
                // A message can come in several text parts; the answer is
                // the text of the last message that had any.
                let message = part.get("messageID").and_then(Value::as_str).unwrap_or("");
                if message != last_message {
                    last_message = message.to_string();
                    stream.final_text.clear();
                }
                stream
                    .final_text
                    .push_str(part.get("text").and_then(Value::as_str).unwrap_or(""));
            }
            Some("step_finish") => {
                stream.steps += 1;
                stream.cost_usd += part.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
            }
            Some("error") => stream.errors.push(error_message(&event)),
            _ => {}
        }
    }
    stream
}

/// The message of an `error` event, wherever this version put it.
pub fn error_message(event: &Value) -> String {
    let error = event.get("error").unwrap_or(event);
    error
        .pointer("/data/message")
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| head(&error.to_string(), 400).to_string())
}

#[async_trait]
impl CodingAgent for OpenCode {
    async fn version(&self) -> Result<String> {
        let out = Cmd::new(self.cfg.binary())
            .arg("--version")
            .timeout(Duration::from_secs(30))
            .run_ok()
            .await?;
        // Prints `1.19.6`.
        Ok(out.stdout.trim().to_string())
    }

    async fn smoke_test(&self) -> Result<String> {
        let out = self
            .base()
            .stdin("Reply with the single word: ok")
            .timeout(Duration::from_secs(180))
            .run()
            .await?;
        if out.timed_out {
            bail!("no answer within 3 minutes");
        }
        let stream = read_stream(&out.stdout);
        if out.code != 0 || stream.final_text.trim().is_empty() {
            let detail = stream
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| tail(out.stderr.trim(), 400).to_string());
            bail!("exit {}: {detail}", out.code);
        }
        Ok(format!(
            "answered \"{}\"",
            head(stream.final_text.trim(), 40)
        ))
    }

    async fn run(&self, request: &AgentRequest) -> Result<AgentRun> {
        std::fs::create_dir_all(&request.scratch_dir)?;
        let config = json!({
            "$schema": "https://opencode.ai/config.json",
            "autoupdate": false,
            "share": "disabled",
            "permission": permissions(self.cfg.permission_mode, request),
        });
        let observer = request.observer(&self.cfg);
        let mut cmd = self.base().args(&self.cfg.extra_args);
        if let Some(observer) = observer.clone() {
            cmd = cmd.on_stdout_line(move |line| {
                observer.feed(line);
                true
            });
        }
        cmd = cmd
            .cwd(&request.cwd)
            .env("PATH", path_with_prefix(&request.path_prefix))
            .env("OPENCODE_CONFIG_CONTENT", config.to_string())
            .stdin(prompt_with_schema(request))
            .timeout(timeout(&self.cfg))
            .own_group();
        for key in SCRUBBED_ENV {
            cmd = cmd.env_remove(key);
        }
        if let Some(observer) = &observer {
            cmd = cmd.stop_on(observer.stop_signal());
        }
        let display = cmd.display();
        let result = match cmd.run().await {
            Ok(out) => {
                save_log(&request.log_path, &display, &out.stdout, &out.stderr);
                match observer.as_ref().and_then(|o| o.stop_reason()) {
                    Some(reason) => Err(AgentFailure::error(FailureKind::Stopped, reason, &out)),
                    None => self.read_result(request, &out),
                }
            }
            Err(err) => Err(err),
        };
        if let Some(observer) = &observer {
            let failure = result.as_ref().err().map(failure_parts);
            observer.finish(
                failure
                    .as_ref()
                    .map(|(kind, message)| (kind.as_str(), message.as_str())),
            );
        }
        result
    }
}

impl OpenCode {
    /// Turn the finished process into a report, or into the reason there is
    /// none.
    fn read_result(&self, request: &AgentRequest, out: &crate::exec::Output) -> Result<AgentRun> {
        if out.timed_out {
            return Err(AgentFailure::error(
                FailureKind::Timeout,
                format!(
                    "OpenCode did not finish within {} minutes",
                    self.cfg.timeout_minutes
                ),
                out,
            ));
        }
        let stream = read_stream(&out.stdout);
        if stream.final_text.trim().is_empty() {
            let detail = stream
                .errors
                .last()
                .cloned()
                .unwrap_or_else(|| tail(out.stderr.trim(), 600).to_string());
            return Err(AgentFailure::error(
                FailureKind::Crashed,
                format!("OpenCode exited with {} and no answer: {detail}", out.code),
                out,
            ));
        }
        let (report, answer) = parse_output(request, &Value::String(stream.final_text.clone()))
            .map_err(|err| {
                AgentFailure::error(
                    FailureKind::BadReport,
                    format!("OpenCode finished without a usable report: {err:#}"),
                    out,
                )
            })?;
        Ok(AgentRun {
            report,
            answer,
            cost_usd: Some(stream.cost_usd),
            turns: Some(stream.steps),
            session_id: stream.session_id,
            denied_commands: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = r#"{"type":"step_start","sessionID":"ses_1","part":{"type":"step-start"}}
{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash","callID":"c1","state":{"status":"completed","input":{"command":"traceway endpoints list"},"output":"[]","metadata":{"exit":0}}}}
{"type":"step_finish","sessionID":"ses_1","part":{"type":"step-finish","reason":"tool-calls","tokens":{"input":5000,"output":70,"reasoning":6,"cache":{"read":1792,"write":0}},"cost":0.0008}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","messageID":"m1","text":"Looking."}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","messageID":"m2","text":"{\"status\":"}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","messageID":"m2","text":" \"done\"}"}}
{"type":"step_finish","sessionID":"ses_1","part":{"type":"step-finish","reason":"stop","tokens":{"input":233,"output":7,"reasoning":16,"cache":{"read":7296,"write":0}},"cost":0.0002}}
"#;

    #[test]
    fn reads_the_last_message_and_the_bill() {
        let stream = read_stream(STREAM);
        assert_eq!(stream.final_text, "{\"status\": \"done\"}");
        assert_eq!(stream.session_id.as_deref(), Some("ses_1"));
        assert_eq!(stream.steps, 2);
        assert!((stream.cost_usd - 0.001).abs() < 1e-9);

        let error = r#"{"type":"error","error":{"name":"APIError","data":{"message":"402 Payment Required"}}}"#;
        assert_eq!(read_stream(error).errors, vec!["402 Payment Required"]);
    }

    #[test]
    fn restricted_mode_allows_reads_and_the_job_folders_only() {
        let request = AgentRequest {
            cwd: "/w/repo".into(),
            extra_dirs: vec!["/job".into()],
            prompt: String::new(),
            path_prefix: "/job/bin".into(),
            plugin_dir: "/job/plugin".into(),
            allowed_commands: vec!["go test".into()],
            scratch_dir: "/job/scratch".into(),
            log_path: "/job/log".into(),
            sandbox_writable: vec![],
            answer_schema: None,
            observe: Default::default(),
        };
        let p = permissions(PermissionMode::Restricted, &request);
        assert_eq!(p["*"], "deny");
        assert_eq!(p["bash"]["*"], "deny");
        for allowed in ["traceway", "traceway *", "rg *", "cat *", "go test *"] {
            assert_eq!(p["bash"][allowed], "allow", "{allowed}");
        }
        assert!(p["bash"].get("traceway-write *").is_none());
        assert_eq!(p["external_directory"]["*"], "deny");
        assert_eq!(p["external_directory"]["/job/**"], "allow");
        assert!(
            p.get("webfetch").is_none(),
            "the web falls under * and is denied"
        );
        assert_eq!(
            permissions(PermissionMode::Bypass, &request),
            json!({"*": "allow"})
        );
    }
}
