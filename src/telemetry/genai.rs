//! Turns a coding tool's conversation into the spans Traceway reads as AI
//! Traces: one CLIENT span per model call, and one plain `execute_tool`
//! span per tool run. The stream parsers (`claude_stream`, `codex_stream`)
//! drive a `Conversation`; nothing in here knows a wire format.
//!
//! What Traceway needs, and where it differs from the GenAI conventions:
//! - `gen_ai.*` only on the model-call span, kind CLIENT.
//! - content on `gen_ai.prompt` (`{"messages":[...]}`) and
//!   `gen_ai.completion` (Anthropic message shape), never on
//!   `gen_ai.input.messages` / `gen_ai.output.messages`.
//! - every prompt resends the whole history, so the chat timeline merges.
//! - tokens as integers, costs as doubles.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Array, Context, KeyValue, StringValue, Value as OtelValue};
use serde_json::{Value, json};

use super::{Pipeline, exception_attributes, one_line, redact};
use crate::exec::head;

/// Limits on what one message contributes to the resent history. The full
/// tool input and result live on the `execute_tool` span.
const MAX_HISTORY_TEXT: usize = 8 * 1024;
const MAX_HISTORY_TOOL_INPUT: usize = 2 * 1024;
const MAX_HISTORY_TOOL_RESULT: usize = 2 * 1024;
/// A prompt (the whole history) larger than this is compacted.
const MAX_PROMPT_BYTES: usize = 256 * 1024;
const MAX_COMPLETION_BYTES: usize = 64 * 1024;
/// Limits on the tool span attributes.
const MAX_TOOL_ARGS: usize = 16 * 1024;
const MAX_TOOL_RESULT: usize = 32 * 1024;

/// `None` is the main agent. `Some(id)` is the sub-agent started by the tool
/// call with that id.
pub type ThreadKey = Option<String>;

/// Cut `text` to `max` bytes and say so.
pub fn clip(text: &str, max: usize) -> Cow<'_, str> {
    if text.len() <= max {
        return Cow::Borrowed(text);
    }
    Cow::Owned(format!(
        "{}... [truncated by traceway-sre-agent, {} bytes in total]",
        head(text, max),
        text.len()
    ))
}

/// Why a coding tool's run ended without the bill that prices its model
/// calls: a timeout, a crash, a kill, or a daemon that is shutting down.
#[derive(Debug, Clone, PartialEq)]
pub struct RunFailure {
    /// The name the failure is filed under, `CodingToolTimeout` for one.
    pub kind: String,
    pub message: String,
}

impl RunFailure {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        RunFailure {
            kind: kind.into(),
            message: message.into(),
        }
    }

    /// The recorder was dropped while the tool was still running: the job
    /// was aborted, usually because the daemon is shutting down.
    pub fn aborted() -> Self {
        RunFailure::new(
            "CodingToolAborted",
            "the job was aborted while the coding tool was running",
        )
    }
}

/// Token counts of one model call, in the provider's own split.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    /// Input tokens that were neither read from nor written to the cache.
    pub input: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub reasoning: u64,
    /// False while `output` is only what the stream said when the response
    /// began.
    pub output_exact: bool,
}

impl Usage {
    /// What Traceway calls input tokens: everything sent, cached or not.
    pub fn input_total(&self) -> u64 {
        self.input + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }
}

/// Who a conversation belongs to. The same values go on every model call of
/// a job, sub-agents included.
#[derive(Debug, Clone)]
pub struct ConversationMeta {
    /// `gen_ai.conversation.id`: the job id.
    pub conversation_id: String,
    /// `user.id`: the Traceway project the job works for.
    pub user_id: String,
    /// `trace.name` of the main agent.
    pub agent_name: String,
    /// `gen_ai.provider.name`.
    pub provider: &'static str,
    /// The model the config asked for, when it names one.
    pub request_model: Option<String>,
    /// Searchable job attributes copied onto every model-call span.
    pub attributes: Vec<KeyValue>,
}

