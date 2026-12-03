//! Reads `codex exec --json` output line by line and records the
//! conversation.
//!
//! The stream (Codex CLI 0.16x) is coarser than Claude Code's:
//! - `thread.started`, then `turn.started` ... `turn.completed` per turn;
//! - `item.started` / `item.completed` for what the agent says
//!   (`agent_message`, `reasoning`) and does (`command_execution`,
//!   `file_change`, `mcp_tool_call`, `web_search`, `todo_list`);
//! - `turn.completed` carries the token usage of the whole turn.
//!
//! Codex does not say where one model request ends and the next begins, and
//! reports no usage per request, no model name and no cost. So:
//! - request boundaries are inferred: a new model call starts when the agent
//!   speaks or starts a tool after an earlier tool of the same call has
//!   finished. Tools one response asked for but Codex ran one after another
//!   therefore show up as separate calls.
//! - the turn's tokens are put on the last call of the turn, marked with
//!   `sre.usage.scope = "turn"`. The other calls of the turn report 0.
//! - no cost is sent.

use std::time::SystemTime;

use opentelemetry::KeyValue;
use serde_json::{Value, json};

use super::genai::{Conversation, RunFailure, Usage};
use super::recorder::StreamRecorder;

pub struct CodexRecorder {
    conversation: Conversation,
    /// A model call is open.
    open: bool,
    /// A tool of the open call has finished, so the next output is a new
    /// model request.
    tool_done: bool,
    calls_in_turn: u64,
    finished: bool,
}

/// Name and arguments of the tool an item stands for. `None` for what the
/// agent only says.
pub fn tool_of(item: &Value) -> Option<(String, Value)> {
    let kind = item.get("type").and_then(Value::as_str)?;
    let field = |name: &str| item.get(name).cloned().unwrap_or(Value::Null);
    Some(match kind {
        "agent_message" | "reasoning" | "error" => return None,
        "command_execution" => ("shell".to_string(), json!({"command": field("command")})),
        "file_change" => (
            "apply_patch".to_string(),
            json!({"changes": field("changes")}),
        ),
        "mcp_tool_call" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
            (format!("{server}.{tool}"), field("arguments"))
        }
        "web_search" => ("web_search".to_string(), json!({"query": field("query")})),
        "todo_list" => ("todo_list".to_string(), json!({"items": field("items")})),
        other => {
            let mut rest = item.clone();
            if let Some(map) = rest.as_object_mut() {
                map.remove("id");
                map.remove("type");
            }
            (other.to_string(), rest)
        }
    })
}

/// What a finished tool item reports, and whether it failed.
fn tool_outcome(item: &Value) -> (String, bool) {
    let status = item.get("status").and_then(Value::as_str).unwrap_or("");
    let failed = status == "failed" || status == "declined";
    match item.get("type").and_then(Value::as_str) {
        Some("command_execution") => {
            let output = item
                .get("aggregated_output")
                .and_then(Value::as_str)
                .unwrap_or("");
            let code = item.get("exit_code").and_then(Value::as_i64);
            let text = match code {
                Some(code) => format!("{output}\n[exit code {code}]"),
                None => output.to_string(),
            };
            (text, failed || code.is_some_and(|c| c != 0))
        }
        Some("mcp_tool_call") => {
            if let Some(error) = item.get("error").filter(|e| !e.is_null()) {
                (error.to_string(), true)
            } else {
                let result = item.get("result").cloned().unwrap_or(Value::Null);
                (result.to_string(), failed)
            }
        }
        _ => (status.to_string(), failed),
    }
}

impl CodexRecorder {
    pub fn new(conversation: Conversation) -> Self {
        CodexRecorder {
            conversation,
            open: false,
            tool_done: false,
            calls_in_turn: 0,
            finished: false,
        }
    }

