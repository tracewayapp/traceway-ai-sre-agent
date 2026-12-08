//! What the coding tool did during one run, as JSON lines in one format for
//! every tool. Telemetry turns the same stream into spans for Traceway; this
//! is the copy on disk, for whoever has to check a run step by step: which
//! commands the model ran, what they printed, what it said, what it used.
//!
//! One JSON object per line:
//!
//! - `start`: `tool`, `model`, `effort`, `prompt`.
//! - `session`: the tool's own id for the conversation.
//! - `message`: `text` the model wrote.
//! - `reasoning`: `text` the model thought, when the tool shows it.
//! - `tool_call`: `id`, `name`, `tool_name`, `input`, `output`, `failed`,
//!   `started_at`, `ended_at`, and when they apply `exit_code`, `files`,
//!   `parent` and `truncated`. Written when the call finishes.
//! - `traceway_call`: one run of the `traceway` (or `traceway-write`) command
//!   by the tool: `binary`, `argv` as the tool typed it, `project`,
//!   `exit_code`, `output` (what the CLI printed, before any pipe), `stderr`,
//!   `started_at`, `ended_at`. A shell `tool_call` only has the output of
//!   its whole command line.
//! - `question`: `text` the tool asked through `ask-operator`, and the
//!   `answer` a hook gave.
//! - `error`: `message` the tool reported about itself.
//! - `end`: `failure` (`kind` and `message`, or null) and `usage`, the token
//!   totals of the run.
//!
//! `name` is `shell` for a shell command whichever tool ran it, with the
//! command line under `input.command`. Every other tool keeps its own name,
//! which `tool_name` always holds. `files` lists what a file tool touched.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::config::{AgentConfig, ToolKind};
use crate::telemetry::genai::result_text;

pub const VERSION: u32 = 1;

/// One tool output larger than this is cut, and the call says so.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn u(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Token totals of a run. `input_tokens` counts everything sent, cached or
/// not, for both tools.
#[derive(Debug, Default, Clone, PartialEq)]
struct Usage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    cost_usd: Option<f64>,
    /// Model requests, when the tool says where one ends.
    model_calls: Option<u64>,
}

impl Usage {
    fn json(&self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "cached_input_tokens": self.cached_input_tokens,
            "cache_write_tokens": self.cache_write_tokens,
            "output_tokens": self.output_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "cost_usd": self.cost_usd,
            "model_calls": self.model_calls,
        })
    }
}

struct OpenTool {
    name: String,
    tool_name: String,
    input: Value,
    files: Vec<Value>,
    parent: Option<String>,
    started_at: String,
}

struct Inner {
    /// `None` when nobody asked for the file and only hooks listen.
    out: Option<BufWriter<File>>,
    /// Gets a copy of every event read from the tool's stream.
    listener: Option<std::sync::mpsc::Sender<Value>>,
    tool: ToolKind,
    open: HashMap<String, OpenTool>,
    usage: Usage,
    /// Claude Code: ids of the model responses seen so far.
    responses: Vec<String>,
    /// OpenCode: the session event is written once.
    session_seen: bool,
    ended: bool,
}

/// The transcript of one run. Cheap to clone: the task that reads the tool's
/// output feeds it, and the code that started the tool ends it.
#[derive(Clone)]
pub struct Transcript {
    inner: Arc<Mutex<Inner>>,
}

