//! The recorded streams of the real tools, replayed through an in-memory
//! exporter, and the job and poll scopes. These check the span contract the
//! Traceway setup skill states (`ai-usage.md`, `ai-agent.md`,
//! `data-model.md`), not only what the code happens to emit.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use opentelemetry::trace::{SpanId, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, Value as OtelValue};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
use serde_json::{Value, json};

use super::claude_stream::{COST_ESTIMATED, COST_REPORTED, ClaudeRecorder};
use super::codex_stream::CodexRecorder;
use super::genai::{Conversation, ConversationMeta, RunFailure};
use super::recorder::StreamRecorder;
use super::scope::{JOB_SPAN, JobMeta, JobScope, POLL_SPAN, PollScope, ProcSpan};
use super::testing::{TEST_TOKEN, attr, float, gen_ai_keys, int, pipeline, text};
use super::{Pipeline, REDACTED};

const CLAUDE: &str = include_str!("../../tests/fixtures/claude-stream.jsonl");
const CLAUDE_NO_PARTIALS: &str =
    include_str!("../../tests/fixtures/claude-stream-no-partials.jsonl");
const CODEX: &str = include_str!("../../tests/fixtures/codex-stream.jsonl");

const FIRST_PROMPT: &str = "Fix the page with key abc123.";
const JOB_ID: &str = "abc123-20261129000000";
const PROJECT_ID: &str = "11111111-2222-3333-4444-555555555555";

fn t0() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

/// Line `i` of a replayed stream arrives 200 ms after the one before.
fn at(i: usize) -> SystemTime {
    t0() + Duration::from_millis(200 * (i as u64 + 1))
}

struct Run {
    exporter: InMemorySpanExporter,
    /// The span the conversation hangs under, as the agent run phase does.
    parent: SpanId,
    parent_cx: Context,
}

fn new_conversation(
    capture: bool,
    provider: &'static str,
    model: Option<&str>,
) -> (Conversation, Run) {
    let (pipeline, exporter) = pipeline(capture);
    conversation_on(&pipeline, exporter, provider, model)
}

fn conversation_on(
    pipeline: &Arc<Pipeline>,
    exporter: InMemorySpanExporter,
    provider: &'static str,
    model: Option<&str>,
) -> (Conversation, Run) {
    let phase = pipeline.tracer.start("sre.agent_run");
    let parent_cx = Context::new().with_span(phase);
    let parent = parent_cx.span().span_context().span_id();
    let meta = ConversationMeta {
        conversation_id: JOB_ID.into(),
        user_id: PROJECT_ID.into(),
        agent_name: "SRE Agent".into(),
        provider,
        request_model: model.map(str::to_string),
        attributes: vec![KeyValue::new("sre.job.id", JOB_ID)],
    };
    let conversation = Conversation::new(
        pipeline.clone(),
        parent_cx.clone(),
        meta,
        FIRST_PROMPT,
        t0(),
    );
    (
        conversation,
        Run {
            exporter,
            parent,
            parent_cx,
        },
    )
}

impl Run {
    /// Every finished span, the phase span included.
    fn spans(&self) -> Vec<SpanData> {
        self.parent_cx.span().end();
        self.exporter.get_finished_spans().unwrap()
    }
}

fn replay_claude(stream: &str, capture: bool) -> Vec<SpanData> {
    let (conversation, run) = new_conversation(capture, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    let mut last = 0;
    for (i, line) in stream.lines().enumerate() {
        recorder.feed_at(line, at(i));
        last = i;
    }
    recorder.finish_at(None, at(last + 1));
    run.spans()
}

/// The model-call spans, in the order the calls started.
fn chats(spans: &[SpanData]) -> Vec<&SpanData> {
    let mut chats: Vec<&SpanData> = spans
        .iter()
        .filter(|s| s.name.starts_with("chat "))
        .collect();
    chats.sort_by_key(|s| s.start_time);
    chats
}

fn tools(spans: &[SpanData]) -> Vec<&SpanData> {
    let mut tools: Vec<&SpanData> = spans
        .iter()
        .filter(|s| s.name.starts_with("execute_tool "))
        .collect();
    tools.sort_by_key(|s| s.start_time);
    tools
}

fn is_main(span: &SpanData) -> bool {
    text(span, "sre.agent.thread") == "main"
}

fn messages(span: &SpanData) -> Vec<Value> {
    let prompt: Value = serde_json::from_str(&text(span, "gen_ai.prompt")).unwrap();
    prompt["messages"].as_array().unwrap().clone()
}

fn completion(span: &SpanData) -> Option<Value> {
    attr(span, "gen_ai.completion").map(|v| serde_json::from_str(v.as_str().as_ref()).unwrap())
}

fn has_exception_event(span: &SpanData) -> bool {
    span.events.iter().any(|e| e.name == "exception")
}

fn is_error(span: &SpanData) -> bool {
    matches!(span.status, Status::Error { .. })
}

/// What `ai-usage.md` asks of every model-call span ("Self-check a span").
fn assert_model_call_contract(span: &SpanData, provider: &str) {
    assert_eq!(span.span_kind, SpanKind::Client, "{}", span.name);
    let model = text(span, "gen_ai.request.model");
    assert_eq!(span.name, format!("chat {model}"));
    assert_eq!(text(span, "gen_ai.operation.name"), "chat");
    assert_eq!(text(span, "gen_ai.provider.name"), provider);
    assert!(!text(span, "trace.name").is_empty());
    assert_eq!(text(span, "gen_ai.conversation.id"), JOB_ID);
    assert_eq!(text(span, "user.id"), PROJECT_ID);
    // Integers, never strings: Traceway stores a string count as 0.
    assert!(int(span, "gen_ai.usage.input_tokens") >= 0);
    assert!(int(span, "gen_ai.usage.output_tokens") >= 0);
    assert!(int(span, "gen_ai.usage.cache_read.input_tokens") >= 0);
    for key in ["gen_ai.usage.input_cost", "gen_ai.usage.output_cost"] {
        if let Some(value) = attr(span, key) {
            assert!(matches!(value, OtelValue::F64(_)), "{key} must be a double");
        }
    }
    // The content attributes Traceway does not read must not be sent.
    for key in ["gen_ai.input.messages", "gen_ai.output.messages"] {
        assert!(attr(span, key).is_none(), "{key} on {}", span.name);
    }
    // Never as span attributes on an INTERNAL span, and not needed here.
    for key in [
        "exception.type",
        "exception.message",
        "exception.stacktrace",
    ] {
        assert!(attr(span, key).is_none());
    }
    assert!(span.end_time >= span.start_time);
}

/// Everything that is not a model call must stay free of `gen_ai.*`, or
/// Traceway counts it as one. And no span may carry a key twice.
fn assert_only_model_calls_carry_gen_ai(spans: &[SpanData]) {
    for span in spans {
        let mut keys: Vec<&str> = span.attributes.iter().map(|kv| kv.key.as_str()).collect();
        keys.sort_unstable();
        let total = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), total, "a key is set twice on {}", span.name);
        if !span.name.starts_with("chat ") {
            assert_eq!(gen_ai_keys(span), Vec::<String>::new(), "{}", span.name);
        }
    }
}