type History = Arc<Mutex<Vec<Arc<str>>>>;

/// A model call that is still receiving output.
#[derive(Debug)]
pub struct OpenCall {
    pub id: String,
    pub model: String,
    pub started: SystemTime,
    pub ended: SystemTime,
    pub blocks: Vec<Value>,
    pub usage: Usage,
    pub stop_reason: Option<String>,
    /// `(error.type, message)` for a call the provider failed.
    pub error: Option<(String, String)>,
    /// `(error.type, message)` for a call that was still receiving output
    /// when the coding tool's run ended. Not the provider's failure, so it
    /// sets the status without filing an Issue of its own.
    pub interrupted: Option<(String, String)>,
    pub request_id: Option<String>,
    history: History,
    prompt_len: usize,
}

/// A finished model call waiting for its cost before it becomes a span.
#[derive(Debug)]
pub struct HeldCall {
    pub call: OpenCall,
    pub thread: ThreadKey,
    pub agent_name: String,
    /// Bytes of visible output, used to share out tokens the stream did not
    /// report per call.
    pub output_bytes: usize,
    /// `(input cost, output cost, where the price came from)`.
    pub cost: Option<(f64, f64, &'static str)>,
    pub extra: Vec<KeyValue>,
    parent: Context,
    completion: Option<String>,
}

struct Thread {
    agent_name: String,
    parent: Context,
    history: History,
    history_bytes: usize,
    open: Option<OpenCall>,
    /// Blocks of the user message that follows the open call.
    pending: Vec<Value>,
    last_input_at: SystemTime,
}

struct OpenTool {
    cx: Context,
    /// The sub-agent keeps running after the tool call returned.
    background: bool,
}

/// Totals for the phase span, so a job is searchable without opening every
/// model call.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Totals {
    pub model_calls: u64,
    pub tool_calls: u64,
    pub subagents: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

pub struct Conversation {
    pipeline: Arc<Pipeline>,
    meta: ConversationMeta,
    /// The span everything hangs under (the job's agent run phase).
    parent: Context,
    threads: HashMap<ThreadKey, Thread>,
    tools: HashMap<String, OpenTool>,
    held: Vec<HeldCall>,
    /// Attributes for the span the conversation hangs under. Kept here and
    /// set once at the end: a run reports some of them more than once, and
    /// a span must not carry a key twice.
    parent_attributes: Vec<KeyValue>,
    pub totals: Totals,
}

fn text_message(role: &str, text: &str) -> Arc<str> {
    let text = redact(text);
    Arc::from(json!({"role": role, "content": clip(&text, MAX_HISTORY_TEXT)}).to_string())
}

/// Flatten a tool result (a string, or Anthropic content blocks) to text.
pub fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item.get("type").and_then(Value::as_str) {
                Some("text") => item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                Some(other) => format!("[{other}]"),
                None => item.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The blocks of an assistant message as they are kept in the history and
/// sent as the completion: text and tool calls, cut to size. Thinking that
/// came with text is kept as text, because the chat view only draws text
/// and tool calls. Empty (redacted) thinking is dropped.
fn history_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    out.push(
                        json!({"type": "text", "text": clip(&redact(text), MAX_HISTORY_TEXT)}),
                    );
                }
            }
            Some("thinking") => {
                let text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    let text = format!("[thinking]\n{}", redact(text));
                    out.push(json!({"type": "text", "text": clip(&text, MAX_HISTORY_TEXT)}));
                }
            }
            Some("tool_use") => {
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let encoded = redact(&input.to_string()).into_owned();
                let input = if encoded.len() > MAX_HISTORY_TOOL_INPUT {
                    json!({"_truncated": clip(&encoded, MAX_HISTORY_TOOL_INPUT)})
                } else {
                    serde_json::from_str(&encoded).unwrap_or(input)
                };
                out.push(json!({
                    "type": "tool_use",
                    "id": block.get("id").cloned().unwrap_or(Value::Null),
                    "name": block.get("name").cloned().unwrap_or(Value::Null),
                    "input": input,
                }));
            }
            _ => {}
        }
    }
    out
}