/// The neutral name, input and touched files of a tool call.
fn normalize(tool: ToolKind, tool_name: &str, input: &Value) -> (String, Value, Vec<Value>) {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    match (tool, tool_name) {
        (ToolKind::Codex, "shell") => ("shell".into(), input.clone(), Vec::new()),
        (ToolKind::ClaudeCode, "Bash") => (
            "shell".into(),
            json!({"command": input.get("command").cloned().unwrap_or(Value::Null)}),
            Vec::new(),
        ),
        (ToolKind::Codex, "apply_patch") => {
            let files = input
                .get("changes")
                .and_then(Value::as_array)
                .map(|changes| {
                    changes
                        .iter()
                        .filter_map(|change| {
                            let path = change.get("path").and_then(Value::as_str)?;
                            let kind = change
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("update");
                            Some(json!({"path": path, "kind": kind}))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (tool_name.to_string(), input.clone(), files)
        }
        (ToolKind::ClaudeCode, "Edit" | "MultiEdit" | "NotebookEdit") => {
            let path = text("file_path").or_else(|| text("notebook_path"));
            let files = path
                .map(|path| vec![json!({"path": path, "kind": "update"})])
                .unwrap_or_default();
            (tool_name.to_string(), input.clone(), files)
        }
        (ToolKind::ClaudeCode, "Write") => {
            let files = text("file_path")
                .map(|path| vec![json!({"path": path, "kind": "write"})])
                .unwrap_or_default();
            (tool_name.to_string(), input.clone(), files)
        }
        (ToolKind::OpenCode, "bash") => (
            "shell".into(),
            json!({"command": input.get("command").cloned().unwrap_or(Value::Null)}),
            Vec::new(),
        ),
        (ToolKind::OpenCode, "edit" | "write" | "patch" | "multiedit") => {
            let kind = if tool_name == "write" {
                "write"
            } else {
                "update"
            };
            let files = text("filePath")
                .map(|path| vec![json!({"path": path, "kind": kind})])
                .unwrap_or_default();
            (tool_name.to_string(), input.clone(), files)
        }
        _ => (tool_name.to_string(), input.clone(), Vec::new()),
    }
}

impl Transcript {
    /// Start a transcript at `path`, replacing the file. Without a path the
    /// events only go to `listener`.
    pub fn create(
        path: Option<&Path>,
        cfg: &AgentConfig,
        prompt: &str,
        listener: Option<std::sync::mpsc::Sender<Value>>,
    ) -> Result<Transcript> {
        let out = match path {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("cannot create {}", parent.display()))?;
                }
                let file = File::create(path)
                    .with_context(|| format!("cannot create {}", path.display()))?;
                Some(BufWriter::new(file))
            }
            None => None,
        };
        let transcript = Transcript {
            inner: Arc::new(Mutex::new(Inner {
                out,
                listener,
                tool: cfg.tool,
                open: HashMap::new(),
                usage: Usage::default(),
                responses: Vec::new(),
                session_seen: false,
                ended: false,
            })),
        };
        transcript.with(|inner| {
            inner.write(json!({
                "type": "start",
                "version": VERSION,
                "at": now(),
                "tool": cfg.tool.id(),
                "model": cfg.model,
                "effort": cfg.effort,
                "prompt": prompt,
            }));
        });
        Ok(transcript)
    }

    fn with(&self, f: impl FnOnce(&mut Inner)) {
        // A poisoned lock means an earlier line panicked. The transcript is
        // best effort and must never take the run down with it.
        if let Ok(mut inner) = self.inner.lock() {
            f(&mut inner);
        }
    }

    /// Add an event that did not come from the tool's stream: a recorded
    /// `traceway` call, a question. It is written, and not sent to the
    /// listener, which is where it came from.
    pub fn record(&self, event: Value) {
        self.with(|inner| {
            if !inner.ended {
                inner.write_file(&event);
            }
        });
    }

    /// Take one line of the tool's event stream.
    pub fn feed(&self, line: &str) {
        self.with(|inner| {
            if inner.ended {
                return;
            }
            let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
                return;
            };
            match inner.tool {
                ToolKind::Codex => inner.codex(&event),
                ToolKind::ClaudeCode => inner.claude(&event),
                ToolKind::OpenCode => inner.opencode(&event),
            }
        });
    }

    /// The run is over. `failure` is `(kind, message)` when it ended without
    /// an answer. Returns the `end` event it wrote. Calling it again does
    /// nothing.
    pub fn finish(&self, failure: Option<(&str, &str)>) -> Option<Value> {
        let mut end = None;
        self.with(|inner| {
            if inner.ended {
                return;
            }
            inner.ended = true;
            // A call that never reported back was cut off with the run.
            let mut open: Vec<(String, OpenTool)> = inner.open.drain().collect();
            open.sort_by(|a, b| a.1.started_at.cmp(&b.1.started_at));
            for (id, tool) in open {
                inner.tool_call(&id, tool, "", true, None, Some("interrupted"));
            }
            let usage = inner.usage.json();
            let event = json!({
                "type": "end",
                "at": now(),
                "failure": failure.map(|(kind, message)| json!({"kind": kind, "message": message})),
                "usage": usage,
            });
            inner.write_file(&event);
            end = Some(event);
        });
        end
    }
}

impl Inner {
    fn write(&mut self, event: Value) {
        self.write_file(&event);
        if let Some(listener) = &self.listener {
            let _ = listener.send(event);
        }
    }