/// Each turn's prompt starts with the previous turn's whole prompt and its
/// answer. Traceway's chat timeline merges turns on exactly that.
fn assert_history_is_resent(calls: &[&SpanData]) {
    for pair in calls.windows(2) {
        let (previous, next) = (messages(pair[0]), messages(pair[1]));
        let mut expected = previous.clone();
        if let Some(done) = completion(pair[0]) {
            assert!(done["content"].is_array(), "Anthropic message shape");
            expected.push(json!({"content": done["content"], "role": "assistant"}));
        }
        assert!(
            next.len() >= expected.len(),
            "the prompt of `{}` is shorter than the history before it",
            text(pair[1], "gen_ai.response.id")
        );
        assert_eq!(&next[..expected.len()], &expected[..]);
    }
}

#[test]
fn claude_stream_becomes_model_calls_tools_and_a_sub_agent() {
    let spans = replay_claude(CLAUDE, true);
    let calls = chats(&spans);
    // Nine responses of the main agent and two of its sub-agent, each once.
    assert_eq!(calls.len(), 11);
    let mut ids: Vec<String> = calls
        .iter()
        .map(|s| text(s, "gen_ai.response.id"))
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 11, "one span per provider request");

    for call in &calls {
        assert_model_call_contract(call, "anthropic");
        assert_eq!(text(call, "gen_ai.response.model"), "claude-haiku-5-5");
        assert_eq!(text(call, "sre.cost.source"), COST_REPORTED);
        assert!(float(call, "gen_ai.usage.input_cost") > 0.0);
        assert!(float(call, "gen_ai.usage.output_cost") > 0.0);
        assert!(attr(call, "sre.agent.run_failure").is_none());
        assert!(!is_error(call));
        // The prompt is a `{"messages":[...]}` object that opens with what
        // the daemon gave the tool.
        let first = &messages(call)[0];
        assert_eq!(first["role"], "user");
    }
    assert_only_model_calls_carry_gen_ai(&spans);

    // The main agent and the sub-agent are named apart and share the
    // conversation and the user.
    let main: Vec<&SpanData> = calls.iter().copied().filter(|s| is_main(s)).collect();
    let sub: Vec<&SpanData> = calls.iter().copied().filter(|s| !is_main(s)).collect();
    assert_eq!((main.len(), sub.len()), (9, 2));
    for call in &main {
        assert_eq!(text(call, "trace.name"), "SRE Agent");
        assert_eq!(messages(call)[0]["content"], FIRST_PROMPT);
    }
    for call in &sub {
        assert_eq!(
            text(call, "trace.name"),
            "SRE Agent / general-purpose sub-agent"
        );
    }
    assert_history_is_resent(&main);
    assert_history_is_resent(&sub);

    // With partial messages the main agent's token counts are exact.
    let first = main[0];
    assert_eq!(int(first, "gen_ai.usage.input_tokens"), 2 + 27536);
    assert_eq!(int(first, "gen_ai.usage.cache_read.input_tokens"), 27536);
    assert_eq!(int(first, "gen_ai.usage.output_tokens"), 101);
    assert_eq!(int(first, "gen_ai.usage.reasoning.output_tokens"), 19);
    assert!(attr(first, "sre.usage.output_tokens_estimated").is_none());
    assert_eq!(
        attr(first, "gen_ai.response.finish_reasons")
            .unwrap()
            .to_string(),
        "[\"tool_use\"]"
    );
    // The completion is the Anthropic message shape, tool call included,
    // which is where Traceway reads tool names from.
    let done = completion(first).unwrap();
    let blocks = done["content"].as_array().unwrap();
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "tool_use" && b["name"] == "Bash")
    );
    // The tool's result comes back in the next prompt.
    let second = messages(main[1]);
    let result = &second.last().unwrap()["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["content"], "broken");

    // What Claude Code billed is what the calls add up to.
    let total: f64 = calls
        .iter()
        .map(|s| float(s, "gen_ai.usage.input_cost") + float(s, "gen_ai.usage.output_cost"))
        .sum();
    assert!(
        (total - 0.00479931).abs() < 1e-9,
        "calls add up to {total}, the run was billed 0.00479931"
    );
    let output: i64 = calls
        .iter()
        .map(|s| int(s, "gen_ai.usage.output_tokens"))
        .sum();
    assert!(
        (output - 2502).abs() <= 2,
        "{output} of 2502 billed output tokens"
    );
}