    pub fn feed_at(&mut self, line: &str, now: SystemTime) {
        let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        let item = event.get("item");
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(id) = event.get("thread_id").and_then(Value::as_str) {
                    self.conversation.parent_span_attributes(vec![KeyValue::new(
                        "sre.agent.session_id",
                        id.to_string(),
                    )]);
                }
            }
            Some("turn.started") => self.calls_in_turn = 0,
            Some("item.started") => {
                if let Some(item) = item {
                    self.item_started(item, now);
                }
            }
            Some("item.completed") => {
                if let Some(item) = item {
                    self.item_completed(item, now);
                }
            }
            Some("turn.completed") => {
                let usage = event.get("usage").cloned().unwrap_or(Value::Null);
                self.end_turn(Some(&usage), None, now);
            }
            Some("turn.failed") => {
                let message = event
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the turn failed")
                    .to_string();
                self.end_turn(None, Some(message), now);
            }
            Some("error") => {
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error")
                    .to_string();
                self.end_turn(None, Some(message), now);
            }
            _ => {}
        }
    }

    /// Make sure a model call is open for output that arrives now.
    fn ensure_call(&mut self, now: SystemTime) {
        if self.open && self.tool_done {
            // Export the calls before the one that just ended. That one
            // stays held: it may still turn out to be the last of the turn.
            self.conversation.emit_held();
            self.close_call(now);
        }
        if !self.open {
            let started = self.conversation.last_input_at(&None, now);
            // Codex names neither the request nor the model that answered.
            self.conversation.begin_call(&None, "", "", started);
            self.open = true;
            self.tool_done = false;
            self.calls_in_turn += 1;
        }
    }

    /// Close the open call. Its boundaries are inferred, and it has no
    /// usage of its own unless the turn ends on it.
    fn close_call(&mut self, now: SystemTime) {
        self.conversation.finalize_call(&None, now);
        if self.open
            && let Some(last) = self.conversation.held_mut().last_mut()
        {
            last.call.usage.output_exact = true;
            last.extra
                .push(KeyValue::new("sre.genai.inferred_call", true));
        }
        self.open = false;
        self.tool_done = false;
    }

    fn start_tool(&mut self, item: &Value, now: SystemTime) -> bool {
        let Some((name, input)) = tool_of(item) else {
            return false;
        };
        let id = item.get("id").and_then(Value::as_str).unwrap_or("item");
        self.ensure_call(now);
        self.conversation.push_block(
            &None,
            json!({"type": "tool_use", "id": id, "name": name, "input": input}),
            now,
        );
        true
    }

    fn item_started(&mut self, item: &Value, now: SystemTime) {
        self.start_tool(item, now);
    }

    fn item_completed(&mut self, item: &Value, now: SystemTime) {
        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
        match item.get("type").and_then(Value::as_str) {
            Some("agent_message") => {
                self.ensure_call(now);
                self.conversation
                    .push_block(&None, json!({"type": "text", "text": text}), now);
            }
            Some("reasoning") => {
                self.ensure_call(now);
                self.conversation.push_block(
                    &None,
                    json!({"type": "thinking", "thinking": text}),
                    now,
                );
            }
            Some("error") => {
                let message = item
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error");
                self.conversation
                    .user_text(&None, &format!("[codex error] {message}"), now);
            }
            Some(_) => {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("item");
                // Some items only ever report completion. `push_block`
                // ignores a tool call it has already seen.
                if !self.conversation.has_open_tool(id) {
                    self.start_tool(item, now);
                }
                let (result, failed) = tool_outcome(item);
                self.conversation.tool_result(
                    &None,
                    id,
                    &Value::String(result),
                    failed,
                    false,
                    now,
                );
                self.tool_done = true;
            }
            None => {}
        }
    }

    /// Close the turn: its usage (or its error) goes on the last call.
    fn end_turn(&mut self, usage: Option<&Value>, error: Option<String>, now: SystemTime) {
        if !self.open && (usage.is_some() || error.is_some()) && self.calls_in_turn == 0 {
            // A turn that produced nothing still made a request.
            self.ensure_call(now);
        }
        self.close_call(now);
        let calls = self.calls_in_turn;
        if let Some(last) = self.conversation.held_mut().last_mut() {
            if let Some(usage) = usage {
                let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
                let cached = field("cached_input_tokens");
                last.call.usage = Usage {
                    // OpenAI counts cached tokens inside `input_tokens`.
                    input: field("input_tokens").saturating_sub(cached),
                    cache_read: cached,
                    cache_write_5m: field("cache_write_input_tokens"),
                    cache_write_1h: 0,
                    output: field("output_tokens"),
                    reasoning: field("reasoning_output_tokens"),
                    output_exact: true,
                };
                last.extra.push(KeyValue::new("sre.usage.scope", "turn"));
                last.extra
                    .push(KeyValue::new("sre.usage.calls_in_turn", calls as i64));
                last.call.stop_reason = Some("stop".to_string());
            }
            if let Some(message) = error {
                last.call.error = Some(("turn_failed".to_string(), message));
            }
        }
        self.conversation.emit_held();
        self.calls_in_turn = 0;
    }

    /// The output ended at `now`. With a `failure` it ended inside a turn (a
    /// timeout, a crash, a kill): the calls of that turn are still exported,
    /// without the token counts only `turn.completed` would have carried.
    pub fn finish_at(&mut self, failure: Option<&RunFailure>, now: SystemTime) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(failure) = failure {
            self.conversation.mark_interrupted(failure);
        }
        self.close_call(now);
        if failure.is_some() {
            // No `turn.completed`, so nobody said what the turn used.
            for held in self.conversation.held_mut().iter_mut() {
                held.extra.push(KeyValue::new("sre.usage.missing", true));
            }
        }
        self.conversation.finish(now, failure);
    }
}

impl StreamRecorder for CodexRecorder {
    /// Every line is kept in the saved log.
    fn feed(&mut self, line: &str) -> bool {
        if !self.finished {
            self.feed_at(line, SystemTime::now());
        }
        true
    }

    fn finish(&mut self, failure: Option<&RunFailure>) {
        self.finish_at(failure, SystemTime::now());
    }
}

impl Drop for CodexRecorder {
    /// Dropped without `finish`: the job was aborted while the tool ran.
    fn drop(&mut self) {
        self.finish_at(Some(&RunFailure::aborted()), SystemTime::now());
    }
}