    fn write_file(&mut self, event: &Value) {
        let Some(out) = &mut self.out else {
            return;
        };
        let line = event.to_string();
        // The tool can read files, the config with the telemetry token included.
        let line = crate::telemetry::redact(&line);
        let _ = writeln!(out, "{line}");
        // Flushed per event: a run that is killed leaves what it did so far.
        let _ = out.flush();
    }

    fn start_tool(&mut self, id: &str, tool_name: &str, input: &Value, parent: Option<String>) {
        if self.open.contains_key(id) {
            return;
        }
        let (name, input, files) = normalize(self.tool, tool_name, input);
        self.open.insert(
            id.to_string(),
            OpenTool {
                name,
                tool_name: tool_name.to_string(),
                input,
                files,
                parent,
                started_at: now(),
            },
        );
    }

    fn tool_call(
        &mut self,
        id: &str,
        tool: OpenTool,
        output: &str,
        failed: bool,
        exit_code: Option<i64>,
        status: Option<&str>,
    ) {
        let mut event = Map::new();
        event.insert("type".into(), json!("tool_call"));
        event.insert("id".into(), json!(id));
        event.insert("name".into(), json!(tool.name));
        event.insert("tool_name".into(), json!(tool.tool_name));
        event.insert("input".into(), tool.input);
        if !tool.files.is_empty() {
            event.insert("files".into(), Value::Array(tool.files));
        }
        if let Some(parent) = tool.parent {
            event.insert("parent".into(), json!(parent));
        }
        event.insert("started_at".into(), json!(tool.started_at));
        event.insert("ended_at".into(), json!(now()));
        if output.len() > MAX_OUTPUT_BYTES {
            event.insert(
                "output".into(),
                json!(crate::exec::head(output, MAX_OUTPUT_BYTES)),
            );
            event.insert("truncated".into(), json!(true));
        } else {
            event.insert("output".into(), json!(output));
        }
        if let Some(code) = exit_code {
            event.insert("exit_code".into(), json!(code));
        }
        if let Some(status) = status {
            event.insert("status".into(), json!(status));
        }
        event.insert("failed".into(), json!(failed));
        self.write(Value::Object(event));
    }

    fn text(&mut self, kind: &str, text: &str, parent: Option<&str>) {
        if text.trim().is_empty() {
            return;
        }
        let mut event = json!({"type": kind, "at": now(), "text": text});
        if let Some(parent) = parent {
            event["parent"] = json!(parent);
        }
        self.write(event);
    }

