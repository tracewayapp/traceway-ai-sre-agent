//! OpenAI Codex CLI in non-interactive (`codex exec`) mode.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::Value;

use super::{
    AgentFailure, AgentRequest, AgentRun, CodingAgent, FailureKind, SCRUBBED_ENV, parse_report,
    path_with_prefix, report_schema, save_log, timeout,
};
use crate::config::{AgentConfig, PermissionMode};
use crate::exec::{Cmd, tail};

pub struct Codex {
    cfg: AgentConfig,
}

impl Codex {
    pub fn new(cfg: &AgentConfig) -> Self {
        Codex { cfg: cfg.clone() }
    }

    fn base(&self) -> Cmd {
        let mut cmd = Cmd::new(self.cfg.binary()).arg("exec");
        if let Some(model) = &self.cfg.model {
            cmd = cmd.args(["-m", model]);
        }
        if let Some(effort) = &self.cfg.effort {
            // The value is parsed as TOML, so the string needs its quotes.
            cmd = cmd.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
        }
        cmd.args(["--skip-git-repo-check", "--color", "never"])
    }
}

#[async_trait]
impl CodingAgent for Codex {
    async fn version(&self) -> Result<String> {
        let out = Cmd::new(self.cfg.binary())
            .arg("--version")
            .timeout(Duration::from_secs(30))
            .run_ok()
            .await?;
        // Prints `codex-cli 0.170.0`. Keep the number.
        Ok(out
            .stdout
            .split_whitespace()
            .last()
            .unwrap_or_default()
            .to_string())
    }

    async fn smoke_test(&self) -> Result<String> {
        let last = std::env::temp_dir().join(format!(
            "traceway-sre-codex-smoke-{}.txt",
            std::process::id()
        ));
        let out = self
            .base()
            .args(["-s", "read-only", "--ephemeral"])
            .arg("-o")
            .arg(&last)
            .stdin("Reply with the single word: ok")
            .timeout(Duration::from_secs(180))
            .run()
            .await?;
        let answer = std::fs::read_to_string(&last).unwrap_or_default();
        let _ = std::fs::remove_file(&last);
        if out.timed_out {
            bail!("no answer within 3 minutes");
        }
        if out.code != 0 || answer.trim().is_empty() {
            bail!("exit {}: {}", out.code, tail(out.stderr.trim(), 400));
        }
        Ok(format!(
            "answered \"{}\"",
            crate::exec::head(answer.trim(), 40)
        ))
    }

    async fn run(&self, request: &AgentRequest) -> Result<AgentRun> {
        std::fs::create_dir_all(&request.scratch_dir)?;
        let schema_path = request.scratch_dir.join("report-schema.json");
        let last_path = request.scratch_dir.join("codex-last-message.json");
        std::fs::write(&schema_path, report_schema().to_string())?;
        let _ = std::fs::remove_file(&last_path);

        let mut cmd = self.base();
        match self.cfg.permission_mode {
            PermissionMode::Restricted => {
                // The sandbox confines writes to the worktrees and the job
                // folder. Network stays on because the traceway CLI needs it.
                cmd = cmd.args([
                    "-s",
                    "workspace-write",
                    "-c",
                    "sandbox_workspace_write.network_access=true",
                ]);
            }
            PermissionMode::Bypass => {
                cmd = cmd.arg("--dangerously-bypass-approvals-and-sandbox");
            }
        }
        cmd = cmd
            .arg("--output-schema")
            .arg(&schema_path)
            .arg("-o")
            .arg(&last_path)
            .arg("-C")
            .arg(&request.cwd);
        for dir in request.extra_dirs.iter().chain(&request.sandbox_writable) {
            cmd = cmd.arg("--add-dir").arg(dir);
        }
        // With telemetry on, Codex prints its events as JSON lines and the
        // recorder turns them into spans. The report still comes from `-o`.
        let recorder = crate::telemetry::codex_recorder(&request.prompt);
        if let Some(recorder) = &recorder {
            cmd = cmd.arg("--json").on_stdout_line(recorder.sink());
        }
        cmd = cmd.args(&self.cfg.extra_args);
        cmd = cmd
            .cwd(&request.cwd)
            .env("PATH", path_with_prefix(&request.path_prefix))
            .stdin(request.prompt.clone())
            .timeout(timeout(&self.cfg))
            .own_group();
        for key in SCRUBBED_ENV {
            cmd = cmd.env_remove(key);
        }

        let display = cmd.display();
        let result = match cmd.run().await {
            Ok(out) => {
                save_log(&request.log_path, &display, &out.stdout, &out.stderr);
                self.read_result(&out, &last_path)
            }
            Err(err) => Err(err),
        };
        // A run that timed out or crashed is still exported, with the reason.
        if let Some(recorder) = &recorder {
            recorder.finish(result.as_ref().err().map(crate::telemetry::run_failure));
        }
        result
    }
}

impl Codex {
    /// Turn the finished process into a report, or into the reason there is
    /// none.
    fn read_result(
        &self,
        out: &crate::exec::Output,
        last_path: &std::path::Path,
    ) -> Result<AgentRun> {
        if out.timed_out {
            return Err(AgentFailure::error(
                FailureKind::Timeout,
                format!(
                    "Codex did not finish within {} minutes",
                    self.cfg.timeout_minutes
                ),
                out,
            ));
        }
        let last = std::fs::read_to_string(last_path).unwrap_or_default();
        if out.code != 0 && last.trim().is_empty() {
            return Err(AgentFailure::error(
                FailureKind::Crashed,
                format!(
                    "Codex exited with {}: {}",
                    out.code,
                    tail(out.stderr.trim(), 600)
                ),
                out,
            ));
        }
        let report = parse_report(&Value::String(last))
            .context("Codex finished without a usable report")
            .map_err(|err| AgentFailure::error(FailureKind::BadReport, format!("{err:#}"), out))?;
        Ok(AgentRun {
            report,
            cost_usd: None,
            turns: None,
            session_id: None,
            denied_commands: Vec::new(),
        })
    }
}
