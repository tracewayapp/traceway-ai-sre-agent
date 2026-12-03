//! Coding tool abstraction. Claude Code and Codex both take a prompt, work
//! in a directory, and hand back the same structured report.

pub mod claude;
pub mod codex;
pub mod prompt;
pub mod skills;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{AgentConfig, ToolKind};

/// Environment variables the coding tool must not inherit. The agent has no
/// business pushing code or writing to Traceway. The daemon does both.
pub const SCRUBBED_ENV: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "TRACEWAY_TOKEN",
    "TRACEWAY_ASSUME_YES",
    // The daemon's own telemetry credentials are in its config file, never
    // in the environment. An operator's exporter variables stay out too.
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
];

#[derive(Debug, Clone)]
pub struct AgentRequest {
    /// Primary worktree. The tool starts here.
    pub cwd: PathBuf,
    /// More directories the tool may read and write: other worktrees and
    /// the job folder (evidence, skills).
    pub extra_dirs: Vec<PathBuf>,
    pub prompt: String,
    /// Folder placed first on PATH. Holds the pinned `traceway` shim.
    pub path_prefix: PathBuf,
    /// Claude Code plugin folder with the skills for this job.
    pub plugin_dir: PathBuf,
    /// Shell commands the user allowed for build and test.
    pub allowed_commands: Vec<String>,
    /// Folder for schema and output files. Outside every worktree.
    pub scratch_dir: PathBuf,
    /// Where to save the raw tool output for later debugging.
    pub log_path: PathBuf,
    /// Folders a sandboxed tool needs write access to beyond the above.
    pub sandbox_writable: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EvidenceRef {
    pub caption: String,
    pub file: String,
}

/// What the coding tool hands back. See `plugin/skills/report/SKILL.md` for
/// what each field should hold, and `report::render` for where it lands.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentReport {
    pub status: String,
    pub key: String,
    pub title: String,
    /// What the error is, who it hit and how. The first thing a reader sees.
    pub impact: String,
    pub root_cause: String,
    pub reasoning: String,
    pub fix_summary: String,
    pub verification: String,
    pub why_not_fixed: String,
    pub next_steps: String,
    pub confidence: String,
    pub evidence: Vec<EvidenceRef>,
}

impl AgentReport {
    pub fn is_fixed(&self) -> bool {
        self.status.trim().eq_ignore_ascii_case("fixed")
    }

    /// Remove the telemetry token from every field, in case the tool read
    /// the config file and quoted it.
    pub fn redact(&mut self) {
        for field in [
            &mut self.title,
            &mut self.impact,
            &mut self.root_cause,
            &mut self.reasoning,
            &mut self.fix_summary,
            &mut self.verification,
            &mut self.why_not_fixed,
            &mut self.next_steps,
        ] {
            if let std::borrow::Cow::Owned(clean) = crate::telemetry::redact(field) {
                *field = clean;
            }
        }
        for item in &mut self.evidence {
            if let std::borrow::Cow::Owned(clean) = crate::telemetry::redact(&item.caption) {
                item.caption = clean;
            }
        }
    }

    /// A report for a run that never produced one of its own.
    pub fn agent_failed(key: &str, title: &str, reason: &str) -> AgentReport {
        AgentReport {
            status: "not_fixed".into(),
            key: key.into(),
            title: title.into(),
            impact: "Not assessed. The coding agent did not finish its investigation, so no \
                     analysis is available. What Traceway recorded about the alert is under \
                     \"How Traceway detected it\" below."
                .into(),
            why_not_fixed: format!("The coding agent run failed:\n\n{reason}"),
            next_steps: "Investigate manually, starting from the Traceway links below. If the \
                         failure was a timeout or a budget limit, consider raising \
                         `agent.timeout_minutes` or `agent.max_budget_usd`."
                .into(),
            confidence: "low".into(),
            ..Default::default()
        }
    }
}

/// Why a coding tool run produced no usable report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Ran into `agent.timeout_minutes`.
    Timeout,
    /// Exited without a result, usually non-zero.
    Crashed,
    /// Stopped itself: an API error, the turn limit, a refusal.
    StoppedEarly,
    /// Stopped by `agent.max_budget_usd`.
    BudgetExceeded,
    /// Finished, but the report is missing or does not parse.
    BadReport,
}