fn output_bytes(blocks: &[Value]) -> usize {
    blocks
        .iter()
        .map(|b| match b.get("type").and_then(Value::as_str) {
            Some("text") => b.get("text").and_then(Value::as_str).map_or(0, str::len),
            Some("tool_use") => b.get("input").map_or(0, |i| i.to_string().len()) + 32,
            _ => 0,
        })
        .sum()
}

impl Conversation {
    /// `first_prompt` is what the daemon gave the tool on stdin. `parent`
    /// carries the span the conversation hangs under.
    pub fn new(
        pipeline: Arc<Pipeline>,
        parent: Context,
        meta: ConversationMeta,
        first_prompt: &str,
        now: SystemTime,
    ) -> Self {
        let mut conversation = Conversation {
            pipeline,
            parent: parent.clone(),
            threads: HashMap::new(),
            tools: HashMap::new(),
            held: Vec::new(),
            parent_attributes: Vec::new(),
            totals: Totals::default(),
            meta,
        };
        let name = conversation.meta.agent_name.clone();
        conversation.add_thread(None, name, parent, first_prompt, now);
        conversation
    }

    fn capture(&self) -> bool {
        self.pipeline.capture_content
    }

    fn add_thread(
        &mut self,
        key: ThreadKey,
        agent_name: String,
        parent: Context,
        first_prompt: &str,
        now: SystemTime,
    ) {
        let first = text_message("user", first_prompt);
        let bytes = first.len();
        self.threads.insert(
            key,
            Thread {
                agent_name,
                parent,
                history: Arc::new(Mutex::new(vec![first])),
                history_bytes: bytes,
                open: None,
                pending: Vec::new(),
                last_input_at: now,
            },
        );
    }

    /// The thread for `key`, created when a sub-agent shows up that no tool
    /// call announced.
    fn thread(&mut self, key: &ThreadKey, now: SystemTime) -> &mut Thread {
        if !self.threads.contains_key(key) {
            let name = format!("{} / sub-agent", self.meta.agent_name);
            let parent = self.parent.clone();
            self.totals.subagents += 1;
            self.add_thread(key.clone(), name, parent, "(prompt not in the stream)", now);
        }
        self.threads.get_mut(key).expect("thread was just inserted")
    }

    /// When the thread last received input: the start of its next call.
    pub fn last_input_at(&mut self, key: &ThreadKey, now: SystemTime) -> SystemTime {
        self.thread(key, now).last_input_at
    }

    pub fn open_call_id(&self, key: &ThreadKey) -> Option<&str> {
        self.threads
            .get(key)
            .and_then(|t| t.open.as_ref())
            .map(|c| c.id.as_str())
    }

    pub fn open_call(&mut self, key: &ThreadKey) -> Option<&mut OpenCall> {
        self.threads.get_mut(key).and_then(|t| t.open.as_mut())
    }

    /// Start a model call on a thread. The previous call of that thread is
    /// complete by now, so it moves to the history first.
    pub fn begin_call(&mut self, key: &ThreadKey, id: &str, model: &str, started: SystemTime) {
        self.finalize_call(key, started);
        let thread = self.thread(key, started);
        let (history, prompt_len) = {
            let len = thread.history.lock().map(|h| h.len()).unwrap_or_default();
            (thread.history.clone(), len)
        };
        thread.open = Some(OpenCall {
            id: id.to_string(),
            model: model.to_string(),
            started,
            ended: started,
            blocks: Vec::new(),
            usage: Usage::default(),
            stop_reason: None,
            error: None,
            interrupted: None,
            request_id: None,
            history,
            prompt_len,
        });
    }