    fn codex(&mut self, event: &Value) {
        let item = event.get("item");
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(id) = event.get("thread_id").and_then(Value::as_str) {
                    self.write(json!({"type": "session", "at": now(), "id": id}));
                }
            }
            Some("item.started") => {
                if let Some(item) = item
                    && let Some((name, input)) = crate::telemetry::codex_tool(item)
                {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("item");
                    self.start_tool(id, &name, &input, None);
                }
            }
            Some("item.completed") => {
                if let Some(item) = item {
                    self.codex_item(item);
                }
            }
            Some("turn.completed") => {
                let usage = event.get("usage").cloned().unwrap_or(Value::Null);
                // OpenAI counts cached tokens inside `input_tokens`.
                self.usage.input_tokens += u(&usage, "input_tokens");
                self.usage.cached_input_tokens += u(&usage, "cached_input_tokens");
                self.usage.cache_write_tokens += u(&usage, "cache_write_input_tokens");
                self.usage.output_tokens += u(&usage, "output_tokens");
                self.usage.reasoning_tokens += u(&usage, "reasoning_output_tokens");
            }
            Some("turn.failed") => {
                let message = event
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the turn failed");
                self.write(json!({"type": "error", "at": now(), "message": message}));
            }
            Some("error") => {
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error");
                self.write(json!({"type": "error", "at": now(), "message": message}));
            }
            _ => {}
        }
    }

    fn codex_item(&mut self, item: &Value) {
        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
        match item.get("type").and_then(Value::as_str) {
            Some("agent_message") => self.text("message", text, None),
            Some("reasoning") => self.text("reasoning", text, None),
            Some("error") => {
                let message = item
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error");
                self.write(json!({"type": "error", "at": now(), "message": message}));
            }
            Some(_) => {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("item");
                // Some items only ever report completion.
                if !self.open.contains_key(id)
                    && let Some((name, input)) = crate::telemetry::codex_tool(item)
                {
                    self.start_tool(id, &name, &input, None);
                }
                let Some(tool) = self.open.remove(id) else {
                    return;
                };
                let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                let exit_code = item.get("exit_code").and_then(Value::as_i64);
                let mut failed =
                    status == "failed" || status == "declined" || exit_code.is_some_and(|c| c != 0);
                let output = match item.get("type").and_then(Value::as_str) {
                    Some("command_execution") => item
                        .get("aggregated_output")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    Some("mcp_tool_call") => match item.get("error").filter(|e| !e.is_null()) {
                        Some(error) => {
                            failed = true;
                            error.to_string()
                        }
                        None => item
                            .get("result")
                            .cloned()
                            .unwrap_or(Value::Null)
                            .to_string(),
                    },
                    _ => String::new(),
                };
                let status = (!status.is_empty()).then_some(status);
                self.tool_call(id, tool, &output, failed, exit_code, status);
            }
            None => {}
        }
    }

    /// OpenCode reports a tool call once, when it is done, and the tokens and
    /// cost of each model request in `step_finish`.
    fn opencode(&mut self, event: &Value) {
        if !self.session_seen
            && let Some(id) = event.get("sessionID").and_then(Value::as_str)
        {
            self.session_seen = true;
            self.write(json!({"type": "session", "at": now(), "id": id}));
        }
        let part = event.get("part").cloned().unwrap_or(Value::Null);
        match event.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                self.text("message", text, None);
            }
            Some("reasoning") => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                self.text("reasoning", text, None);
            }
            Some("tool_use") => {
                let id = part.get("callID").and_then(Value::as_str).unwrap_or("tool");
                let name = part.get("tool").and_then(Value::as_str).unwrap_or("tool");
                let state = part.get("state").cloned().unwrap_or(Value::Null);
                let input = state.get("input").cloned().unwrap_or(Value::Null);
                self.start_tool(id, name, &input, None);
                let Some(tool) = self.open.remove(id) else {
                    return;
                };
                let status = state.get("status").and_then(Value::as_str).unwrap_or("");
                let exit_code = state.pointer("/metadata/exit").and_then(Value::as_i64);
                let failed = status == "error" || exit_code.is_some_and(|c| c != 0);
                let output = match state.get("output").and_then(Value::as_str) {
                    Some(output) => output.to_string(),
                    None => state
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                };
                let status = (!status.is_empty()).then_some(status);
                self.tool_call(id, tool, &output, failed, exit_code, status);
            }
            Some("step_finish") => {
                let tokens = part.get("tokens").cloned().unwrap_or(Value::Null);
                let cached = tokens
                    .pointer("/cache/read")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let written = tokens
                    .pointer("/cache/write")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let reasoning = u(&tokens, "reasoning");
                // `input` leaves the cache out and `output` leaves the
                // reasoning out; the totals here count both, as for Codex.
                self.usage.input_tokens += u(&tokens, "input") + cached + written;
                self.usage.cached_input_tokens += cached;
                self.usage.cache_write_tokens += written;
                self.usage.output_tokens += u(&tokens, "output") + reasoning;
                self.usage.reasoning_tokens += reasoning;
                if let Some(cost) = part.get("cost").and_then(Value::as_f64) {
                    self.usage.cost_usd = Some(self.usage.cost_usd.unwrap_or(0.0) + cost);
                }
                self.usage.model_calls = Some(self.usage.model_calls.unwrap_or(0) + 1);
            }
            Some("error") => {
                let message = crate::agent::opencode::error_message(event);
                self.write(json!({"type": "error", "at": now(), "message": message}));
            }
            _ => {}
        }
    }

    fn claude(&mut self, event: &Value) {
        let parent = event
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        match event.get("type").and_then(Value::as_str) {
            Some("system") => {
                if event.get("subtype").and_then(Value::as_str) == Some("init")
                    && let Some(id) = event.get("session_id").and_then(Value::as_str)
                {
                    let model = event.get("model").cloned().unwrap_or(Value::Null);
                    self.write(json!({"type": "session", "at": now(), "id": id, "model": model}));
                }
            }
            Some("assistant") => {
                let Some(message) = event.get("message") else {
                    return;
                };
                if let Some(id) = message.get("id").and_then(Value::as_str)
                    && !self.responses.iter().any(|seen| seen == id)
                {
                    self.responses.push(id.to_string());
                }
                let Some(blocks) = message.get("content").and_then(Value::as_array) else {
                    return;
                };
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            self.text("message", text, parent.as_deref());
                        }
                        Some("thinking") => {
                            let text = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                            self.text("reasoning", text, parent.as_deref());
                        }
                        Some("tool_use") => {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("tool");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let input = block.get("input").cloned().unwrap_or(Value::Null);
                            self.start_tool(id, name, &input, parent.clone());
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let Some(blocks) = event.pointer("/message/content").and_then(Value::as_array)
                else {
                    return;
                };
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let Some(tool) = self.open.remove(id) else {
                        continue;
                    };
                    let failed = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let output = result_text(block.get("content").unwrap_or(&Value::Null));
                    self.tool_call(id, tool, &output, failed, None, None);
                }
            }
            Some("result") => {
                // The bill of the whole run so far: the last one counts.
                let usage = event.get("usage").cloned().unwrap_or(Value::Null);
                let cached = u(&usage, "cache_read_input_tokens");
                let written = u(&usage, "cache_creation_input_tokens");
                self.usage = Usage {
                    input_tokens: u(&usage, "input_tokens") + cached + written,
                    cached_input_tokens: cached,
                    cache_write_tokens: written,
                    output_tokens: u(&usage, "output_tokens"),
                    reasoning_tokens: 0,
                    cost_usd: event.get("total_cost_usd").and_then(Value::as_f64),
                    model_calls: Some(self.responses.len() as u64),
                };
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(tool: &str) -> AgentConfig {
        serde_yaml_ng::from_str(&format!("tool: {tool}\nmodel: m-1\neffort: medium\n")).unwrap()
    }

    fn record(tool: &str, fixture: &str, failure: Option<(&str, &str)>) -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/transcript.jsonl");
        let transcript = Transcript::create(Some(&path), &cfg(tool), "do the thing", None).unwrap();
        for line in fixture.lines() {
            transcript.feed(line);
        }
        transcript.finish(failure);
        transcript.finish(Some(("Ignored", "a second end is not written")));
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
        events.iter().filter(|e| e["type"] == kind).collect()
    }

    #[test]
    fn codex_stream_becomes_neutral_events() {
        let events = record(
            "codex",
            include_str!("../tests/fixtures/codex-stream.jsonl"),
            None,
        );
        assert_eq!(events[0]["type"], "start");
        assert_eq!(events[0]["version"], VERSION);
        assert_eq!(events[0]["tool"], "codex");
        assert_eq!(events[0]["model"], "m-1");
        assert_eq!(events[0]["prompt"], "do the thing");
        assert_eq!(of_type(&events, "session").len(), 1);

        let calls = of_type(&events, "tool_call");
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0]["id"], "item_1");
        assert_eq!(calls[0]["name"], "shell");
        assert_eq!(calls[0]["tool_name"], "shell");
        assert_eq!(calls[0]["input"]["command"], "/bin/bash -lc 'cat app.txt'");
        assert_eq!(calls[0]["output"], "broken\n");
        assert_eq!(calls[0]["exit_code"], 0);
        assert_eq!(calls[0]["failed"], false);
        assert!(calls[0]["started_at"].as_str().unwrap() <= calls[0]["ended_at"].as_str().unwrap());

        let messages = of_type(&events, "message");
        assert_eq!(messages.len(), 2);
        assert!(
            messages[1]["text"]
                .as_str()
                .unwrap()
                .contains("\"status\":\"fixed\"")
        );

        let end = events.last().unwrap();
        assert_eq!(end["type"], "end");
        assert!(end["failure"].is_null());
        assert_eq!(end["usage"]["input_tokens"], 68738);
        assert_eq!(end["usage"]["cached_input_tokens"], 51072);
        assert_eq!(end["usage"]["output_tokens"], 149);
        assert!(end["usage"]["model_calls"].is_null());
        assert_eq!(of_type(&events, "end").len(), 1);
    }

    #[test]
    fn codex_failures_and_file_changes_are_kept() {
        let stream = concat!(
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"false","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"false","aggregated_output":"nope\n","exit_code":1,"status":"failed"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"file_change","changes":[{"path":"/w/app.txt","kind":"update"},{"path":"/w/new.txt","kind":"add"}],"status":"completed"}}"#,
            "\n",
            r#"{"type":"item.started","item":{"id":"item_3","type":"command_execution","command":"sleep 99","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            "\n",
            "not json at all\n",
        );
        let events = record("codex", stream, Some(("CodingToolTimeout", "too slow")));
        let calls = of_type(&events, "tool_call");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["failed"], true);
        assert_eq!(calls[0]["exit_code"], 1);
        assert_eq!(calls[1]["name"], "apply_patch");
        assert_eq!(calls[1]["files"][0]["path"], "/w/app.txt");
        assert_eq!(calls[1]["files"][1]["kind"], "add");
        // The command that was still running when the run ended.
        assert_eq!(calls[2]["status"], "interrupted");
        assert_eq!(calls[2]["failed"], true);
        let end = events.last().unwrap();
        assert_eq!(end["failure"]["kind"], "CodingToolTimeout");
        assert_eq!(end["failure"]["message"], "too slow");
    }

    #[test]
    fn opencode_stream_becomes_the_same_events() {
        let events = record(
            "opencode",
            include_str!("../tests/fixtures/opencode-stream.jsonl"),
            None,
        );
        assert_eq!(events[0]["tool"], "opencode");
        assert_eq!(of_type(&events, "session").len(), 1);

        let calls = of_type(&events, "tool_call");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["name"], "shell");
        assert_eq!(calls[0]["tool_name"], "bash");
        assert_eq!(calls[0]["input"]["command"], "echo hi-from-shell");
        assert_eq!(calls[0]["output"], "hi-from-shell\n");
        assert_eq!(calls[0]["exit_code"], 0);
        assert_eq!(calls[0]["failed"], false);
        // A command the permissions refused fails, with OpenCode's reason.
        assert_eq!(calls[1]["input"]["command"], "rm a.txt");
        assert_eq!(calls[1]["failed"], true);
        assert!(
            calls[1]["output"]
                .as_str()
                .unwrap()
                .contains("prevents you from using")
        );
        assert_eq!(calls[2]["tool_name"], "read");

        let messages = of_type(&events, "message");
        assert_eq!(messages.last().unwrap()["text"], "{\"done\": true}");

        let usage = &events.last().unwrap()["usage"];
        // input + cache read + cache write over the three requests.
        assert_eq!(usage["input_tokens"], 5358 + 1792 + 300 + 7040 + 233 + 7296);
        assert_eq!(usage["cached_input_tokens"], 1792 + 7040 + 7296);
        assert_eq!(usage["output_tokens"], 70 + 6 + 93 + 11 + 7 + 16);
        assert_eq!(usage["reasoning_tokens"], 6 + 11 + 16);
        assert_eq!(usage["model_calls"], 3);
        assert!(usage["cost_usd"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn claude_stream_becomes_the_same_events() {
        let events = record(
            "claude-code",
            include_str!("../tests/fixtures/claude-stream-no-partials.jsonl"),
            None,
        );
        assert_eq!(events[0]["tool"], "claude-code");
        let session = of_type(&events, "session");
        assert_eq!(session[0]["model"], "claude-haiku-5-5");

        let calls = of_type(&events, "tool_call");
        let shell: Vec<&&Value> = calls.iter().filter(|c| c["name"] == "shell").collect();
        assert!(!shell.is_empty());
        assert_eq!(shell[0]["tool_name"], "Bash");
        assert_eq!(shell[0]["input"]["command"], "cat app.txt");
        assert_eq!(shell[0]["output"], "broken");
        assert_eq!(shell[0]["failed"], false);
        // A sub-agent's calls name the call that started it.
        assert!(calls.iter().any(|c| c["parent"].is_string()));
        assert!(calls.iter().any(|c| c["tool_name"] == "Read"));

        let end = events.last().unwrap();
        assert_eq!(end["type"], "end");
        assert!(end["usage"]["input_tokens"].as_u64().unwrap() > 0);
        assert!(end["usage"]["model_calls"].as_u64().unwrap() > 0);
        assert!(end["usage"]["cost_usd"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn claude_file_tools_list_the_files_they_touch() {
        let (name, _, files) = normalize(
            ToolKind::ClaudeCode,
            "Edit",
            &json!({"file_path": "/w/a.go", "old_string": "x", "new_string": "y"}),
        );
        assert_eq!(name, "Edit");
        assert_eq!(files, vec![json!({"path": "/w/a.go", "kind": "update"})]);
        let (_, _, files) = normalize(
            ToolKind::ClaudeCode,
            "Write",
            &json!({"file_path": "/w/b.go", "content": ""}),
        );
        assert_eq!(files, vec![json!({"path": "/w/b.go", "kind": "write"})]);
        let (name, input, files) =
            normalize(ToolKind::ClaudeCode, "Grep", &json!({"pattern": "x"}));
        assert_eq!((name.as_str(), files.len()), ("Grep", 0));
        assert_eq!(input["pattern"], "x");
    }
}