impl FailureKind {
    /// The name the failure is filed under in telemetry.
    pub fn exception_type(&self) -> &'static str {
        match self {
            FailureKind::Timeout => "CodingToolTimeout",
            FailureKind::Crashed => "CodingToolCrashed",
            FailureKind::StoppedEarly => "CodingToolStoppedEarly",
            FailureKind::BudgetExceeded => "CodingToolBudgetExceeded",
            FailureKind::BadReport => "CodingToolBadReport",
        }
    }
}

/// A failed run, as the error inside the `anyhow::Error` that `run`
/// returns. It prints as its message alone, so reports read as before.
#[derive(Debug, Clone)]
pub struct AgentFailure {
    pub kind: FailureKind,
    pub message: String,
    pub stderr_tail: String,
    pub exit_code: Option<i32>,
}

impl AgentFailure {
    /// The failure as the error `CodingAgent::run` returns.
    pub fn error(
        kind: FailureKind,
        message: impl Into<String>,
        out: &crate::exec::Output,
    ) -> anyhow::Error {
        // The message ends up in log lines, the state file and reports. The
        // tool can read files, so its output may quote the telemetry token.
        AgentFailure {
            kind,
            message: crate::telemetry::redact(&message.into()).into_owned(),
            stderr_tail: crate::telemetry::redact(crate::exec::tail(out.stderr.trim(), 2000))
                .into_owned(),
            exit_code: (!out.timed_out).then_some(out.code),
        }
        .into()
    }
}

impl std::fmt::Display for AgentFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentFailure {}

#[derive(Debug, Clone)]
pub struct AgentRun {
    pub report: AgentReport,
    pub cost_usd: Option<f64>,
    pub turns: Option<u64>,
    pub session_id: Option<String>,
    /// Shell commands the permission allowlist refused, when the tool
    /// reports them. Useful for tuning `allowed_commands`.
    pub denied_commands: Vec<String>,
}

#[async_trait]
pub trait CodingAgent: Send + Sync {
    async fn version(&self) -> Result<String>;

    /// One tiny real request with the configured model and effort, to prove
    /// the tool is logged in and the settings are accepted.
    async fn smoke_test(&self) -> Result<String>;

    async fn run(&self, request: &AgentRequest) -> Result<AgentRun>;
}

pub fn build(cfg: &AgentConfig) -> Arc<dyn CodingAgent> {
    match cfg.tool {
        ToolKind::ClaudeCode => Arc::new(claude::ClaudeCode::new(cfg)),
        ToolKind::Codex => Arc::new(codex::Codex::new(cfg)),
    }
}

pub fn timeout(cfg: &AgentConfig) -> Duration {
    Duration::from_secs(cfg.timeout_minutes * 60)
}

/// JSON Schema for the final report. Strict (every property required, no
/// extras) because Codex structured output demands it.
pub fn report_schema() -> Value {
    let text = |desc: &str| json!({"type": "string", "description": desc});
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "status", "key", "title", "impact", "root_cause", "fix_summary", "verification",
            "why_not_fixed", "next_steps", "reasoning", "confidence", "evidence"
        ],
        "properties": {
            "status": {"type": "string", "enum": ["fixed", "not_fixed"]},
            "key": text("The job key, copied exactly"),
            "title": text("One line under 80 characters naming the problem a user would recognise"),
            "impact": text(
                "Shown first. Two to four plain sentences: what the error is, who it hit and \
                 how, with numbers, since when. No cause, no fix, no file paths"
            ),
            "root_cause": text(
                "Shown second. A quick rundown of the cause in 60 to 150 words: the trigger, the \
                 faulty code as path:line, and why it started. Detail goes in reasoning"
            ),
            "fix_summary": text(
                "Shown third. When fixed: what changed and why it removes the cause. When not \
                 fixed: the fix you propose, where it has to be made and by whom"
            ),
            "verification": text(
                "The verdict in one sentence, then what was run and the result. Exact about \
                 what was not verified"
            ),
            "why_not_fixed": text("Why no code change was made, in one to three sentences. Empty when fixed"),
            "next_steps": text("Follow-ups for a human: checks after merging, or steps beyond the proposed fix"),
            "reasoning": text(
                "The long form, shown collapsed: what was checked, what was ruled out, what is \
                 still uncertain"
            ),
            "confidence": {"type": "string", "enum": ["high", "medium", "low"]},
            "evidence": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["caption", "file"],
                    "properties": {
                        "caption": text("One line saying what this file proves"),
                        "file": text("File name inside the evidence folder")
                    }
                }
            }
        }
    })
}