    /// Close the open call of a thread: its message joins the history, the
    /// tool results that followed it become the next user message, and the
    /// call waits in `held` for its cost.
    pub fn finalize_call(&mut self, key: &ThreadKey, now: SystemTime) {
        let capture = self.capture();
        let thread = self.thread(key, now);
        if let Some(mut call) = thread.open.take() {
            let content = history_blocks(&call.blocks);
            let visible_bytes = output_bytes(&call.blocks);
            // The raw blocks (whole files a tool wrote, long thinking) are
            // not needed again, and a long run holds many calls.
            call.blocks = Vec::new();
            let content_json = Value::Array(content).to_string();
            let has_content = content_json != "[]";
            if has_content {
                let message: Arc<str> = Arc::from(format!(
                    r#"{{"content":{content_json},"role":"assistant"}}"#
                ));
                thread.history_bytes += message.len();
                if let Ok(mut history) = thread.history.lock() {
                    history.push(message);
                }
            }
            let completion = (capture && has_content).then(|| {
                // Same `content` text as in the history, so the next prompt
                // starts with exactly this message.
                let content_json = if content_json.len() > MAX_COMPLETION_BYTES {
                    json!([{"type": "text", "text": clip(&content_json, MAX_COMPLETION_BYTES)}])
                        .to_string()
                } else {
                    content_json
                };
                format!(
                    r#"{{"content":{content_json},"model":{},"role":"assistant","stop_reason":{},"type":"message"}}"#,
                    Value::String(call.model.clone()),
                    call.stop_reason
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                )
            });
            let held = HeldCall {
                output_bytes: visible_bytes,
                call,
                thread: key.clone(),
                agent_name: thread.agent_name.clone(),
                parent: thread.parent.clone(),
                completion,
                cost: None,
                extra: Vec::new(),
            };
            self.held.push(held);
        }
        let thread = self.thread(key, now);
        if !thread.pending.is_empty() {
            let blocks = std::mem::take(&mut thread.pending);
            let message: Arc<str> =
                Arc::from(json!({"role": "user", "content": blocks}).to_string());
            thread.history_bytes += message.len();
            if let Ok(mut history) = thread.history.lock() {
                history.push(message);
            }
        }
        Self::compact(thread);
    }

