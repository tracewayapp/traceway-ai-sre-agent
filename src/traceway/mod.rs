//! Client for the installed `traceway` (read) and `traceway-write` CLIs.
//! Nothing here talks HTTP. Logins, tokens and refresh stay inside the CLIs.

pub mod models;
pub mod sources;

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::exec::{Cmd, head};
use models::*;

/// The first CLI release with `oncall`, `schedules` and `notification-history`.
pub const MIN_ALERTING_VERSION: &str = "2.0.11";

/// A failed CLI call, decoded from the JSON error envelope on stderr.
#[derive(Debug, Clone)]
pub struct TwError {
    pub exit_code: i32,
    pub error: String,
    pub message: String,
    pub hint: String,
    pub command: String,
}

impl TwError {
    /// Exit code 4: not logged in, expired, or forbidden.
    pub fn is_auth(&self) -> bool {
        self.exit_code == 4
    }

    /// The page was already acknowledged or resolved by someone else.
    pub fn is_page_conflict(&self) -> bool {
        let m = self.message.to_lowercase();
        m.contains("not open")
            || m.contains("already resolved")
            || m.contains("already acknowledged")
    }

    /// The installed CLI does not know this command.
    pub fn is_unknown_command(&self) -> bool {
        let m = self.message.to_lowercase();
        self.exit_code == 2
            && (self.error == "unknown_command"
                || m.contains("unknown command")
                || m.contains("unknown flag"))
    }
}