/// Decode a report from tool output. Accepts a JSON value, or text that
/// holds one JSON object, possibly inside a Markdown code fence.
pub fn parse_report(value: &Value) -> Result<AgentReport> {
    let object = match value {
        Value::Object(_) => value.clone(),
        Value::String(text) => extract_json_object(text)
            .context("the coding tool's final message holds no JSON report")?,
        _ => bail!("the coding tool returned no report"),
    };
    let report: AgentReport =
        serde_json::from_value(object).context("the report does not match the expected shape")?;
    if report.status.trim().is_empty() {
        bail!("the report has no status");
    }
    Ok(report)
}

fn extract_json_object(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
        return Some(value);
    }
    // Fall back to the outermost braces, which covers fenced or prefixed JSON.
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    match serde_json::from_str::<Value>(&trimmed[start..=end]) {
        Ok(value @ Value::Object(_)) => Some(value),
        _ => None,
    }
}

/// Write the raw tool output where a human can find it after the job dir
/// is gone. Failing to write a log must never fail the job.
pub fn save_log(path: &std::path::Path, command: &str, stdout: &str, stderr: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = format!("$ {command}\n\n--- stdout ---\n{stdout}\n\n--- stderr ---\n{stderr}\n");
    // The tool can read files, the config with the telemetry token included.
    let text = crate::telemetry::redact(&text);
    if let Err(err) = std::fs::write(path, text.as_bytes()) {
        tracing::warn!("could not write agent log {}: {err}", path.display());
    }
}

/// PATH with `prefix` in front.
pub fn path_with_prefix(prefix: &std::path::Path) -> std::ffi::OsString {
    let mut parts = vec![prefix.to_path_buf()];
    if let Some(current) = std::env::var_os("PATH") {
        parts.extend(std::env::split_paths(&current));
    }
    std::env::join_paths(parts).unwrap_or_else(|_| prefix.as_os_str().to_os_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_requires_every_property() {
        let schema = report_schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(required.len(), props.len());
        for name in required {
            assert!(props.contains_key(name), "{name} missing from properties");
        }
        assert_eq!(schema["additionalProperties"], json!(false));
    }

    #[test]
    fn parses_object_and_fenced_text() {
        let object = json!({"status": "fixed", "key": "abc", "title": "T",
            "evidence": [{"caption": "c", "file": "01.txt"}]});
        let report = parse_report(&object).unwrap();
        assert!(report.is_fixed());
        assert_eq!(report.evidence[0].file, "01.txt");

        let fenced = Value::String(
            "Here is the report:\n```json\n{\"status\":\"not_fixed\",\"key\":\"abc\"}\n```".into(),
        );
        let report = parse_report(&fenced).unwrap();
        assert!(!report.is_fixed());
        assert_eq!(report.key, "abc");
    }

    #[test]
    fn rejects_missing_report() {
        assert!(parse_report(&Value::Null).is_err());
        assert!(parse_report(&Value::String("I could not do it".into())).is_err());
        assert!(parse_report(&json!({"key": "abc"})).is_err());
    }

    #[test]
    fn a_failure_prints_as_its_message_and_keeps_its_kind() {
        let out = crate::exec::Output {
            code: 1,
            stdout: String::new(),
            stderr: "boom\n".into(),
            timed_out: false,
        };
        let err = AgentFailure::error(FailureKind::Crashed, "Claude Code exited with 1", &out);
        assert_eq!(format!("{err:#}"), "Claude Code exited with 1");
        let failure = err.downcast_ref::<AgentFailure>().unwrap();
        assert_eq!(failure.kind.exception_type(), "CodingToolCrashed");
        assert_eq!(failure.stderr_tail, "boom");
        assert_eq!(failure.exit_code, Some(1));
    }

    #[test]
    fn failure_report_is_not_fixed() {
        let report = AgentReport::agent_failed("abc", "Something", "timed out after 45 minutes");
        assert!(!report.is_fixed());
        assert!(report.why_not_fixed.contains("timed out"));
        assert_eq!(report.key, "abc");
    }
}