    /// Keep the resent history bounded. Calls already held keep the old
    /// history, so their prompts stay intact.
    fn compact(thread: &mut Thread) {
        if thread.history_bytes <= MAX_PROMPT_BYTES {
            return;
        }
        let old: Vec<Arc<str>> = thread.history.lock().map(|h| h.clone()).unwrap_or_default();
        let Some(first) = old.first().cloned() else {
            return;
        };
        let mut tail: Vec<Arc<str>> = Vec::new();
        let mut bytes = first.len();
        for message in old.iter().skip(1).rev() {
            if bytes + message.len() > MAX_PROMPT_BYTES / 2 {
                break;
            }
            bytes += message.len();
            tail.push(message.clone());
        }
        tail.reverse();
        // A user message of tool results must not open the kept tail without
        // the call that asked for them.
        while tail
            .first()
            .is_some_and(|m| m.starts_with(r#"{"content":[{"content""#))
        {
            bytes -= tail[0].len();
            tail.remove(0);
        }
        let dropped = old.len() - 1 - tail.len();
        let marker = text_message(
            "user",
            &format!(
                "[traceway-sre-agent left {dropped} earlier message(s) out of this telemetry \
                 record to bound its size. The coding tool still had them.]"
            ),
        );
        bytes += marker.len();
        let mut fresh = vec![first, marker];
        fresh.extend(tail);
        thread.history = Arc::new(Mutex::new(fresh));
        thread.history_bytes = bytes;
    }

    /// Forget a thread's history, as the tool did when it compacted its own
    /// context.
    pub fn reset_history(&mut self, key: &ThreadKey, note: &str, now: SystemTime) {
        self.finalize_call(key, now);
        let thread = self.thread(key, now);
        let first = thread
            .history
            .lock()
            .ok()
            .and_then(|h| h.first().cloned())
            .unwrap_or_else(|| text_message("user", ""));
        let marker = text_message("user", note);
        thread.history_bytes = first.len() + marker.len();
        thread.history = Arc::new(Mutex::new(vec![first, marker]));
    }

    /// One content block of the open call's response. A `tool_use` block
    /// also starts the tool's span: the tool runs from here on.
    pub fn push_block(&mut self, key: &ThreadKey, block: Value, now: SystemTime) {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            self.start_tool(key, &block, now);
        }
        if let Some(call) = self.open_call(key) {
            call.ended = now;
            call.blocks.push(block);
        }
    }

    fn start_tool(&mut self, key: &ThreadKey, block: &Value, now: SystemTime) {
        let Some(id) = block.get("id").and_then(Value::as_str) else {
            return;
        };
        if self.tools.contains_key(id) {
            return;
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let input = block.get("input").cloned().unwrap_or(Value::Null);
        let capture = self.capture();
        let parent = self.thread(key, now).parent.clone();
        // No `gen_ai.*` here: a tool span that carries one becomes an AI
        // Trace row of its own and counts as an extra turn.
        let mut attributes = vec![
            KeyValue::new("tool.name", name.clone()),
            KeyValue::new("tool.call.id", id.to_string()),
        ];
        if capture {
            let args = redact(&input.to_string()).into_owned();
            attributes.push(KeyValue::new(
                "tool.args",
                clip(&args, MAX_TOOL_ARGS).into_owned(),
            ));
        }
        let subagent = matches!(name.as_str(), "Agent" | "Task")
            && input.get("prompt").and_then(Value::as_str).is_some();
        let mut subagent_name = None;
        if subagent {
            let kind = input
                .get("subagent_type")
                .and_then(Value::as_str)
                .unwrap_or("general-purpose");
            attributes.push(KeyValue::new("agent.name", kind.to_string()));
            subagent_name = Some(format!("{} / {kind} sub-agent", self.meta.agent_name));
        }
        let span = self.pipeline.tracer.build_with_context(
            SpanBuilder::from_name(format!("execute_tool {name}"))
                .with_kind(SpanKind::Internal)
                .with_start_time(now)
                .with_attributes(attributes),
            &parent,
        );
        let cx = parent.with_span(span);
        if let Some(agent_name) = subagent_name {
            // The sub-agent's calls and tools hang under the tool call that
            // started it, and keep the job's conversation and user ids.
            let prompt = input.get("prompt").and_then(Value::as_str).unwrap_or("");
            self.totals.subagents += 1;
            self.add_thread(Some(id.to_string()), agent_name, cx.clone(), prompt, now);
        }
        self.totals.tool_calls += 1;
        self.tools.insert(
            id.to_string(),
            OpenTool {
                cx,
                background: false,
            },
        );
    }

    pub fn has_open_tool(&self, tool_use_id: &str) -> bool {
        self.tools.contains_key(tool_use_id)
    }

    /// The result of a tool call arrived. `background` keeps the span open:
    /// the tool only confirmed that a sub-agent was launched.
    pub fn tool_result(
        &mut self,
        key: &ThreadKey,
        tool_use_id: &str,
        content: &Value,
        is_error: bool,
        background: bool,
        now: SystemTime,
    ) {
        let text = redact(&result_text(content)).into_owned();
        let capture = self.capture();
        // A sub-agent that ran in the foreground is done once its tool call
        // returns, so its last model call is complete and can be priced with
        // the rest of the turn.
        let sub_thread = Some(tool_use_id.to_string());
        if !background && self.threads.contains_key(&sub_thread) {
            self.finalize_call(&sub_thread, now);
        }
        if let Some(tool) = self.tools.get_mut(tool_use_id) {
            let span = tool.cx.span();
            if capture {
                span.set_attribute(KeyValue::new(
                    "tool.result",
                    clip(&text, MAX_TOOL_RESULT).into_owned(),
                ));
            }
            span.set_attribute(KeyValue::new("tool.result.bytes", text.len() as i64));
            if is_error {
                span.set_attribute(KeyValue::new("tool.is_error", true));
                // What a tool printed is content, also when it failed.
                span.set_status(Status::error(if capture {
                    head(text.trim(), 200).to_string()
                } else {
                    "the tool reported an error".to_string()
                }));
            }
            if background {
                tool.background = true;
                span.set_attribute(KeyValue::new("agent.background", true));
            } else {
                span.end_with_timestamp(now);
                self.tools.remove(tool_use_id);
            }
        }
        let thread = self.thread(key, now);
        thread.pending.push(json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": clip(&text, MAX_HISTORY_TOOL_RESULT),
        }));
        thread.last_input_at = now;
    }

