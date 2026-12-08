//! YAML configuration: schema, defaults and validation.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub agent: AgentConfig,
    pub traceway: TracewayConfig,
    #[serde(default)]
    pub forge: ForgeConfig,
    pub projects: Vec<ProjectConfig>,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// How alerts are grouped into incidents and tied to the ones that exist.
    #[serde(default)]
    pub incidents: IncidentsConfig,
    /// What is hidden before anything is published. See `redact`.
    #[serde(default)]
    pub redact: crate::redact::RedactConfig,
    /// Where the agent sends its own traces and logs. Off when absent.
    #[serde(default)]
    pub telemetry: Option<crate::telemetry::TelemetryConfig>,
    /// Commands run on what the coding tool does. See `observe`.
    #[serde(default)]
    pub hooks: Vec<crate::observe::HookConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ToolKind {
    #[serde(rename = "claude-code", alias = "claude")]
    ClaudeCode,
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "opencode")]
    OpenCode,
}

impl ToolKind {
    pub fn label(&self) -> &'static str {
        match self {
            ToolKind::ClaudeCode => "Claude Code",
            ToolKind::Codex => "Codex",
            ToolKind::OpenCode => "OpenCode",
        }
    }

    /// The name the transcript and the config use.
    pub fn id(&self) -> &'static str {
        match self {
            ToolKind::ClaudeCode => "claude-code",
            ToolKind::Codex => "codex",
            ToolKind::OpenCode => "opencode",
        }
    }

    pub fn default_binary(&self) -> &'static str {
        match self {
            ToolKind::ClaudeCode => "claude",
            ToolKind::Codex => "codex",
            ToolKind::OpenCode => "opencode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Allowlisted tools only. The daemon does all git and forge work.
    #[default]
    Restricted,
    /// The coding tool may run anything.
    Bypass,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub tool: ToolKind,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default = "default_timeout_minutes")]
    pub timeout_minutes: u64,
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    /// Extra tool rules for Claude Code, for example `Bash(make *)`.
    #[serde(default)]
    pub extra_allowed_tools: Vec<String>,
    /// Extra raw arguments appended to the coding tool command line.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Codex only: `false` leaves out `--output-schema` and puts the answer's
    /// JSON schema in the prompt instead. Some providers reached through a
    /// custom model provider constrain every response to the schema, so the
    /// model can never call a tool; this keeps their tools working.
    #[serde(default = "default_true")]
    pub structured_output: bool,
    /// Override the binary name or path.
    #[serde(default)]
    pub binary: Option<String>,
}