#[test]
fn claude_tools_are_plain_spans_next_to_the_calls() {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let parent = run.parent;
    let mut recorder = ClaudeRecorder::new(conversation);
    for (i, line) in CLAUDE.lines().enumerate() {
        recorder.feed_at(line, at(i));
    }
    recorder.finish_at(None, at(100));
    let spans = run.spans();
    let tools = tools(&spans);
    let names: Vec<&str> = tools.iter().map(|s| s.name.as_ref()).collect();
    assert_eq!(
        names,
        [
            "execute_tool Bash",
            "execute_tool Read",
            "execute_tool Bash",
            "execute_tool Agent",
            "execute_tool Bash",
            "execute_tool Read",
            "execute_tool StructuredOutput",
            "execute_tool Read",
            "execute_tool Read",
            "execute_tool Edit",
            "execute_tool StructuredOutput",
        ]
    );
    for tool in &tools {
        assert_eq!(tool.span_kind, SpanKind::Internal);
        assert_eq!(
            format!("execute_tool {}", text(tool, "tool.name")),
            tool.name
        );
        assert!(text(tool, "tool.call.id").starts_with("toolu_"));
        assert!(attr(tool, "tool.args").is_some());
        assert!(attr(tool, "tool.result").is_some());
        assert!(attr(tool, "tool.unfinished").is_none());
        assert!(tool.end_time >= tool.start_time);
    }
    // A failed tool call is an error on its span.
    let failed: Vec<&&SpanData> = tools.iter().filter(|s| is_error(s)).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        attr(failed[0], "tool.is_error"),
        Some(OtelValue::Bool(true))
    );

    // The sub-agent's calls and tools hang under the tool call that started
    // it. Everything else is a sibling under the agent run phase.
    let agent = tools
        .iter()
        .find(|s| s.name == "execute_tool Agent")
        .unwrap();
    assert_eq!(text(agent, "agent.name"), "general-purpose");
    assert_eq!(attr(agent, "agent.background"), Some(OtelValue::Bool(true)));
    assert!(text(agent, "agent.result").contains("notes.txt"));
    let agent_id = agent.span_context.span_id();
    let under_agent: Vec<&str> = spans
        .iter()
        .filter(|s| s.parent_span_id == agent_id)
        .map(|s| s.name.as_ref())
        .collect();
    assert_eq!(under_agent.len(), 4, "{under_agent:?}");
    for span in spans.iter().filter(|s| s.name != "sre.agent_run") {
        let sub_agent_call = span.name.starts_with("chat ") && !is_main(span);
        if span.parent_span_id != agent_id {
            assert!(!sub_agent_call);
            assert_eq!(span.parent_span_id, parent, "{}", span.name);
        }
    }

    // The phase span carries the totals and what the tool said about itself.
    let phase = spans.iter().find(|s| s.name == "sre.agent_run").unwrap();
    assert_eq!(int(phase, "sre.agent.model_calls"), 11);
    assert_eq!(int(phase, "sre.agent.tool_calls"), 11);
    assert_eq!(int(phase, "sre.agent.subagents"), 1);
    assert_eq!(text(phase, "sre.agent.cli_version"), "2.1.322");
    assert_eq!(text(phase, "sre.agent.result"), "success");
    assert!((float(phase, "sre.agent.cost_usd") - 0.00479931).abs() < 1e-9);
}

#[test]
fn claude_stream_without_partial_messages_still_adds_up() {
    let spans = replay_claude(CLAUDE_NO_PARTIALS, true);
    let calls = chats(&spans);
    assert_eq!(calls.len(), 9);
    for call in &calls {
        assert_model_call_contract(call, "anthropic");
        // Nothing in this stream says how many tokens a response had, so
        // the bill's output tokens are shared out and marked as such.
        assert_eq!(
            attr(call, "sre.usage.output_tokens_estimated"),
            Some(OtelValue::Bool(true))
        );
        assert_eq!(text(call, "sre.cost.source"), COST_REPORTED);
    }
    assert_only_model_calls_carry_gen_ai(&spans);
    let main: Vec<&SpanData> = calls.iter().copied().filter(|s| is_main(s)).collect();
    assert_eq!(main.len(), 7);
    assert_history_is_resent(&main);

    let output: i64 = calls
        .iter()
        .map(|s| int(s, "gen_ai.usage.output_tokens"))
        .sum();
    assert!((output - 2516).abs() <= calls.len() as i64, "{output}");
    let total: f64 = calls
        .iter()
        .map(|s| float(s, "gen_ai.usage.input_cost") + float(s, "gen_ai.usage.output_cost"))
        .sum();
    assert!(
        (total - 0.01183222).abs() < 1e-9,
        "calls add up to {total}, the run was billed 0.01183222"
    );
    assert_eq!(tools(&spans).len(), 10);
}

#[test]
fn content_stays_home_when_capture_is_off() {
    for spans in [
        replay_claude(CLAUDE, false),
        replay_codex(CODEX, false, None),
    ] {
        assert!(!chats(&spans).is_empty());
        for span in &spans {
            for key in [
                "gen_ai.prompt",
                "gen_ai.completion",
                "tool.args",
                "tool.result",
                "agent.result",
            ] {
                assert!(attr(span, key).is_none(), "{key} on {}", span.name);
            }
        }
        // Everything about tokens, cost and structure is still there.
        for call in chats(&spans) {
            assert!(int(call, "gen_ai.usage.input_tokens") >= 0);
            assert_eq!(text(call, "gen_ai.conversation.id"), JOB_ID);
        }
        assert!(tools(&spans).iter().all(|t| attr(t, "tool.name").is_some()));
        // Nothing the tool printed is anywhere on a span, not even as the
        // status of a tool call that failed.
        let all = format!("{spans:?}");
        assert!(!all.contains("notes.txt"), "tool output leaked");
        assert!(!all.contains("File does not exist"), "tool output leaked");
    }
}