    /// A background sub-agent finished: close its thread and its tool span.
    pub fn finish_background_tool(&mut self, tool_use_id: &str, summary: &str, now: SystemTime) {
        let key = Some(tool_use_id.to_string());
        if self.threads.contains_key(&key) {
            self.finalize_call(&key, now);
        }
        if let Some(tool) = self.tools.remove(tool_use_id) {
            let span = tool.cx.span();
            if self.pipeline.capture_content && !summary.is_empty() {
                span.set_attribute(KeyValue::new(
                    "agent.result",
                    clip(&redact(summary), MAX_TOOL_RESULT).into_owned(),
                ));
            }
            span.end_with_timestamp(now);
        }
    }

    /// Text the tool put into the conversation itself (a reminder, a
    /// follow-up instruction).
    pub fn user_text(&mut self, key: &ThreadKey, text: &str, now: SystemTime) {
        let thread = self.thread(key, now);
        thread.pending.push(json!({
            "type": "text",
            "text": clip(&redact(text), MAX_HISTORY_TEXT),
        }));
        thread.last_input_at = now;
    }

    /// Calls that are complete and wait for their cost.
    pub fn held_mut(&mut self) -> &mut Vec<HeldCall> {
        &mut self.held
    }

    /// Close every thread's open call. Used when the tool reports a result
    /// and when its output ends.
    pub fn finalize_all(&mut self, now: SystemTime) {
        let keys: Vec<ThreadKey> = self.threads.keys().cloned().collect();
        for key in keys {
            self.finalize_call(&key, now);
        }
    }

    /// Turn every held call into a span, oldest first.
    pub fn emit_held(&mut self) {
        let mut held = std::mem::take(&mut self.held);
        held.sort_by_key(|h| h.call.started);
        for call in held {
            self.emit(call);
        }
    }

