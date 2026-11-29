//! Reads Claude Code's `--output-format stream-json --verbose` output line by
//! line and records the conversation.
//!
//! What the stream looks like (Claude Code 2.1.x):
//! - `system/init` opens a turn. A run has more than one when a background
//!   sub-agent reports back after the first `result`.
//! - `assistant` carries one content block of a model response. Blocks of
//!   one response share `message.id` and arrive as separate events, with
//!   tool results in between when a tool finished before the response did.
//!   Its `usage.output_tokens` is only what was known when the response
//!   began.
//! - `stream_event` (with `--include-partial-messages`, main agent only)
//!   wraps the raw API events. `message_start` and `message_delta` give the
//!   real start, the stop reason and the exact output tokens.
//! - `user` carries tool results, and text Claude Code injected itself.
//! - `parent_tool_use_id` is set on everything a sub-agent says or does.
//! - `result` ends a turn with the bill: `modelUsage` holds tokens and
//!   `costUSD` per model, summed over the whole run so far.
//!
//! Cost per call: Traceway has no price list, and the stream prices nothing
//! per message. So model calls are held until `result`, and the cost Claude
//! Code reports for a model is shared out over that model's calls by token
//! weight. The weights are Anthropic's price ratios (cache read 0.1x, cache
//! write 1.25x for 5 minutes and 2x for 1 hour, output 5x input). At each
//! `result` the calls made since the one before share exactly what was
//! billed since then, so the sum over a job is what Claude Code billed.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use opentelemetry::KeyValue;
use serde_json::Value;

use super::genai::{Conversation, RunFailure, ThreadKey, Usage};
use super::recorder::StreamRecorder;

const W_INPUT: f64 = 1.0;
const W_CACHE_READ: f64 = 0.1;
const W_CACHE_WRITE_5M: f64 = 1.25;
const W_CACHE_WRITE_1H: f64 = 2.0;
const W_OUTPUT: f64 = 5.0;

/// USD per input token, per model, learned from the last `result` this
/// process saw. Prices a run that ended without a `result` (a timeout, a
/// crash), so the expensive failures do not show up as free. Such a cost is
/// an estimate and is marked as one.
static RATES: Mutex<Option<HashMap<String, f64>>> = Mutex::new(None);

/// `sre.cost.source` of a cost Claude Code billed.
pub const COST_REPORTED: &str = "claude_code_reported";
/// `sre.cost.source` of a cost worked out from an earlier run's price.
pub const COST_ESTIMATED: &str = "estimated_from_earlier_run";

fn u(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Usage as the Messages API reports it on a message.
fn parse_usage(usage: &Value) -> Usage {
    let creation = u(usage, "cache_creation_input_tokens");
    let (write_5m, write_1h) = match usage.get("cache_creation") {
        Some(split) if split.is_object() => (
            u(split, "ephemeral_5m_input_tokens"),
            u(split, "ephemeral_1h_input_tokens"),
        ),
        _ => (creation, 0),
    };
    Usage {
        input: u(usage, "input_tokens"),
        cache_read: u(usage, "cache_read_input_tokens"),
        cache_write_5m: write_5m,
        cache_write_1h: write_1h,
        output: u(usage, "output_tokens"),
        reasoning: usage
            .get("output_tokens_details")
            .map(|d| u(d, "thinking_tokens"))
            .unwrap_or(0),
        output_exact: false,
    }
}

fn input_weight(usage: &Usage) -> f64 {
    usage.input as f64 * W_INPUT
        + usage.cache_read as f64 * W_CACHE_READ
        + usage.cache_write_5m as f64 * W_CACHE_WRITE_5M
        + usage.cache_write_1h as f64 * W_CACHE_WRITE_1H
}

/// One entry of `modelUsage` in a `result`.
struct ModelBill {
    output_tokens: u64,
    /// USD billed for the model so far in this run.
    cost: f64,
    /// USD per input token, over everything billed so far.
    rate: Option<f64>,
}

fn parse_model_usage(result: &Value) -> HashMap<String, ModelBill> {
    let mut bills = HashMap::new();
    let Some(models) = result.get("modelUsage").and_then(Value::as_object) else {
        return bills;
    };
    for (model, m) in models {
        let creation = u(m, "cacheCreationInputTokens");
        let write_1h = u(m, "cacheCreationEphemeral1hInputTokens");
        let write_5m = match m.get("cacheCreationEphemeral5mInputTokens") {
            Some(v) => v.as_u64().unwrap_or(0),
            None => creation.saturating_sub(write_1h),
        };
        let output = u(m, "outputTokens");
        let weight = u(m, "inputTokens") as f64 * W_INPUT
            + u(m, "cacheReadInputTokens") as f64 * W_CACHE_READ
            + write_5m as f64 * W_CACHE_WRITE_5M
            + write_1h as f64 * W_CACHE_WRITE_1H
            + output as f64 * W_OUTPUT;
        let cost = m.get("costUSD").and_then(Value::as_f64).unwrap_or(0.0);
        bills.insert(
            model.clone(),
            ModelBill {
                output_tokens: output,
                cost,
                rate: (weight > 0.0 && cost > 0.0).then(|| cost / weight),
            },
        );
    }
    bills
}

/// `modelUsage` keys can carry a suffix the message's model id lacks.
fn same_model(key: &str, model: &str) -> bool {
    !model.is_empty() && (key == model || key.starts_with(model) || model.starts_with(key))
}

fn lookup<'a, T>(map: &'a HashMap<String, T>, model: &str) -> Option<&'a T> {
    map.get(model).or_else(|| {
        map.iter()
            .find(|(key, _)| same_model(key, model))
            .map(|(_, value)| value)
    })
}