impl fmt::Display for TwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` failed (exit {}, {}): {}",
            self.command, self.exit_code, self.error, self.message
        )?;
        if !self.hint.is_empty() {
            write!(f, " [hint: {}]", self.hint)?;
        }
        Ok(())
    }
}

impl std::error::Error for TwError {}

#[derive(Debug, Clone)]
pub struct Traceway {
    pub bin: String,
    pub write_bin: String,
    pub profile: String,
    pub write_profile: Option<String>,
}

enum Edition {
    Read,
    Write,
}

impl Traceway {
    pub fn new(cfg: &crate::config::TracewayConfig) -> Self {
        Traceway {
            bin: cfg.binary.clone(),
            write_bin: cfg.write_binary.clone(),
            profile: cfg.profile.clone(),
            write_profile: cfg.write_profile.clone(),
        }
    }

    async fn call(
        &self,
        edition: Edition,
        project: Option<&str>,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<Value> {
        let (bin, profile) = match edition {
            Edition::Read => (&self.bin, Some(self.profile.as_str())),
            Edition::Write => (&self.write_bin, self.write_profile.as_deref()),
        };
        let mut cmd = Cmd::new(bin).args(args).timeout(Duration::from_secs(90));
        if let Some(profile) = profile {
            cmd = cmd.args(["--profile", profile]);
        }
        if let Some(project) = project {
            cmd = cmd.args(["--project", project]);
        }
        cmd = cmd.args(["-o", "json"]);
        if matches!(edition, Edition::Write) {
            cmd = cmd.arg("--yes");
        }
        if let Some(data) = stdin {
            cmd = cmd.stdin(data);
        }
        let display = format!("{bin} {}", args.join(" "));
        let out = cmd.run().await?;
        if out.timed_out {
            return Err(TwError {
                exit_code: 3,
                error: "timeout".into(),
                message: "the CLI did not answer within 90 seconds".into(),
                hint: String::new(),
                command: display,
            }
            .into());
        }
        if out.code != 0 {
            return Err(parse_error(&display, out.code, &out.stderr, &out.stdout).into());
        }
        let text = out.stdout.trim();
        if text.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(text)
            .with_context(|| format!("`{display}` printed invalid JSON: {}", head(text, 300)))
    }

    async fn read<T: DeserializeOwned>(&self, project: Option<&str>, args: &[&str]) -> Result<T> {
        let value = self.call(Edition::Read, project, args, None).await?;
        serde_json::from_value(value).with_context(|| {
            format!(
                "unexpected JSON shape from `{} {}`",
                self.bin,
                args.join(" ")
            )
        })
    }

    pub async fn version(&self) -> Result<String> {
        cli_version(&self.bin).await
    }

    pub async fn write_version(&self) -> Result<String> {
        cli_version(&self.write_bin).await
    }

    pub async fn profiles(&self) -> Result<ProfileList> {
        // `profiles list` reads local files only and takes no profile.
        let out = Cmd::new(&self.bin)
            .args(["profiles", "list", "-o", "json"])
            .run_ok()
            .await?;
        serde_json::from_str(out.stdout.trim()).context("unexpected JSON from `profiles list`")
    }

    pub async fn write_profiles(&self) -> Result<ProfileList> {
        let out = Cmd::new(&self.write_bin)
            .args(["profiles", "list", "-o", "json"])
            .run_ok()
            .await?;
        serde_json::from_str(out.stdout.trim()).context("unexpected JSON from `profiles list`")
    }

    pub async fn projects(&self) -> Result<Vec<Project>> {
        self.read(None, &["projects", "list"]).await
    }

    /// Proves the write login works without changing anything. `projects
    /// list` is a read, so the `--yes` the write edition adds has no effect.
    pub async fn write_projects(&self) -> Result<Vec<Project>> {
        let value = self
            .call(Edition::Write, None, &["projects", "list"], None)
            .await?;
        serde_json::from_value(value).context("unexpected JSON from `projects list`")
    }

    /// All pages of a project in the given status, newest first.
    pub async fn pages_list(&self, project: &str, status: &str) -> Result<Vec<Page>> {
        let mut pages = Vec::new();
        for page_no in 1..=5u32 {
            let n = page_no.to_string();
            let chunk: Paginated<Page> = self
                .read(
                    Some(project),
                    &[
                        "pages",
                        "list",
                        "--status",
                        status,
                        "--page-size",
                        "100",
                        "--page",
                        &n,
                    ],
                )
                .await?;
            let done = chunk.data.is_empty() || page_no >= chunk.pagination.total_pages;
            pages.extend(chunk.data);
            if done {
                break;
            }
        }
        Ok(pages)
    }

    pub async fn page_show(&self, project: &str, id: i64) -> Result<PageDetail> {
        self.read(Some(project), &["pages", "show", &id.to_string()])
            .await
    }

    /// Acknowledge an open page so it stops escalating.
    pub async fn page_ack(&self, project: &str, id: i64) -> Result<()> {
        self.call(
            Edition::Write,
            Some(project),
            &["pages", "ack", &id.to_string()],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn exception_show(&self, project: &str, hash: &str) -> Result<ExceptionDetail> {
        self.read(
            Some(project),
            &["exceptions", "show", hash, "--page-size", "100"],
        )
        .await
    }

    /// Hourly counts for one issue over the last day, when the list has it.
    pub async fn exception_trend(&self, project: &str, hash: &str) -> Result<Vec<TrendPoint>> {
        let list: Paginated<ExceptionGroup> = self
            .read(
                Some(project),
                &[
                    "exceptions",
                    "list",
                    "--since",
                    "24h",
                    "--page-size",
                    "100",
                    "--order-by",
                    "lastSeen",
                    "--include-archived",
                ],
            )
            .await?;
        Ok(list
            .data
            .into_iter()
            .find(|g| g.exception_hash == hash)
            .map(|g| g.hourly_trend)
            .unwrap_or_default())
    }

    /// Alert rule firings since `from`. Needs CLI 2.0.11 or newer.
    pub async fn alert_history(
        &self,
        project: &str,
        from: DateTime<Utc>,
    ) -> Result<Vec<HistoryEntry>> {
        let mut entries = Vec::new();
        for page_no in 1..=5u32 {
            let body = serde_json::json!({
                "pagination": {"page": page_no, "pageSize": 100},
                "fromDate": from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            });
            let value = self
                .call(
                    Edition::Read,
                    Some(project),
                    &["notification-history", "list", "--file", "-"],
                    Some(body.to_string()),
                )
                .await?;
            let chunk: Paginated<HistoryEntry> = serde_json::from_value(value)
                .context("unexpected JSON from `notification-history list`")?;
            let done = chunk.data.is_empty() || page_no >= chunk.pagination.total_pages;
            entries.extend(chunk.data);
            if done {
                break;
            }
        }
        Ok(entries)
    }

    /// Who is on call right now for the project's team. Needs CLI 2.0.11+.
    pub async fn oncall_current(&self, project: &str) -> Result<OncallCurrent> {
        self.read(Some(project), &["oncall", "current"]).await
    }
}

async fn cli_version(bin: &str) -> Result<String> {
    let out = Cmd::new(bin)
        .args(["version", "-o", "json"])
        .timeout(Duration::from_secs(20))
        .run_ok()
        .await?;
    if let Ok(value) = serde_json::from_str::<Value>(out.stdout.trim())
        && let Some(v) = value.get("version").and_then(Value::as_str)
    {
        return Ok(v.trim_start_matches('v').to_string());
    }
    out.stdout
        .split_whitespace()
        .last()
        .map(|v| v.trim_start_matches('v').to_string())
        .context("could not read the CLI version")
}

/// True when `version` is at least `minimum`. Unparseable versions (dev
/// builds) are assumed to be new enough.
pub fn version_at_least(version: &str, minimum: &str) -> bool {
    match (
        semver::Version::parse(version.trim()),
        semver::Version::parse(minimum),
    ) {
        (Ok(v), Ok(min)) => v >= min,
        _ => true,
    }
}

fn parse_error(command: &str, code: i32, stderr: &str, stdout: &str) -> TwError {
    for line in stderr.lines().rev().chain(stdout.lines().rev()) {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && let Some(error) = value.get("error").and_then(Value::as_str)
        {
            let text = |k: &str| {
                value
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            return TwError {
                exit_code: code,
                error: error.to_string(),
                message: text("message"),
                hint: text("hint"),
                command: command.to_string(),
            };
        }
    }
    let raw = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    if code == 2 && raw.trim().is_empty() {
        // Older CLI builds exit 2 without a word on a command they lack.
        return TwError {
            exit_code: code,
            error: "unknown_command".into(),
            message: "the installed CLI does not have this command. It is probably too old".into(),
            hint: "curl -fsSL https://cli.tracewayapp.com/install.sh | sh".into(),
            command: command.to_string(),
        };
    }
    TwError {
        exit_code: code,
        error: "cli_error".into(),
        message: head(raw.trim(), 500).to_string(),
        hint: String::new(),
        command: command.to_string(),
    }
}

/// Find the `TwError` inside an anyhow chain, if the failure came from the CLI.
pub fn as_tw_error(err: &anyhow::Error) -> Option<&TwError> {
    err.chain().find_map(|e| e.downcast_ref::<TwError>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_error_envelope() {
        let stderr = r#"{"error":"forbidden","message":"Agent write access is turned off for this organization.","exit_code":4}"#;
        let err = parse_error("traceway-write pages ack 3", 4, stderr, "");
        assert!(err.is_auth());
        assert_eq!(err.error, "forbidden");
        assert!(err.message.contains("turned off"));
    }

    #[test]
    fn detects_page_conflict() {
        let stderr = r#"{"error":"api_error","message":"{\"error\":\"Page is not open\",\"status\":\"acknowledged\"}","exit_code":1}"#;
        let err = parse_error("traceway-write pages ack 3", 1, stderr, "");
        assert!(err.is_page_conflict());
        assert!(!err.is_auth());
    }

    #[test]
    fn falls_back_to_raw_text() {
        let err = parse_error(
            "traceway oncall current",
            2,
            "Error: unknown command \"oncall\"",
            "",
        );
        assert_eq!(err.error, "cli_error");
        assert!(err.is_unknown_command());
    }

    #[test]
    fn silent_exit_two_means_the_cli_is_too_old() {
        let err = parse_error("traceway notification-history list", 2, "", "");
        assert!(err.is_unknown_command());
        assert!(err.to_string().contains("too old"));
    }

    #[test]
    fn compares_versions() {
        assert!(version_at_least("2.0.11", MIN_ALERTING_VERSION));
        assert!(version_at_least("2.1.0", MIN_ALERTING_VERSION));
        assert!(!version_at_least("2.0.9", MIN_ALERTING_VERSION));
        assert!(version_at_least("dev", MIN_ALERTING_VERSION));
    }
}