    fn emit(&mut self, held: HeldCall) {
        let HeldCall {
            call,
            thread,
            agent_name,
            parent,
            completion,
            cost,
            extra,
            ..
        } = held;
        let request_model = match (&thread, &self.meta.request_model) {
            // A sub-agent picks its own model, so only the answer names it.
            (None, Some(model)) => model.clone(),
            _ if call.model.is_empty() => "unknown".to_string(),
            _ => call.model.clone(),
        };
        let mut attributes = vec![
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.provider.name", self.meta.provider),
            KeyValue::new("gen_ai.request.model", request_model.clone()),
            KeyValue::new("trace.name", agent_name),
            KeyValue::new("gen_ai.conversation.id", self.meta.conversation_id.clone()),
            KeyValue::new("user.id", self.meta.user_id.clone()),
            // Token counts are integers and costs doubles. Traceway stores a
            // number sent as a string as 0.
            KeyValue::new("gen_ai.usage.input_tokens", call.usage.input_total() as i64),
            KeyValue::new("gen_ai.usage.output_tokens", call.usage.output as i64),
            KeyValue::new(
                "gen_ai.usage.cache_read.input_tokens",
                call.usage.cache_read as i64,
            ),
            // The name Traceway read before it knew the one above. Servers
            // released before December 2026 show 0 cached tokens without it.
            KeyValue::new(
                "gen_ai.usage.input_tokens.cached",
                call.usage.cache_read as i64,
            ),
            KeyValue::new(
                "gen_ai.usage.cache_creation.input_tokens",
                (call.usage.cache_write_5m + call.usage.cache_write_1h) as i64,
            ),
            // Traceway drops `gen_ai.usage.*` keys it has no column for, so
            // the cache writes are repeated under a key it keeps.
            KeyValue::new(
                "sre.usage.cache_write_input_tokens",
                (call.usage.cache_write_5m + call.usage.cache_write_1h) as i64,
            ),
            KeyValue::new(
                "sre.agent.thread",
                if thread.is_some() {
                    "sub-agent"
                } else {
                    "main"
                },
            ),
        ];
        if !call.model.is_empty() {
            attributes.push(KeyValue::new("gen_ai.response.model", call.model.clone()));
        }
        if !call.id.is_empty() {
            attributes.push(KeyValue::new("gen_ai.response.id", call.id.clone()));
        }
        if call.usage.reasoning > 0 {
            attributes.push(KeyValue::new(
                "gen_ai.usage.reasoning.output_tokens",
                call.usage.reasoning as i64,
            ));
            // The older name, for the same reason as the cached tokens.
            attributes.push(KeyValue::new(
                "gen_ai.usage.output_tokens.reasoning",
                call.usage.reasoning as i64,
            ));
        }
        if !call.usage.output_exact {
            attributes.push(KeyValue::new("sre.usage.output_tokens_estimated", true));
        }
        if let Some(reason) = &call.stop_reason {
            attributes.push(KeyValue::new(
                "gen_ai.response.finish_reasons",
                OtelValue::Array(Array::String(vec![StringValue::from(reason.clone())])),
            ));
        }
        if let Some(request_id) = &call.request_id {
            attributes.push(KeyValue::new("sre.request.id", request_id.clone()));
        }
        match cost {
            Some((input_cost, output_cost, source)) => {
                attributes.push(KeyValue::new("gen_ai.usage.input_cost", input_cost));
                attributes.push(KeyValue::new("gen_ai.usage.output_cost", output_cost));
                attributes.push(KeyValue::new("sre.cost.source", source));
                self.totals.cost_usd += input_cost + output_cost;
            }
            None => attributes.push(KeyValue::new("sre.cost.source", "unknown")),
        }
        attributes.extend(self.meta.attributes.iter().cloned());
        attributes.extend(extra);
        if self.capture() {
            let prompt = {
                let history = call.history.lock().map(|h| h.clone()).unwrap_or_default();
                let take = call.prompt_len.min(history.len());
                let mut prompt = String::with_capacity(
                    history[..take].iter().map(|m| m.len() + 1).sum::<usize>() + 16,
                );
                prompt.push_str(r#"{"messages":["#);
                for (i, message) in history[..take].iter().enumerate() {
                    if i > 0 {
                        prompt.push(',');
                    }
                    prompt.push_str(message);
                }
                prompt.push_str("]}");
                prompt
            };
            attributes.push(KeyValue::new("gen_ai.prompt", prompt));
            if let Some(completion) = completion {
                attributes.push(KeyValue::new("gen_ai.completion", completion));
            }
        }
        self.totals.model_calls += 1;
        self.totals.input_tokens += call.usage.input_total();
        self.totals.output_tokens += call.usage.output;

        // CLIENT, not INTERNAL: a failed call must keep its AI Trace row.
        let mut span = self.pipeline.tracer.build_with_context(
            SpanBuilder::from_name(format!("chat {request_model}"))
                .with_kind(SpanKind::Client)
                .with_start_time(call.started)
                .with_attributes(attributes),
            &parent,
        );
        if let Some((kind, message)) = &call.error {
            span.set_attribute(KeyValue::new("error.type", kind.clone()));
            span.add_event_with_timestamp(
                "exception",
                call.ended,
                exception_attributes(kind, message, "model call"),
            );
            span.set_status(Status::error(one_line(message, 200)));
        } else if let Some((kind, message)) = &call.interrupted {
            // The run's failure is already an Issue on the agent run phase.
            // Here it only marks the call that never finished.
            span.set_attribute(KeyValue::new("error.type", kind.clone()));
            span.set_attribute(KeyValue::new("sre.genai.interrupted", true));
            span.set_status(Status::error(one_line(message, 200)));
        }
        span.end_with_timestamp(call.ended.max(call.started));
    }

    /// Mark the calls that were still receiving output when the run ended.
    pub fn mark_interrupted(&mut self, failure: &RunFailure) {
        for thread in self.threads.values_mut() {
            let Some(call) = thread.open.as_mut() else {
                continue;
            };
            // A call that named its stop reason, or asked for a tool, had
            // finished: the run died while the tool ran.
            let asked_for_tool = call
                .blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
            if call.stop_reason.is_none() && !asked_for_tool && call.error.is_none() {
                call.interrupted = Some((
                    failure.kind.clone(),
                    format!(
                        "the coding tool's run ended before this response did: {}",
                        failure.message
                    ),
                ));
            }
        }
    }

    /// The output ended. Close what is still open and emit what is held.
    ///
    /// With a `failure` the run ended without its bill: a timeout, a crash,
    /// a kill. Those are the runs someone will want to read afterwards, so
    /// every call recorded so far is still exported, and says why it has no
    /// billed cost.
    pub fn finish(&mut self, now: SystemTime, failure: Option<&RunFailure>) {
        if let Some(failure) = failure {
            self.mark_interrupted(failure);
        }
        self.finalize_all(now);
        if let Some(failure) = failure {
            for held in &mut self.held {
                held.extra
                    .push(KeyValue::new("sre.agent.run_failure", failure.kind.clone()));
            }
        }
        self.emit_held();
        for (_, tool) in self.tools.drain() {
            let span = tool.cx.span();
            if !tool.background {
                span.set_attribute(KeyValue::new("tool.unfinished", true));
                if let Some(failure) = failure {
                    span.set_status(Status::error(format!(
                        "the coding tool's run ended before this tool returned ({})",
                        failure.kind
                    )));
                }
            }
            span.end_with_timestamp(now);
        }
        // The totals, so a job is searchable without opening every call.
        let mut attributes = vec![
            KeyValue::new("sre.agent.model_calls", self.totals.model_calls as i64),
            KeyValue::new("sre.agent.tool_calls", self.totals.tool_calls as i64),
            KeyValue::new("sre.agent.subagents", self.totals.subagents as i64),
            KeyValue::new("sre.agent.input_tokens", self.totals.input_tokens as i64),
            KeyValue::new("sre.agent.output_tokens", self.totals.output_tokens as i64),
        ];
        if let Some(failure) = failure {
            attributes.push(KeyValue::new("sre.agent.run_failure", failure.kind.clone()));
        }
        self.parent_span_attributes(attributes);
        self.parent
            .span()
            .set_attributes(std::mem::take(&mut self.parent_attributes));
    }

    /// Attributes for the span the conversation hangs under. The last value
    /// of a key wins, and all of them are set when the run ends.
    pub fn parent_span_attributes(&mut self, attributes: Vec<KeyValue>) {
        for attribute in attributes {
            match self
                .parent_attributes
                .iter_mut()
                .find(|kv| kv.key == attribute.key)
            {
                Some(existing) => existing.value = attribute.value,
                None => self.parent_attributes.push(attribute),
            }
        }
    }
}