pub struct ClaudeRecorder {
    conversation: Conversation,
    /// Output tokens per model already accounted for by earlier results.
    billed_output: HashMap<String, u64>,
    /// USD per model already put on exported calls.
    assigned_cost: HashMap<String, f64>,
    /// The model of the last real response, for a call that failed before
    /// any model answered.
    last_model: String,
    finished: bool,
}

impl ClaudeRecorder {
    pub fn new(conversation: Conversation) -> Self {
        ClaudeRecorder {
            conversation,
            billed_output: HashMap::new(),
            assigned_cost: HashMap::new(),
            last_model: String::new(),
            finished: false,
        }
    }

    pub fn feed_at(&mut self, line: &str, now: SystemTime) -> bool {
        let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
            return true;
        };
        let key: ThreadKey = event
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        match event.get("type").and_then(Value::as_str) {
            Some("stream_event") => return self.stream_event(&key, &event, now),
            Some("assistant") => self.assistant(&key, &event, now),
            Some("user") => self.user(&key, &event, now),
            Some("system") => self.system(&event, now),
            Some("result") => self.result(&event, now),
            _ => {}
        }
        true
    }

    fn stream_event(&mut self, key: &ThreadKey, event: &Value, now: SystemTime) -> bool {
        let Some(inner) = event.get("event") else {
            return true;
        };
        match inner.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                let Some(message) = inner.get("message") else {
                    return true;
                };
                let id = message.get("id").and_then(Value::as_str).unwrap_or("");
                let model = message.get("model").and_then(Value::as_str).unwrap_or("");
                // The request left `ttft_ms` before its first byte came
                // back, but never before the thread's last input.
                let ttft = Duration::from_millis(u(event, "ttft_ms"));
                let floor = self.conversation.last_input_at(key, now);
                let started = now.checked_sub(ttft).unwrap_or(now).max(floor).min(now);
                self.conversation.begin_call(key, id, model, started);
                if let Some(call) = self.conversation.open_call(key) {
                    call.usage = parse_usage(message.get("usage").unwrap_or(&Value::Null));
                    call.ended = now;
                }
                true
            }
            Some("message_delta") => {
                if let Some(call) = self.conversation.open_call(key) {
                    if let Some(usage) = inner.get("usage") {
                        call.usage.output = u(usage, "output_tokens");
                        call.usage.output_exact = true;
                        if let Some(details) = usage.get("output_tokens_details") {
                            call.usage.reasoning = u(details, "thinking_tokens");
                        }
                    }
                    if let Some(reason) =
                        inner.pointer("/delta/stop_reason").and_then(Value::as_str)
                    {
                        call.stop_reason = Some(reason.to_string());
                    }
                    call.ended = now;
                }
                true
            }
            Some("message_stop") => {
                if let Some(call) = self.conversation.open_call(key) {
                    call.ended = now;
                }
                true
            }
            // Block starts, deltas and stops repeat what the `assistant`
            // events carry in full.
            _ => false,
        }
    }

    fn assistant(&mut self, key: &ThreadKey, event: &Value, now: SystemTime) {
        let Some(message) = event.get("message") else {
            return;
        };
        let id = message.get("id").and_then(Value::as_str).unwrap_or("");
        let reported = message.get("model").and_then(Value::as_str).unwrap_or("");
        // Claude Code reports a failed API call as a message from the model
        // `<synthetic>`. The call was made to the model in use.
        let synthetic = reported == "<synthetic>";
        let model = if synthetic {
            self.last_model.clone()
        } else {
            if !reported.is_empty() && self.last_model != reported {
                self.last_model = reported.to_string();
            }
            reported.to_string()
        };
        let model = model.as_str();
        if self.conversation.open_call_id(key) != Some(id) {
            // No `message_start` announced this response (a sub-agent, or a
            // stream without partial messages): it began when the thread
            // last got input.
            let started = self.conversation.last_input_at(key, now);
            self.conversation.begin_call(key, id, model, started);
            if let Some(call) = self.conversation.open_call(key) {
                call.usage = parse_usage(message.get("usage").unwrap_or(&Value::Null));
            }
        }
        let error = event.get("error").and_then(Value::as_str);
        if let Some(call) = self.conversation.open_call(key) {
            if call.request_id.is_none() {
                call.request_id = event
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if call.stop_reason.is_none() {
                call.stop_reason = message
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if error.is_some() || synthetic {
                let text = message
                    .pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("the model call failed");
                call.error = Some((error.unwrap_or("api_error").to_string(), text.to_string()));
            }
        }
        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            for block in blocks {
                self.conversation.push_block(key, block.clone(), now);
            }
        }
    }

    fn user(&mut self, key: &ThreadKey, event: &Value, now: SystemTime) {
        let content = event.pointer("/message/content").unwrap_or(&Value::Null);
        match content {
            Value::String(text) => self.conversation.user_text(key, text, now),
            Value::Array(blocks) => {
                // An agent launched in the background answers at once, and
                // its work follows under the same tool call.
                let background = event
                    .pointer("/tool_use_result/isAsync")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_result") => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let is_error = block
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            self.conversation.tool_result(
                                key,
                                id,
                                block.get("content").unwrap_or(&Value::Null),
                                is_error,
                                background,
                                now,
                            );
                        }
                        Some("text") => {
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            self.conversation.user_text(key, text, now);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn system(&mut self, event: &Value, now: SystemTime) {
        match event.get("subtype").and_then(Value::as_str) {
            Some("init") => {
                let mut attributes = Vec::new();
                for (field, key) in [
                    ("session_id", "sre.agent.session_id"),
                    ("model", "sre.agent.resolved_model"),
                    ("claude_code_version", "sre.agent.cli_version"),
                    ("permissionMode", "sre.agent.cli_permission_mode"),
                ] {
                    if let Some(value) = event.get(field).and_then(Value::as_str) {
                        attributes.push(KeyValue::new(key, value.to_string()));
                    }
                }
                self.conversation.parent_span_attributes(attributes);
            }
            Some("task_notification") => {
                if let Some(id) = event.get("tool_use_id").and_then(Value::as_str) {
                    let summary = event.get("summary").and_then(Value::as_str).unwrap_or("");
                    self.conversation.finish_background_tool(id, summary, now);
                }
            }
            Some("compact_boundary") => self.conversation.reset_history(
                &None,
                "[Claude Code compacted its context here. It replaced the earlier messages with \
                 a summary that is not part of its output stream.]",
                now,
            ),
            _ => {}
        }
    }

    /// A turn ended. Price what is held and export it.
    fn result(&mut self, event: &Value, now: SystemTime) {
        // Only the main agent is done. A background sub-agent may still be
        // in the middle of a response.
        self.conversation.finalize_call(&None, now);
        let bills = parse_model_usage(event);

        // Share out the output tokens the stream did not report per call.
        let mut exact: HashMap<String, u64> = HashMap::new();
        let mut loose: HashMap<String, usize> = HashMap::new();
        for held in self.conversation.held_mut().iter() {
            if held.call.usage.output_exact {
                *exact.entry(held.call.model.clone()).or_default() += held.call.usage.output;
            } else {
                *loose.entry(held.call.model.clone()).or_default() += held.output_bytes.max(1);
            }
        }
        for (model, total_bytes) in &loose {
            let Some(bill) = lookup(&bills, model) else {
                continue;
            };
            let billed = lookup(&self.billed_output, model).copied().unwrap_or(0);
            let known = exact.get(model).copied().unwrap_or(0);
            let remaining = bill
                .output_tokens
                .saturating_sub(billed)
                .saturating_sub(known);
            for held in self.conversation.held_mut().iter_mut() {
                if &held.call.model == model && !held.call.usage.output_exact {
                    let share =
                        remaining as f64 * held.output_bytes.max(1) as f64 / *total_bytes as f64;
                    held.call.usage.output = held.call.usage.output.max(share.round() as u64);
                }
            }
        }
        for (model, bill) in &bills {
            self.billed_output.insert(model.clone(), bill.output_tokens);
        }

        let rates: HashMap<String, f64> = bills
            .iter()
            .filter_map(|(model, bill)| bill.rate.map(|rate| (model.clone(), rate)))
            .collect();
        // The calls waiting for this bill share what was billed since the
        // last one, so the job adds up to what Claude Code charged even
        // when the stream and the bill disagree by a call (one it cancelled
        // and never counted, say). When they disagree by a lot, a
        // background sub-agent is still mid-response and its share is not
        // known yet: then the bill's overall rate is the better price.
        let mut shares: HashMap<String, f64> = HashMap::new();
        for (model, bill) in &bills {
            let Some(overall) = bill.rate else { continue };
            let weight: f64 = self
                .conversation
                .held_mut()
                .iter()
                .filter(|held| held.cost.is_none() && same_model(model, &held.call.model))
                .map(|held| {
                    input_weight(&held.call.usage) + held.call.usage.output as f64 * W_OUTPUT
                })
                .sum();
            if weight <= 0.0 {
                continue;
            }
            let unassigned = bill.cost - self.assigned_cost.get(model).copied().unwrap_or(0.0);
            let exact = unassigned / weight;
            let rate = if exact >= overall / 2.0 && exact <= overall * 2.0 {
                exact
            } else {
                overall
            };
            *self.assigned_cost.entry(model.clone()).or_default() += rate * weight;
            shares.insert(model.clone(), rate);
        }
        self.price_held(&shares, COST_REPORTED);
        if !rates.is_empty()
            && let Ok(mut cache) = RATES.lock()
        {
            cache.get_or_insert_with(HashMap::new).extend(rates);
        }

        let mut attributes = Vec::new();
        if let Some(cost) = event.get("total_cost_usd").and_then(Value::as_f64) {
            attributes.push(KeyValue::new("sre.agent.cost_usd", cost));
        }
        for (field, key) in [
            ("subtype", "sre.agent.result"),
            ("terminal_reason", "sre.agent.terminal_reason"),
        ] {
            if let Some(value) = event.get(field).and_then(Value::as_str) {
                attributes.push(KeyValue::new(key, value.to_string()));
            }
        }
        self.conversation.parent_span_attributes(attributes);
        self.conversation.emit_held();
    }

    fn price_held(&mut self, rates: &HashMap<String, f64>, source: &'static str) {
        for held in self.conversation.held_mut().iter_mut() {
            if held.cost.is_some() {
                continue;
            }
            if let Some(rate) = lookup(rates, &held.call.model) {
                let usage = &held.call.usage;
                held.cost = Some((
                    rate * input_weight(usage),
                    rate * usage.output as f64 * W_OUTPUT,
                    source,
                ));
            }
        }
    }

    /// The output ended at `now`. Whatever never got a `result` (the run
    /// timed out, crashed or was killed) is still exported: priced with the
    /// last known rate when there is one, and marked as an estimate.
    pub fn finish_at(&mut self, failure: Option<&RunFailure>, now: SystemTime) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(failure) = failure {
            self.conversation.mark_interrupted(failure);
        }
        self.conversation.finalize_all(now);
        let cached = RATES
            .lock()
            .ok()
            .and_then(|c| c.clone())
            .unwrap_or_default();
        self.price_held(&cached, COST_ESTIMATED);
        for held in self.conversation.held_mut().iter_mut() {
            if held.cost.is_some() {
                held.extra.push(KeyValue::new("sre.cost.estimated", true));
            }
        }
        self.conversation.finish(now, failure);
    }
}

impl StreamRecorder for ClaudeRecorder {
    /// Returns false for lines the saved log can do without (token-by-token
    /// deltas that the full blocks repeat).
    fn feed(&mut self, line: &str) -> bool {
        if self.finished {
            return true;
        }
        self.feed_at(line, SystemTime::now())
    }

    fn finish(&mut self, failure: Option<&RunFailure>) {
        self.finish_at(failure, SystemTime::now());
    }
}

impl Drop for ClaudeRecorder {
    /// Dropped without `finish`: the job was aborted while the tool ran.
    fn drop(&mut self) {
        self.finish_at(Some(&RunFailure::aborted()), SystemTime::now());
    }
}