#[test]
fn the_telemetry_token_is_redacted_everywhere() {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    // The tool read the config file and quoted the token wherever it can.
    let lines = [
        json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-test", "content": [
            {"type": "thinking", "thinking": format!("the token is {TEST_TOKEN}")},
            {"type": "text", "text": format!("I found {TEST_TOKEN} in config.yaml")},
            {"type": "tool_use", "id": "toolu_1", "name": "Bash",
             "input": {"command": format!("curl -H 'Authorization: Bearer {TEST_TOKEN}' x")}},
        ]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
             "content": format!("token: {TEST_TOKEN}")},
            {"type": "text", "text": format!("reminder about {TEST_TOKEN}")},
        ]}}),
        json!({"type": "assistant", "error": "rate_limit", "message": {"id": "msg_2",
            "model": "<synthetic>", "content": [
            {"type": "text", "text": format!("API error for {TEST_TOKEN}")},
        ]}}),
    ];
    for (i, line) in lines.iter().enumerate() {
        recorder.feed_at(&line.to_string(), at(i));
    }
    recorder.finish_at(
        Some(&RunFailure::new(
            "CodingToolCrashed",
            format!("stderr said {TEST_TOKEN}"),
        )),
        at(10),
    );
    let spans = run.spans();
    assert_eq!(chats(&spans).len(), 2);
    let all = format!("{spans:?}");
    assert!(!all.contains(TEST_TOKEN), "the token reached a span");
    assert!(all.contains(REDACTED));
    assert_eq!(
        super::redact(&format!("a {TEST_TOKEN} b")),
        format!("a {REDACTED} b")
    );
    assert!(super::contains_secret(format!("x{TEST_TOKEN}y").as_bytes()));
    assert!(!super::contains_secret(b"nothing here"));

    // The call the provider failed is an error with an Issue behind it, and
    // keeps what says whose call it was.
    let failed = chats(&spans)[1];
    assert_eq!(failed.span_kind, SpanKind::Client);
    assert!(is_error(failed));
    assert!(has_exception_event(failed));
    assert_eq!(text(failed, "error.type"), "rate_limit");
    assert_eq!(text(failed, "trace.name"), "SRE Agent");
    assert_eq!(text(failed, "gen_ai.conversation.id"), JOB_ID);
    assert_eq!(text(failed, "user.id"), PROJECT_ID);
}

#[test]
fn a_run_without_a_result_still_exports_its_conversation() {
    // A model no other test prices, so no earlier rate can apply.
    let stream = CLAUDE.replace("claude-haiku-5-5", "claude-never-billed");
    // Cut inside the second turn's response, before any `result`: the
    // tool timed out, crashed, or was killed.
    let cut = 9;
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    for (i, line) in stream.lines().take(cut).enumerate() {
        recorder.feed_at(line, at(i));
    }
    // Nothing was exported yet: model calls wait for the bill.
    assert!(
        run.exporter
            .get_finished_spans()
            .unwrap()
            .iter()
            .all(|s| !s.name.starts_with("chat "))
    );
    let failure = RunFailure::new(
        "CodingToolTimeout",
        "Claude Code did not finish within 45 minutes",
    );
    recorder.finish_at(Some(&failure), at(cut));
    // Finishing twice, or feeding afterwards, changes nothing.
    recorder.finish_at(None, at(cut + 1));
    assert!(recorder.feed(stream.lines().nth(cut).unwrap()));

    let spans = run.spans();
    let calls = chats(&spans);
    assert_eq!(calls.len(), 2, "both calls made before the kill");
    for call in &calls {
        assert_model_call_contract(call, "anthropic");
        assert_eq!(text(call, "sre.agent.run_failure"), "CodingToolTimeout");
        // No bill, no earlier price: no cost, and the span says so.
        assert_eq!(text(call, "sre.cost.source"), "unknown");
        assert!(attr(call, "gen_ai.usage.input_cost").is_none());
        assert!(attr(call, "gen_ai.usage.output_cost").is_none());
        assert!(attr(call, "gen_ai.prompt").is_some());
    }
    assert_history_is_resent(&calls);
    // The first call had ended. The second was mid-response: it asked for a
    // tool, so the run died while tools ran, and it is not a failed call.
    assert!(!is_error(calls[0]));
    assert!(attr(calls[1], "sre.genai.interrupted").is_none());
    assert_eq!(
        attr(calls[1], "sre.usage.output_tokens_estimated"),
        Some(OtelValue::Bool(true))
    );
    // The tool that never returned says so.
    let tools = tools(&spans);
    assert_eq!(tools.len(), 2);
    assert!(attr(tools[0], "tool.unfinished").is_none());
    assert!(attr(tools[0], "tool.result").is_some());
    assert_eq!(
        attr(tools[1], "tool.unfinished"),
        Some(OtelValue::Bool(true))
    );
    assert!(is_error(tools[1]));
    let phase = spans.iter().find(|s| s.name == "sre.agent_run").unwrap();
    assert_eq!(text(phase, "sre.agent.run_failure"), "CodingToolTimeout");
    assert_eq!(int(phase, "sre.agent.model_calls"), 2);
    assert_only_model_calls_carry_gen_ai(&spans);
}

#[test]
fn a_response_cut_short_is_marked_and_a_pending_tool_is_unfinished() {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    let lines = [
        json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-never-billed",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash",
                         "input": {"command": "sleep 3600"}}]}}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_9", "message": {"id": "msg_2",
            "model": "claude-never-billed",
            "content": [{"type": "text", "text": "I am still writing when"}]}}),
    ];
    for (i, line) in lines.iter().enumerate() {
        recorder.feed_at(&line.to_string(), at(i));
    }
    drop(recorder); // the job was aborted: nobody called `finish`
    let spans = run.spans();
    let calls = chats(&spans);
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(text(call, "sre.agent.run_failure"), "CodingToolAborted");
    }
    // Waiting for its tool: complete, not an error.
    assert!(!is_error(calls[0]));
    // Still writing: cut short. Marked, but not a second Issue.
    let cut = calls[1];
    assert!(is_error(cut));
    assert_eq!(
        attr(cut, "sre.genai.interrupted"),
        Some(OtelValue::Bool(true))
    );
    assert_eq!(text(cut, "error.type"), "CodingToolAborted");
    assert!(!has_exception_event(cut));
    assert_eq!(cut.span_kind, SpanKind::Client);

    let tool = tools(&spans)[0];
    assert_eq!(attr(tool, "tool.unfinished"), Some(OtelValue::Bool(true)));
    assert!(is_error(tool));
}

