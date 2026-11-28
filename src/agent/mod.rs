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

/// What the coding tool hands back. See `plugin/skills/fix/SKILL.md` for
/// what each field should hold.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentReport {
    pub status: String,
    pub key: String,
    pub title: String,
    pub summary: String,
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

    /// A report for a run that never produced one of its own.
    pub fn agent_failed(key: &str, title: &str, reason: &str) -> AgentReport {
        AgentReport {
            status: "not_fixed".into(),
            key: key.into(),
            title: title.into(),
            summary: "The coding agent did not finish its investigation, so no analysis is \
                      available. The detection details below come straight from Traceway."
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
            "status", "key", "title", "summary", "root_cause", "reasoning", "fix_summary",
            "verification", "why_not_fixed", "next_steps", "confidence", "evidence"
        ],
        "properties": {
            "status": {"type": "string", "enum": ["fixed", "not_fixed"]},
            "key": text("The job key, copied exactly"),
            "title": text("One line under 80 characters naming the problem"),
            "summary": text("Two to four sentences: what broke, impact, what was done"),
            "root_cause": text("Full root cause analysis in Markdown"),
            "reasoning": text("How the conclusion was reached, what was ruled out"),
            "fix_summary": text("What changed and why it fixes the cause. Empty when not fixed"),
            "verification": text("What was run and the result. Exact about what was not verified"),
            "why_not_fixed": text("Why no code change was made. Empty when fixed"),
            "next_steps": text("What a human should do next"),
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
    if let Err(err) = std::fs::write(path, text) {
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
    fn failure_report_is_not_fixed() {
        let report = AgentReport::agent_failed("abc", "Something", "timed out after 45 minutes");
        assert!(!report.is_fixed());
        assert!(report.why_not_fixed.contains("timed out"));
        assert_eq!(report.key, "abc");
    }
}