impl AgentConfig {
    pub fn binary(&self) -> String {
        self.binary
            .clone()
            .unwrap_or_else(|| self.tool.default_binary().to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Pages,
    AlertHistory,
    /// Started by hand with the `trigger` command. Not valid in the config.
    Manual,
}

impl SourceKind {
    pub fn label(&self) -> &'static str {
        match self {
            SourceKind::Pages => "on-call page",
            SourceKind::AlertHistory => "alert rule notification",
            SourceKind::Manual => "manual trigger",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AckMode {
    /// Acknowledge only once a fix PR exists.
    #[default]
    OnPr,
    /// Acknowledge as soon as the agent starts working.
    OnPickup,
    /// Acknowledge once a PR or an issue exists.
    OnAnyOutcome,
    Never,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracewayConfig {
    pub server_url: String,
    pub profile: String,
    #[serde(default)]
    pub write_profile: Option<String>,
    #[serde(default = "default_sources")]
    pub sources: Vec<SourceKind>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: u64,
    /// Only handle these rule types, from either source. Left out or empty,
    /// every rule type is handled.
    #[serde(default)]
    pub rule_types: Vec<String>,
    /// Only handle pages delivered to this organization member. Accepts an
    /// email, a display name, or a numeric user id.
    #[serde(default)]
    pub only_paged_user: Option<String>,
    #[serde(default)]
    pub acknowledge: AckMode,
    /// Folder holding the Traceway read skill (the one with SKILL.md).
    #[serde(default)]
    pub skills_dir: Option<String>,
    /// How far back the alert history source looks.
    #[serde(default = "default_lookback")]
    pub alert_history_lookback_minutes: u64,
    #[serde(default = "default_traceway_bin")]
    pub binary: String,
    #[serde(default = "default_traceway_write_bin")]
    pub write_binary: String,
}

impl TracewayConfig {
    pub fn server_url(&self) -> &str {
        self.server_url.trim_end_matches('/')
    }

    pub fn ack_enabled(&self) -> bool {
        self.acknowledge != AckMode::Never && self.sources.contains(&SourceKind::Pages)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ForgeKind {
    #[default]
    Github,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceImages {
    /// Push images to a dedicated branch and embed them.
    #[default]
    AssetsBranch,
    /// Mention image files by name only.
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceMode {
    /// List what was captured, one line each. The files themselves stay on
    /// this machine, next to the job logs.
    #[default]
    Summary,
    /// Paste each file into the body, after redaction.
    Inline,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeConfig {
    #[serde(default)]
    pub kind: ForgeKind,
    #[serde(default = "default_true")]
    pub draft_prs: bool,
    #[serde(default = "default_labels")]
    pub labels: Vec<String>,
    #[serde(default)]
    pub reviewers: Vec<String>,
    #[serde(default = "default_branch_prefix")]
    pub branch_prefix: String,
    #[serde(default)]
    pub evidence: EvidenceMode,
    #[serde(default)]
    pub evidence_images: EvidenceImages,
    #[serde(default = "default_assets_branch")]
    pub assets_branch: String,
    #[serde(default = "default_gh_bin")]
    pub binary: String,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        ForgeConfig {
            kind: ForgeKind::Github,
            draft_prs: true,
            labels: default_labels(),
            reviewers: Vec::new(),
            branch_prefix: default_branch_prefix(),
            evidence: EvidenceMode::Summary,
            evidence_images: EvidenceImages::AssetsBranch,
            assets_branch: default_assets_branch(),
            binary: default_gh_bin(),
        }
    }
}

/// How alerts become incidents. See `incident`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentsConfig {
    /// Alerts of one project that fire within this many seconds of each
    /// other are investigated together, as one incident. The agent waits
    /// this long after the last one before it starts.
    #[serde(default = "default_group_window")]
    pub group_window_seconds: u64,
    /// The longest a group waits for more alerts before it starts anyway.
    #[serde(default = "default_group_max_wait")]
    pub group_max_wait_seconds: u64,
    /// An alert for a key of an open incident, within this many hours of the
    /// incident's last alert, is added to it without a run of the coding
    /// tool. Later than that, the coding tool checks whether it still is the
    /// same problem.
    #[serde(default = "default_refire_window")]
    pub refire_window_hours: u64,
    /// Alerts added to an incident are reported in one comment at most this
    /// often.
    #[serde(default = "default_comment_interval")]
    pub comment_interval_hours: u64,
    /// The coding tool is shown open incidents, and those closed in the last
    /// this many days.
    #[serde(default = "default_history_days")]
    pub history_days: u64,
    /// At most this many of them, the most relevant first.
    #[serde(default = "default_history_limit")]
    pub history_limit: usize,
}

impl Default for IncidentsConfig {
    fn default() -> Self {
        IncidentsConfig {
            group_window_seconds: default_group_window(),
            group_max_wait_seconds: default_group_max_wait(),
            refire_window_hours: default_refire_window(),
            comment_interval_hours: default_comment_interval(),
            history_days: default_history_days(),
            history_limit: default_history_limit(),
        }
    }
}

fn default_group_window() -> u64 {
    120
}
fn default_group_max_wait() -> u64 {
    600
}
fn default_refire_window() -> u64 {
    24
}
fn default_comment_interval() -> u64 {
    6
}
fn default_history_days() -> u64 {
    30
}
fn default_history_limit() -> usize {
    50
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Traceway project id (uuid) or exact project name.
    pub traceway_project: String,
    pub repos: Vec<RepoConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub path: PathBuf,
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
    #[serde(default = "default_remote")]
    pub remote: String,
    /// Shell commands the agent may run in this repo (tests, builds).
    #[serde(default)]
    pub allowed_commands: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl RepoConfig {
    pub fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| {
            self.path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "repo".to_string())
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default = "default_work_dir")]
    pub work_dir: PathBuf,
    #[serde(default = "default_state_file")]
    pub state_file: PathBuf,
    #[serde(default = "default_log_dir")]
    pub log_dir: PathBuf,
    #[serde(default = "default_one")]
    pub max_concurrent_jobs: usize,
    #[serde(default = "default_attempts")]
    pub max_attempts_per_issue: u32,
    #[serde(default = "default_cooldown")]
    pub retry_cooldown_minutes: u64,
    #[serde(default)]
    pub keep_failed_worktrees: bool,
    /// Let the supervisor install newer releases from GitHub. See `update`.
    #[serde(default = "default_true")]
    pub auto_update: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        RuntimeConfig {
            work_dir: default_work_dir(),
            state_file: default_state_file(),
            log_dir: default_log_dir(),
            max_concurrent_jobs: 1,
            max_attempts_per_issue: default_attempts(),
            retry_cooldown_minutes: default_cooldown(),
            keep_failed_worktrees: false,
            auto_update: true,
        }
    }
}

fn default_timeout_minutes() -> u64 {
    45
}
/// Both sources, so an agent also works for teams whose alert rules send to
/// an ordinary channel (email, Slack) and never open an on-call page.
fn default_sources() -> Vec<SourceKind> {
    vec![SourceKind::Pages, SourceKind::AlertHistory]
}
fn default_poll_interval() -> u64 {
    30
}
fn default_lookback() -> u64 {
    60
}
fn default_traceway_bin() -> String {
    "traceway".into()
}
fn default_traceway_write_bin() -> String {
    "traceway-write".into()
}
fn default_true() -> bool {
    true
}
fn default_labels() -> Vec<String> {
    vec!["traceway-sre".into()]
}
fn default_branch_prefix() -> String {
    "traceway-sre/".into()
}
fn default_assets_branch() -> String {
    "traceway-sre-assets".into()
}
fn default_gh_bin() -> String {
    "gh".into()
}
fn default_base_branch() -> String {
    "main".into()
}
fn default_remote() -> String {
    "origin".into()
}
fn default_one() -> usize {
    1
}
fn default_attempts() -> u32 {
    2
}
fn default_cooldown() -> u64 {
    5
}
fn state_root() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local").join("state"));
    base.join("traceway-sre-agent")
}
fn default_work_dir() -> PathBuf {
    state_root().join("work")
}
fn default_state_file() -> PathBuf {
    state_root().join("state.json")
}
fn default_log_dir() -> PathBuf {
    state_root().join("logs")
}

/// Where the config is looked for when `--config` is not given, in order.
/// The first one that exists is used. Files are never merged.
pub fn search_paths() -> Vec<PathBuf> {
    vec![
        PathBuf::from("config.yaml"),
        home_dir().join(".config/traceway-sre-agent/config.yaml"),
    ]
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand a leading `~` and make the path absolute against `base`.
pub fn expand_path(path: &Path, base: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let expanded = if s == "~" {
        home_dir()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        path.to_path_buf()
    };
    if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    }
}

impl Config {
    /// Read, parse and validate the config file. Relative paths resolve
    /// against the folder that holds the config file.
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let base = path
            .canonicalize()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        Config::parse(&text, &base)
    }

    pub fn parse(text: &str, base: &Path) -> Result<Config> {
        let mut cfg: Config = serde_yaml_ng::from_str(text).context("invalid config YAML")?;
        cfg.runtime.work_dir = expand_path(&cfg.runtime.work_dir, base);
        cfg.runtime.state_file = expand_path(&cfg.runtime.state_file, base);
        cfg.runtime.log_dir = expand_path(&cfg.runtime.log_dir, base);
        for project in &mut cfg.projects {
            for repo in &mut project.repos {
                repo.path = expand_path(&repo.path, base);
            }
        }
        if let Some(dir) = &cfg.traceway.skills_dir {
            let expanded = expand_path(Path::new(dir), base);
            cfg.traceway.skills_dir = Some(expanded.to_string_lossy().to_string());
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let url = &self.traceway.server_url;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("traceway.server_url must start with http:// or https://");
        }
        if self.traceway.profile.trim().is_empty() {
            bail!("traceway.profile must not be empty");
        }
        if self.traceway.sources.is_empty() {
            bail!("traceway.sources must list at least one of: pages, alert_history");
        }
        if self.traceway.sources.contains(&SourceKind::Manual) {
            bail!(
                "traceway.sources accepts pages and alert_history. Use the `trigger` command for manual runs"
            );
        }
        if self.traceway.poll_interval_seconds < 5 {
            bail!("traceway.poll_interval_seconds must be at least 5");
        }
        if self.projects.is_empty() {
            bail!("projects must list at least one Traceway project");
        }
        for hook in &self.hooks {
            if hook
                .run
                .first()
                .is_none_or(|program| program.trim().is_empty())
            {
                bail!("hooks[].run must name a command");
            }
            if hook.on.is_empty() {
                bail!("hooks[].on must list at least one event");
            }
        }
        for project in &self.projects {
            if project.traceway_project.trim().is_empty() {
                bail!("projects[].traceway_project must not be empty");
            }
            if project.repos.is_empty() {
                bail!(
                    "project '{}' must list at least one repo",
                    project.traceway_project
                );
            }
            let mut names = std::collections::HashSet::new();
            for repo in &project.repos {
                if !names.insert(repo.name()) {
                    bail!(
                        "project '{}' has two repos named '{}'. Set a distinct `name` on one of them",
                        project.traceway_project,
                        repo.name()
                    );
                }
                for c in &repo.allowed_commands {
                    if c.trim().is_empty() {
                        bail!("allowed_commands entries must not be empty");
                    }
                }
            }
        }
        let prefix = &self.forge.branch_prefix;
        if prefix.is_empty()
            || prefix.starts_with('-')
            || prefix.contains("..")
            || prefix.contains(char::is_whitespace)
        {
            bail!("forge.branch_prefix is not a valid branch name prefix");
        }
        if self.agent.timeout_minutes == 0 {
            bail!("agent.timeout_minutes must be greater than 0");
        }
        if self.runtime.max_concurrent_jobs == 0 {
            bail!("runtime.max_concurrent_jobs must be at least 1");
        }
        if self.runtime.max_attempts_per_issue == 0 {
            bail!("runtime.max_attempts_per_issue must be at least 1");
        }
        if let Some(telemetry) = &self.telemetry {
            telemetry.validate()?;
        }
        if self.incidents.group_max_wait_seconds < self.incidents.group_window_seconds {
            bail!(
                "incidents.group_max_wait_seconds must be at least incidents.group_window_seconds"
            );
        }
        if self.incidents.history_limit == 0 {
            bail!("incidents.history_limit must be at least 1");
        }
        if let Err(err) = self.redact.validate() {
            bail!("redact: {err}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
agent:
  tool: claude-code
traceway:
  server_url: https://cloud.tracewayapp.com/
  profile: default
projects:
  - traceway_project: Backend
    repos:
      - path: ~/code/backend
"#;

    #[test]
    fn minimal_config_gets_defaults() {
        let cfg = Config::parse(MINIMAL, Path::new("/tmp")).unwrap();
        assert_eq!(cfg.agent.tool, ToolKind::ClaudeCode);
        assert_eq!(cfg.agent.timeout_minutes, 45);
        assert_eq!(cfg.agent.permission_mode, PermissionMode::Restricted);
        assert_eq!(
            cfg.traceway.sources,
            vec![SourceKind::Pages, SourceKind::AlertHistory]
        );
        assert!(
            cfg.traceway.rule_types.is_empty(),
            "left out, every rule type is handled"
        );
        assert_eq!(cfg.traceway.acknowledge, AckMode::OnPr);
        assert_eq!(cfg.traceway.server_url(), "https://cloud.tracewayapp.com");
        assert!(cfg.forge.draft_prs);
        assert_eq!(cfg.forge.branch_prefix, "traceway-sre/");
        let repo = &cfg.projects[0].repos[0];
        assert_eq!(repo.base_branch, "main");
        assert_eq!(repo.name(), "backend");
        assert!(repo.path.is_absolute());
        assert!(!repo.path.to_string_lossy().contains('~'));
    }

    #[test]
    fn explicit_sources_and_rule_types_override_defaults() {
        let text = MINIMAL.replace(
            "  profile: default\n",
            "  profile: default\n  sources: [pages]\n  rule_types: [new_error, error_regression]\n",
        );
        let cfg = Config::parse(&text, Path::new("/tmp")).unwrap();
        assert_eq!(cfg.traceway.sources, vec![SourceKind::Pages]);
        assert_eq!(
            cfg.traceway.rule_types,
            vec!["new_error", "error_regression"]
        );
    }

    #[test]
    fn full_config_parses() {
        let text = r#"
agent:
  tool: codex
  model: gpt-5
  effort: high
  timeout_minutes: 20
  permission_mode: bypass
traceway:
  server_url: http://localhost:8082
  profile: local
  write_profile: local-write
  sources: [pages, alert_history]
  acknowledge: on_any_outcome
  rule_types: [new_error]
forge:
  kind: github
  draft_prs: false
  labels: [sre, bot]
projects:
  - traceway_project: 6c26de62-38ad-41bb-8012-74f212d2b7c1
    repos:
      - path: /srv/api
        base_branch: develop
        allowed_commands: ["go test ./..."]
      - path: relative/web
        name: web
runtime:
  max_concurrent_jobs: 2
"#;
        let cfg = Config::parse(text, Path::new("/base")).unwrap();
        assert_eq!(cfg.agent.tool, ToolKind::Codex);
        assert_eq!(cfg.agent.permission_mode, PermissionMode::Bypass);
        assert_eq!(cfg.traceway.acknowledge, AckMode::OnAnyOutcome);
        assert_eq!(cfg.traceway.sources.len(), 2);
        assert_eq!(
            cfg.projects[0].repos[1].path,
            PathBuf::from("/base/relative/web")
        );
        assert_eq!(cfg.runtime.max_concurrent_jobs, 2);
        // Auto update is on unless it is turned off.
        assert!(cfg.runtime.auto_update);
        let off = text.replace(
            "max_concurrent_jobs: 2",
            "max_concurrent_jobs: 2\n  auto_update: false",
        );
        let cfg = Config::parse(&off, Path::new("/base")).unwrap();
        assert!(!cfg.runtime.auto_update);
        assert!(
            Config::parse(MINIMAL, Path::new("/tmp"))
                .unwrap()
                .runtime
                .auto_update
        );
    }

    #[test]
    fn rejects_unknown_fields_and_bad_values() {
        let unknown = MINIMAL.replace("profile: default", "profile: default\n  bogus: 1");
        assert!(Config::parse(&unknown, Path::new("/tmp")).is_err());

        let bad_url = MINIMAL.replace("https://cloud.tracewayapp.com/", "cloud.tracewayapp.com");
        assert!(Config::parse(&bad_url, Path::new("/tmp")).is_err());

        let bad_tool = MINIMAL.replace("claude-code", "copilot");
        assert!(Config::parse(&bad_tool, Path::new("/tmp")).is_err());
    }

    #[test]
    fn example_config_is_valid() {
        let cfg = Config::parse(include_str!("../config.example.yaml"), Path::new("/tmp")).unwrap();
        assert_eq!(cfg.projects.len(), 1);
        assert_eq!(cfg.projects[0].repos[0].allowed_commands.len(), 2);
        assert_eq!(cfg.forge.assets_branch, "traceway-sre-assets");
    }

    #[test]
    fn telemetry_is_optional_and_validated() {
        let cfg = Config::parse(MINIMAL, Path::new("/tmp")).unwrap();
        assert!(cfg.telemetry.is_none());

        let with = format!(
            "{MINIMAL}telemetry:\n  url: https://cloud.tracewayapp.com/\n  token: abcdef0123456789\n"
        );
        let cfg = Config::parse(&with, Path::new("/tmp")).unwrap();
        let telemetry = cfg.telemetry.as_ref().unwrap();
        assert_eq!(telemetry.service_name, "traceway-sre-agent");
        assert_eq!(telemetry.environment, "production");
        assert!(telemetry.capture_content);
        assert_eq!(
            telemetry.traces_url(),
            "https://cloud.tracewayapp.com/api/otel/v1/traces"
        );
        // The token is not printed with the rest of the config.
        assert!(!format!("{cfg:?}").contains("abcdef0123456789"));

        let full = format!(
            "{MINIMAL}telemetry:\n  url: http://localhost:8082\n  token: abcdef0123456789\n  \
             service_name: sre-eval\n  environment: ci\n  capture_content: false\n"
        );
        let cfg = Config::parse(&full, Path::new("/tmp")).unwrap();
        let telemetry = cfg.telemetry.unwrap();
        assert_eq!(telemetry.service_name, "sre-eval");
        assert_eq!(telemetry.environment, "ci");
        assert!(!telemetry.capture_content);

        for bad in [
            "telemetry:\n  url: cloud.tracewayapp.com\n  token: abcdef0123456789\n",
            "telemetry:\n  url: https://cloud.tracewayapp.com\n  token: ''\n",
            "telemetry:\n  url: https://cloud.tracewayapp.com\n",
            "telemetry:\n  url: https://t.example\n  token: abcdef0123456789\n  bogus: 1\n",
        ] {
            assert!(
                Config::parse(&format!("{MINIMAL}{bad}"), Path::new("/tmp")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn incidents_and_redaction_have_defaults_and_are_validated() {
        let cfg = Config::parse(MINIMAL, Path::new("/tmp")).unwrap();
        assert_eq!(cfg.incidents.group_window_seconds, 120);
        assert_eq!(cfg.incidents.group_max_wait_seconds, 600);
        assert_eq!(cfg.incidents.refire_window_hours, 24);
        assert_eq!(cfg.incidents.comment_interval_hours, 6);
        assert_eq!(cfg.incidents.history_days, 30);
        assert_eq!(cfg.incidents.history_limit, 50);
        assert_eq!(cfg.forge.evidence, EvidenceMode::Summary);
        assert!(!cfg.redact.private_ips);

        let set = format!(
            "{MINIMAL}incidents:\n  group_window_seconds: 60\n  refire_window_hours: 12\n\
             redact:\n  private_ips: true\n  extra_keys: [channelName]\n  allow: [10.0.0.1]\n"
        )
        .replace("projects:", "forge:\n  evidence: inline\nprojects:");
        let cfg = Config::parse(&set, Path::new("/tmp")).unwrap();
        assert_eq!(cfg.incidents.group_window_seconds, 60);
        assert_eq!(cfg.incidents.refire_window_hours, 12);
        assert_eq!(cfg.incidents.group_max_wait_seconds, 600);
        assert_eq!(cfg.forge.evidence, EvidenceMode::Inline);
        assert!(cfg.redact.private_ips);
        assert_eq!(cfg.redact.extra_keys, ["channelName"]);

        for bad in [
            "incidents:\n  group_window_seconds: 900\n",
            "incidents:\n  history_limit: 0\n",
            "incidents:\n  bogus: 1\n",
            "redact:\n  extra_patterns: ['(unclosed']\n",
            "redact:\n  bogus: 1\n",
        ] {
            assert!(
                Config::parse(&format!("{MINIMAL}{bad}"), Path::new("/tmp")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_repo_names() {
        let text = MINIMAL.replace(
            "      - path: ~/code/backend",
            "      - path: /a/backend\n      - path: /b/backend",
        );
        let err = Config::parse(&text, Path::new("/tmp")).unwrap_err();
        assert!(err.to_string().contains("two repos named"));
    }
}