#[test]
fn a_run_without_a_result_is_priced_from_an_earlier_one_and_says_so() {
    // One whole run teaches the price of the model.
    let whole = CLAUDE.replace("claude-haiku-5-5", "claude-estimate-test");
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    for (i, line) in whole.lines().enumerate() {
        recorder.feed_at(line, at(i));
    }
    recorder.finish_at(None, at(100));
    let billed = chats(&run.spans())
        .iter()
        .map(|s| float(s, "gen_ai.usage.input_cost"))
        .fold(0.0, f64::max);
    assert!(billed > 0.0);

    // The next run of this process dies before its result.
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    for (i, line) in whole.lines().take(6).enumerate() {
        recorder.feed_at(line, at(i));
    }
    recorder.finish_at(
        Some(&RunFailure::new("CodingToolCrashed", "exit 137")),
        at(6),
    );
    let spans = run.spans();
    let calls = chats(&spans);
    assert_eq!(calls.len(), 1);
    assert_eq!(text(calls[0], "sre.cost.source"), COST_ESTIMATED);
    assert_eq!(
        attr(calls[0], "sre.cost.estimated"),
        Some(OtelValue::Bool(true))
    );
    assert!(float(calls[0], "gen_ai.usage.input_cost") > 0.0);
    assert_eq!(text(calls[0], "sre.agent.run_failure"), "CodingToolCrashed");
}

#[test]
fn a_foreground_sub_agent_is_priced_with_its_turn() {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    let usage = json!({"input_tokens": 10, "output_tokens": 1});
    let lines = [
        json!({"type": "assistant", "message": {"id": "msg_main_1", "model": "claude-fg",
            "usage": usage, "content": [{"type": "tool_use", "id": "toolu_agent", "name": "Agent",
            "input": {"subagent_type": "Explore", "prompt": "Find the bug"}}]}}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_agent", "message": {
            "id": "msg_sub_1", "model": "claude-fg", "usage": usage,
            "content": [{"type": "text", "text": "It is on line 1."}]}}),
        // The Agent tool returns in the main thread, not as a notification.
        json!({"type": "user", "message": {"content": [{"type": "tool_result",
            "tool_use_id": "toolu_agent", "content": "It is on line 1."}]}}),
        json!({"type": "assistant", "message": {"id": "msg_main_2", "model": "claude-fg",
            "usage": usage, "content": [{"type": "text", "text": "Fixed."}]}}),
        json!({"type": "result", "subtype": "success", "total_cost_usd": 0.03,
            "modelUsage": {"claude-fg": {"inputTokens": 30, "outputTokens": 30,
                                         "costUSD": 0.03}}}),
    ];
    for (i, line) in lines.iter().enumerate() {
        recorder.feed_at(&line.to_string(), at(i));
    }
    // All three calls are exported at the result, with the billed cost.
    let exported = run.exporter.get_finished_spans().unwrap();
    let calls = chats(&exported);
    assert_eq!(calls.len(), 3);
    let mut total = 0.0;
    for call in &calls {
        assert_eq!(text(call, "sre.cost.source"), COST_REPORTED);
        total += float(call, "gen_ai.usage.input_cost") + float(call, "gen_ai.usage.output_cost");
    }
    assert!((total - 0.03).abs() < 1e-9, "{total}");
    let sub = calls.iter().find(|s| !is_main(s)).unwrap();
    assert_eq!(text(sub, "trace.name"), "SRE Agent / Explore sub-agent");
    assert_eq!(messages(sub)[0]["content"], "Find the bug");
    recorder.finish_at(None, at(10));
    assert_eq!(chats(&run.spans()).len(), 3);
}

/// One response of the main agent as `--include-partial-messages` prints
/// it, with exact token counts.
fn streamed_call(id: &str, input: u64, output: u64) -> Vec<Value> {
    vec![
        json!({"type": "stream_event", "event": {"type": "message_start", "message": {
            "id": id, "model": "claude-share", "usage": {"input_tokens": input}}}}),
        json!({"type": "assistant", "message": {"id": id, "model": "claude-share",
            "content": [{"type": "text", "text": "ok"}]}}),
        json!({"type": "stream_event", "event": {"type": "message_delta",
            "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": output}}}),
        json!({"type": "stream_event", "event": {"type": "message_stop"}}),
    ]
}

fn costs_after(lines: Vec<Value>) -> Vec<f64> {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    for (i, line) in lines.iter().enumerate() {
        recorder.feed_at(&line.to_string(), at(i));
    }
    recorder.finish_at(None, at(lines.len()));
    chats(&run.spans())
        .iter()
        .map(|s| float(s, "gen_ai.usage.input_cost") + float(s, "gen_ai.usage.output_cost"))
        .collect()
}

#[test]
fn the_calls_of_a_turn_share_exactly_what_was_billed_for_it() {
    // Three calls in the stream, but the bill only counted two of them
    // (Claude Code cancelled the third). The job still adds up to the bill.
    let mut lines = Vec::new();
    for id in ["msg_a", "msg_b", "msg_c"] {
        lines.extend(streamed_call(id, 10, 10));
    }
    lines.push(
        json!({"type": "result", "subtype": "success", "total_cost_usd": 0.012,
        "modelUsage": {"claude-share": {"inputTokens": 20, "outputTokens": 20, "costUSD": 0.012}}}),
    );
    // A second turn is billed on top, and shares only what was added.
    lines.extend(streamed_call("msg_d", 10, 10));
    lines.push(
        json!({"type": "result", "subtype": "success", "total_cost_usd": 0.018,
        "modelUsage": {"claude-share": {"inputTokens": 30, "outputTokens": 30, "costUSD": 0.018}}}),
    );
    let costs = costs_after(lines);
    assert_eq!(costs.len(), 4);
    assert!(
        (costs[..3].iter().sum::<f64>() - 0.012).abs() < 1e-12,
        "{costs:?}"
    );
    assert!((costs[3] - 0.006).abs() < 1e-12, "{costs:?}");

    // When the bill covers far more than the calls that are waiting for it
    // (a background sub-agent is still mid-response), a call is priced at
    // the bill's overall rate instead of swallowing the whole difference.
    let mut lines = streamed_call("msg_e", 10, 10);
    lines.push(
        json!({"type": "result", "subtype": "success", "total_cost_usd": 0.6,
        "modelUsage": {"claude-share": {"inputTokens": 1000, "outputTokens": 1000,
                                        "costUSD": 0.6}}}),
    );
    let costs = costs_after(lines);
    assert!((costs[0] - 0.006).abs() < 1e-12, "{costs:?}");
}

fn replay_codex(stream: &str, capture: bool, failure: Option<&RunFailure>) -> Vec<SpanData> {
    let (conversation, run) = new_conversation(capture, "openai", Some("gpt-5.5-codex"));
    let mut recorder = CodexRecorder::new(conversation);
    let mut last = 0;
    for (i, line) in stream.lines().enumerate() {
        recorder.feed_at(line, at(i));
        last = i;
    }
    recorder.finish_at(failure, at(last + 1));
    run.spans()
}

#[test]
fn codex_stream_becomes_inferred_calls_and_shell_tools() {
    let spans = replay_codex(CODEX, true, None);
    let calls = chats(&spans);
    // The first call speaks and runs a command. Each later command ran
    // after the one before it finished, so each is a call of its own.
    assert_eq!(calls.len(), 5);
    for call in &calls {
        assert_model_call_contract(call, "openai");
        assert_eq!(call.name, "chat gpt-5.5-codex");
        assert_eq!(text(call, "trace.name"), "SRE Agent");
        assert_eq!(
            attr(call, "sre.genai.inferred_call"),
            Some(OtelValue::Bool(true))
        );
        // Codex prices nothing.
        assert!(attr(call, "gen_ai.usage.input_cost").is_none());
        assert_eq!(text(call, "sre.cost.source"), "unknown");
        assert!(attr(call, "gen_ai.response.model").is_none());
    }
    assert_only_model_calls_carry_gen_ai(&spans);
    assert_history_is_resent(&calls);

    // The turn's usage is on its last call, and only there.
    let (last, earlier) = calls.split_last().unwrap();
    assert_eq!(int(last, "gen_ai.usage.input_tokens"), 68738);
    assert_eq!(int(last, "gen_ai.usage.cache_read.input_tokens"), 51072);
    assert_eq!(int(last, "gen_ai.usage.output_tokens"), 149);
    assert_eq!(text(last, "sre.usage.scope"), "turn");
    assert_eq!(int(last, "sre.usage.calls_in_turn"), 5);
    for call in earlier {
        assert_eq!(int(call, "gen_ai.usage.input_tokens"), 0);
        assert_eq!(int(call, "gen_ai.usage.output_tokens"), 0);
    }

    let tools = tools(&spans);
    assert_eq!(tools.len(), 4);
    for tool in &tools {
        assert_eq!(tool.name, "execute_tool shell");
        assert_eq!(tool.span_kind, SpanKind::Internal);
        assert!(text(tool, "tool.call.id").starts_with("item_"));
        assert!(text(tool, "tool.args").contains("/bin/bash"));
        assert!(text(tool, "tool.result").contains("[exit code 0]"));
    }
    // The first completion holds what Codex said and the command it ran.
    let done = completion(calls[0]).unwrap();
    let kinds: Vec<&str> = done["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["text", "tool_use"]);
    let phase = spans.iter().find(|s| s.name == "sre.agent_run").unwrap();
    assert_eq!(int(phase, "sre.agent.model_calls"), 5);
    assert_eq!(int(phase, "sre.agent.input_tokens"), 68738);
}

#[test]
fn a_codex_run_cut_short_still_exports_its_calls() {
    // Everything up to the command that was running at the timeout.
    let cut: String = CODEX.lines().take(6).collect::<Vec<_>>().join("\n");
    let failure = RunFailure::new(
        "CodingToolTimeout",
        "Codex did not finish within 45 minutes",
    );
    let spans = replay_codex(&cut, true, Some(&failure));
    let calls = chats(&spans);
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_model_call_contract(call, "openai");
        assert_eq!(text(call, "gen_ai.conversation.id"), JOB_ID);
    }
    // No `turn.completed` came, so both say that the run failed and that
    // their usage is unknown.
    for call in &calls {
        assert_eq!(text(call, "sre.agent.run_failure"), "CodingToolTimeout");
        assert_eq!(attr(call, "sre.usage.missing"), Some(OtelValue::Bool(true)));
        assert!(!is_error(call));
    }
    let tools = tools(&spans);
    assert_eq!(tools.len(), 2);
    assert_eq!(
        attr(tools[1], "tool.unfinished"),
        Some(OtelValue::Bool(true))
    );
    assert!(is_error(tools[1]));
}

#[test]
fn huge_tool_output_is_cut_before_it_is_exported() {
    let (conversation, run) = new_conversation(true, "anthropic", None);
    let mut recorder = ClaudeRecorder::new(conversation);
    let huge = "x".repeat(3 * 1024 * 1024);
    let lines = [
        json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-never-billed",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "Write",
                         "input": {"file_path": "big.txt", "content": huge}}]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": huge}]}}),
        json!({"type": "assistant", "message": {"id": "msg_2", "model": "claude-never-billed",
            "content": [{"type": "text", "text": huge}]}}),
    ];
    for (i, line) in lines.iter().enumerate() {
        recorder.feed_at(&line.to_string(), at(i));
    }
    recorder.finish_at(None, at(10));
    let spans = run.spans();
    for span in &spans {
        for kv in &span.attributes {
            let len = kv.value.as_str().len();
            assert!(
                len < 300 * 1024,
                "{} on {} is {len} bytes",
                kv.key,
                span.name
            );
        }
    }
    let tool = tools(&spans)[0];
    assert!(text(tool, "tool.result").contains("truncated by traceway-sre-agent"));
    assert_eq!(int(tool, "tool.result.bytes"), huge.len() as i64);
    // The cut history is still the same text turn after turn.
    assert_history_is_resent(&chats(&spans));
}

fn job_meta() -> JobMeta {
    JobMeta {
        job_id: JOB_ID.into(),
        key: "abc123".into(),
        project_id: PROJECT_ID.into(),
        project_name: "Demo".into(),
        tool: "Claude Code".into(),
        model: Some("opus".into()),
    }
}

fn exception_types(span: &SpanData) -> Vec<String> {
    span.events
        .iter()
        .filter(|e| e.name == "exception")
        .map(|e| {
            e.attributes
                .iter()
                .find(|kv| kv.key.as_str() == "exception.type")
                .map(|kv| kv.value.as_str().to_string())
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_job_is_a_task_with_a_span_per_phase_and_per_subprocess() {
    let (pipeline, exporter) = pipeline(true);
    let job = JobScope::start(Some(&pipeline), job_meta(), Vec::new());
    job.run(async {
        super::phase("collect_facts");
        let proc = ProcSpan::start(
            "/usr/bin/traceway",
            &["exceptions".to_string(), "show".to_string()],
            &format!("traceway exceptions show --token {TEST_TOKEN}"),
        );
        proc.finish(&Ok(crate::exec::Output {
            code: 3,
            stdout: String::new(),
            stderr: format!("denied for {TEST_TOKEN}\n"),
            timed_out: false,
        }));
        super::phase("agent_run");
        super::job_attr("sre.agent.status", "fixed");
        super::agent_rejected("CodingToolWrongKey", "the report was for another key");
    })
    .await;
    job.fail(&anyhow::anyhow!("coding tool failed: wrong key"));
    job.phase("cleanup");
    job.finish("failed");
    job.finish("pr"); // only the first end counts

    let spans = exporter.get_finished_spans().unwrap();
    let root = spans.iter().find(|s| s.name == JOB_SPAN).unwrap();
    // CONSUMER is what makes the job a Task in Traceway.
    assert_eq!(root.span_kind, SpanKind::Consumer);
    assert_eq!(root.parent_span_id, SpanId::INVALID);
    assert_eq!(text(root, "sre.job.id"), JOB_ID);
    assert_eq!(text(root, "sre.job.outcome"), "failed");
    assert_eq!(text(root, "sre.agent.status"), "fixed");
    assert_eq!(text(root, "error.type"), "AgentRunFailed");
    assert!(is_error(root));
    // A Task must not look like a model call.
    assert_eq!(gen_ai_keys(root), Vec::<String>::new());

    let root_id = root.span_context.span_id();
    let trace_id = root.span_context.trace_id();
    let phase = |name: &str| spans.iter().find(|s| s.name == name).unwrap();
    for name in ["sre.collect_facts", "sre.agent_run", "sre.cleanup"] {
        let span = phase(name);
        assert_eq!(span.span_kind, SpanKind::Internal);
        assert_eq!(span.parent_span_id, root_id, "{name}");
        assert_eq!(span.span_context.trace_id(), trace_id);
    }
    // The failure is an exception event on the phase it happened in, once.
    assert_eq!(
        exception_types(phase("sre.agent_run")),
        ["CodingToolWrongKey"]
    );
    assert!(is_error(phase("sre.agent_run")));
    assert!(exception_types(root).is_empty());
    assert!(!is_error(phase("sre.collect_facts")));

    // The subprocess is a child of the phase it ran in, without the token.
    let proc = phase("exec traceway exceptions show");
    assert_eq!(
        proc.parent_span_id,
        phase("sre.collect_facts").span_context.span_id()
    );
    assert_eq!(int(proc, "process.exit.code"), 3);
    assert!(is_error(proc));
    assert!(text(proc, "process.command_line").ends_with(REDACTED));
    assert!(text(proc, "sre.process.stderr_tail").contains(REDACTED));
    assert!(!format!("{spans:?}").contains(TEST_TOKEN));
}

#[tokio::test]
async fn an_aborted_job_still_ends_its_spans() {
    let (pipeline, exporter) = pipeline(true);
    let job = JobScope::start(Some(&pipeline), job_meta(), Vec::new());
    let running = job.run(async {
        super::phase("agent_run");
        let _proc = ProcSpan::start("claude", &["-p".to_string()], "claude -p");
        std::future::pending::<()>().await;
    });
    // The daemon is shutting down: the job's future is dropped mid-run.
    let _ = tokio::time::timeout(Duration::from_millis(20), running).await;
    drop(job);

    let spans = exporter.get_finished_spans().unwrap();
    let root = spans.iter().find(|s| s.name == JOB_SPAN).unwrap();
    assert_eq!(text(root, "sre.job.outcome"), "aborted");
    assert!(is_error(root));
    let proc = spans.iter().find(|s| s.name == "exec claude").unwrap();
    assert_eq!(
        attr(proc, "sre.process.aborted"),
        Some(OtelValue::Bool(true))
    );
    assert!(spans.iter().any(|s| s.name == "sre.agent_run"));
}

#[tokio::test]
async fn idle_polls_are_dropped_and_busy_ones_become_tasks() {
    let (pipeline, exporter) = pipeline(true);
    let run_poll = |event: bool| {
        let pipeline = pipeline.clone();
        async move {
            let poll = PollScope::begin(Some(&pipeline));
            poll.run(async {
                let proc = ProcSpan::start(
                    "traceway",
                    &["pages".to_string(), "list".to_string()],
                    "traceway pages list",
                );
                proc.finish(&Ok(crate::exec::Output {
                    code: 0,
                    stdout: "[]".into(),
                    stderr: String::new(),
                    timed_out: false,
                }));
                if event {
                    super::poll_error(
                        "SourcePollFailed",
                        &anyhow::anyhow!("traceway is down"),
                        &[("sre.source", "pages")],
                    );
                }
            })
            .await;
            poll.finish(0);
            poll
        }
    };

    // The first cycle is exported as the first heartbeat.
    run_poll(false).await;
    assert_eq!(exporter.get_finished_spans().unwrap().len(), 2);
    exporter.reset();
    // The idle ones after it are not.
    for _ in 0..3 {
        run_poll(false).await;
    }
    assert!(exporter.get_finished_spans().unwrap().is_empty());

    // One that failed is, with its subprocesses and the error as an Issue.
    let poll = run_poll(true).await;
    let spans = exporter.get_finished_spans().unwrap();
    let root = spans.iter().find(|s| s.name == POLL_SPAN).unwrap();
    assert_eq!(root.span_kind, SpanKind::Consumer);
    assert_eq!(exception_types(root), ["SourcePollFailed"]);
    assert!(is_error(root));
    assert_eq!(text(root, "sre.source"), "pages");
    assert_eq!(int(root, "sre.poll.subprocesses"), 1);
    let child = spans
        .iter()
        .find(|s| s.name == "exec traceway pages list")
        .unwrap();
    assert_eq!(child.parent_span_id, root.span_context.span_id());
    assert_eq!(child.span_context.trace_id(), root.span_context.trace_id());
    assert!(child.start_time >= root.start_time && child.end_time <= root.end_time);

    // A job started by a poll is its own trace and links back to the poll.
    exporter.reset();
    let job = poll
        .spawnable(async { JobScope::start(Some(&pipeline), job_meta(), Vec::new()) })
        .await;
    job.finish("issue");
    let spans = exporter.get_finished_spans().unwrap();
    let job_root = spans.iter().find(|s| s.name == JOB_SPAN).unwrap();
    assert_ne!(
        job_root.span_context.trace_id(),
        root.span_context.trace_id()
    );
    let links: Vec<SpanId> = job_root
        .links
        .iter()
        .map(|link| link.span_context.span_id())
        .collect();
    assert_eq!(links, [root.span_context.span_id()]);
}

#[tokio::test]
async fn panics_and_errors_outside_a_job_become_exceptions() {
    let (pipeline, exporter) = pipeline(true);
    // The process-wide pipeline, as `init` installs it. No other test does.
    assert!(super::PIPELINE.set(pipeline.clone()).is_ok());

    super::report_error(
        "WorkerFailed",
        &anyhow::anyhow!("cannot list Traceway projects"),
    );
    super::worker_exited(4242, None, Some(9), Duration::from_secs(3));
    super::worker_exited(4243, Some(1), None, Duration::from_secs(70));
    // A clean exit is not an error.
    super::worker_exited(4244, Some(0), None, Duration::from_secs(70));
    super::job_interrupted("abc123-20261101000000", "abc123", chrono::Utc::now());
    // A panic that belongs to no job.
    super::record_panic("index out of bounds", "src/daemon.rs:10:5");

    let spans = exporter.get_finished_spans().unwrap();
    let kinds: Vec<String> = spans.iter().flat_map(exception_types).collect();
    assert_eq!(
        kinds,
        [
            "WorkerFailed",
            "WorkerKilled",
            "WorkerExited",
            "JobInterrupted",
            "Panic"
        ]
    );
    for span in &spans {
        assert_eq!(span.name, "sre.error");
        assert!(is_error(span));
        // As an event. `exception.*` attributes on an INTERNAL span would
        // mark it as a browser error span.
        assert!(
            span.attributes
                .iter()
                .all(|kv| !kv.key.as_str().starts_with("exception."))
        );
        let event = span.events.iter().find(|e| e.name == "exception").unwrap();
        let stack = event
            .attributes
            .iter()
            .find(|kv| kv.key.as_str() == "exception.stacktrace")
            .unwrap()
            .value
            .as_str()
            .to_string();
        // `Type: message`, then where: what Traceway groups Issues by.
        assert!(
            stack.starts_with(&format!("{}: ", exception_types(span)[0])),
            "{stack}"
        );
        assert!(stack.contains("\n    at "), "{stack}");
    }
    assert_eq!(int(&spans[1], "sre.worker.signal"), 9);
    assert_eq!(int(&spans[2], "process.exit.code"), 1);
    assert_eq!(text(&spans[3], "sre.job.id"), "abc123-20261101000000");
    exporter.reset();

    // A panic inside a job lands on the phase that was running, and the job
    // is exported as crashed when its task is torn down.
    let job = JobScope::start(Some(&pipeline), job_meta(), Vec::new());
    job.run(async {
        super::phase("publish");
        super::record_panic(
            "called `Option::unwrap()` on a `None` value",
            "src/job.rs:700:9",
        );
    })
    .await;
    drop(job);
    let spans = exporter.get_finished_spans().unwrap();
    let phase = spans.iter().find(|s| s.name == "sre.publish").unwrap();
    assert_eq!(exception_types(phase), ["Panic"]);
    let root = spans.iter().find(|s| s.name == JOB_SPAN).unwrap();
    assert_eq!(text(root, "sre.job.outcome"), "crashed");
    assert_eq!(text(root, "error.type"), "Panic");
    assert!(is_error(root));
    assert!(spans.iter().all(|s| s.name != "sre.error"));
}

#[test]
fn everything_is_a_no_op_without_telemetry() {
    // No pipeline in the context: the scopes are inert and nothing panics.
    let job = JobScope::default();
    assert!(!job.is_recording());
    job.phase("agent_run");
    job.exception("X", "y", Vec::new());
    job.fail(&anyhow::anyhow!("nope"));
    job.finish("failed");
    let poll = PollScope::begin(None);
    assert!(!poll.is_recording());
    poll.event("x", Vec::new());
    poll.finish(1);
    ProcSpan::off().finish(&Err(anyhow::anyhow!("spawn failed")));
}
