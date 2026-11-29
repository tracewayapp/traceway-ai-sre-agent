//! One notification, end to end: collect facts, make worktrees, run the
//! coding tool, publish a PR or an issue, acknowledge, and clean up.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use tracing::{info, warn};

use crate::agent::prompt::{self, PromptInput, WorktreeInfo};
use crate::agent::{AgentReport, AgentRequest, AgentRun, CodingAgent, skills};
use crate::config::{
    AckMode, Config, EvidenceImages, PermissionMode, RepoConfig, SourceKind, home_dir,
};
use crate::forge::{Forge, IssueRequest, PrRequest, branch_name};
use crate::git;
use crate::report::{self, Evidence, Facts, Kind, ReportInput, RunDetails};
use crate::state::{ActiveJob, ActiveWorktree, Outcome, StateStore};
use crate::telemetry;
use crate::traceway::sources::{AckOutcome, Notification, NotificationSource};
use crate::traceway::{Traceway, as_tw_error};

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];
const MAX_EVIDENCE_FILES: usize = 20;
const MAX_EVIDENCE_READ: u64 = 64 * 1024;
const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// A Traceway project matched to the repos that hold its code.
#[derive(Debug, Clone)]
pub struct ResolvedProject {
    pub id: String,
    pub name: String,
    pub repos: Vec<RepoConfig>,
}

pub struct JobCtx {
    pub cfg: Arc<Config>,
    pub tw: Arc<Traceway>,
    pub agent: Arc<dyn CodingAgent>,
    pub forge: Arc<dyn Forge>,
    pub state: Arc<StateStore>,
    pub traceway_skill: Option<PathBuf>,
    pub agent_version: String,
    /// Absolute path of the real `traceway` binary, for the shim.
    pub traceway_bin: PathBuf,
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub outcome: Outcome,
    pub urls: Vec<String>,
    pub note: String,
}

struct Worktree {
    repo: RepoConfig,
    path: PathBuf,
    branch: String,
}

/// Read what Traceway knows about the notification. Every lookup is best
/// effort. A failure becomes a note in the report, never a failed job.
pub async fn collect_facts(tw: &Traceway, n: &Notification) -> Facts {
    let mut facts = Facts::default();

    if let Some(page_id) = n.page_id {
        match tw.page_show(&n.project_id, page_id).await {
            Ok(detail) => facts.page = Some(detail),
            Err(err) => facts.notes.push(format!("page {page_id}: {err:#}")),
        }
    }

    if let Some(hash) = &n.issue_hash {
        match tw.exception_show(&n.project_id, hash).await {
            Ok(detail) => {
                let times: Vec<DateTime<Utc>> = detail
                    .occurrences
                    .iter()
                    .filter_map(|o| o.recorded_at)
                    .collect();
                facts.group = detail.group;
                facts.related = detail.related_entity;
                // Prefer the occurrence the alert named. Otherwise the newest.
                facts.last_occurrence = n
                    .occurrence_id
                    .as_ref()
                    .and_then(|id| detail.occurrences.iter().find(|o| &o.id == id).cloned())
                    .or_else(|| detail.occurrences.first().cloned());

                match tw.exception_trend(&n.project_id, hash).await {
                    Ok(trend) if !trend.is_empty() => facts.trend = trend,
                    Ok(_) => {
                        facts.trend = report::bucket_hourly(&times);
                        facts.trend_is_sample = true;
                    }
                    Err(err) => {
                        facts.notes.push(format!("occurrence trend: {err:#}"));
                        facts.trend = report::bucket_hourly(&times);
                        facts.trend_is_sample = true;
                    }
                }
            }
            Err(err) => facts.notes.push(format!("issue {hash}: {err:#}")),
        }
    }
    facts
}

/// Acknowledge according to the source. Never fails the job: a PR that is
/// open matters more than a page that stayed unacknowledged.
pub async fn acknowledge(source: &dyn NotificationSource, n: &Notification) -> String {
    match source.acknowledge(n).await {
        Ok(AckOutcome::Acknowledged) => {
            info!(uid = %n.uid, "acknowledged in Traceway");
            "acknowledged by the SRE agent".to_string()
        }
        Ok(AckOutcome::AlreadyHandled) => {
            // Not "by someone else": on a retry it was this agent's own
            // acknowledgement on the first pickup.
            info!(uid = %n.uid, "already acknowledged or resolved");
            "already acknowledged or resolved".to_string()
        }
        Ok(AckOutcome::NotSupported) => String::new(),
        Err(err) => {
            if as_tw_error(&err).is_some_and(|e| e.is_auth()) {
                warn!(
                    uid = %n.uid,
                    "could not acknowledge: {err:#}. Check the traceway-write login, and that an \
                     organization admin turned on Settings > Agent Access > Allow agent writes"
                );
            } else {
                warn!(uid = %n.uid, "could not acknowledge: {err:#}");
            }
            "acknowledgement failed, so the page is still open".to_string()
        }
    }
}

/// What the report says about the page, given the policy and the outcome.
fn ack_plan(mode: AckMode, n: &Notification, kind: Kind) -> (bool, String) {
    if n.source != SourceKind::Pages || n.page_id.is_none() {
        return (false, String::new());
    }
    match (mode, kind) {
        (AckMode::Never, _) => (false, "left open. Acknowledging is turned off".into()),
        (AckMode::OnPickup, _) => (false, "acknowledged when the agent picked it up".into()),
        (AckMode::OnPr, Kind::PullRequest) | (AckMode::OnAnyOutcome, Kind::PullRequest) => (
            true,
            "acknowledged once this pull request was opened".into(),
        ),
        (AckMode::OnAnyOutcome, Kind::Issue) => {
            (true, "acknowledged once this issue was opened".into())
        }
        (AckMode::OnPr, Kind::Issue) => (
            false,
            "left open on purpose, so it keeps escalating to a person".into(),
        ),
    }
}

/// The `traceway` wrapper the coding tool sees. It pins the profile and
/// project and refuses commands that would change logins.
fn shim_script(real: &Path, profile: &str, project_id: &str) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    format!(
        r#"#!/bin/sh
# Written by traceway-sre-agent for one job. Pins the profile and project.
blocked() {{
  echo '{{"error":"blocked","message":"this command is not available inside an SRE agent job","exit_code":2}}' >&2
  exit 2
}}
# The CLI accepts its global flags before the command, so the command is
# the first word that is neither a flag nor the value of one.
cmd=
sub=
skip=
for arg in "$@"; do
  if [ -n "$skip" ]; then
    skip=
    continue
  fi
  case "$arg" in
    # After `--` the pinned flags below would count as plain arguments.
    --) blocked ;;
    --profile|--project|--output|-o|--fields) skip=1 ;;
    -*) ;;
    *)
      if [ -z "$cmd" ]; then
        cmd=$arg
      elif [ -z "$sub" ]; then
        sub=$arg
      fi
      ;;
  esac
done
case "$cmd" in
  login|logout|profiles|mcp|setup|tokens) blocked ;;
  projects) [ "$sub" = "list" ] || blocked ;;
esac
exec {} "$@" --profile {} --project {}
"#,
        quote(&real.to_string_lossy()),
        quote(profile),
        quote(project_id)
    )
}

fn write_shim(bin_dir: &Path, real: &Path, profile: &str, project_id: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir)?;
    let path = bin_dir.join("traceway");
    std::fs::write(&path, shim_script(real, profile, project_id))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Collect what the coding tool left in the evidence folder. Only files
/// directly inside it count, so a report cannot point anywhere else.
fn gather_evidence(dir: &Path, report: &AgentReport) -> (Vec<Evidence>, Vec<PathBuf>) {
    let mut names: Vec<String> = Vec::new();
    for item in &report.evidence {
        if let Some(name) = Path::new(&item.file).file_name() {
            let name = name.to_string_lossy().to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    // Files the tool wrote but forgot to list still count.
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut extra: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| !names.contains(name))
            .collect();
        extra.sort();
        names.extend(extra);
    }

    let mut evidence = Vec::new();
    let mut images = Vec::new();
    for name in names.into_iter().take(MAX_EVIDENCE_FILES) {
        let path = dir.join(&name);
        // symlink_metadata, so a link out of the folder is never followed.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let caption = report
            .evidence
            .iter()
            .find(|e| {
                Path::new(&e.file)
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy() == name)
            })
            .map(|e| e.caption.clone())
            .unwrap_or_default();
        let extension = Path::new(&name)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            if meta.len() <= MAX_IMAGE_BYTES {
                images.push(path);
            }
            evidence.push(Evidence::Image {
                caption,
                name,
                url: None,
            });
        } else {
            let bytes = std::fs::read(&path).unwrap_or_default();
            let slice = &bytes[..bytes.len().min(MAX_EVIDENCE_READ as usize)];
            if slice.contains(&0) {
                continue; // binary, nothing useful to show
            }
            evidence.push(Evidence::Text {
                caption,
                name,
                content: String::from_utf8_lossy(slice).to_string(),
            });
        }
    }
    (evidence, images)
}

fn register_active(ctx: &JobCtx, job_id: &str, key: &str, job_dir: &Path) -> Result<()> {
    ctx.state.update(|s| {
        s.active_jobs.insert(
            job_id.to_string(),
            ActiveJob {
                key: key.to_string(),
                started_at: Utc::now(),
                job_dir: job_dir.to_path_buf(),
                worktrees: Vec::new(),
            },
        );
    })
}

async fn create_worktrees(
    ctx: &JobCtx,
    project: &ResolvedProject,
    job_id: &str,
    job_dir: &Path,
    key: &str,
    stamp: &str,
) -> Result<Vec<Worktree>> {
    let mut worktrees = Vec::new();
    for repo in &project.repos {
        let branch = branch_name(&ctx.cfg.forge.branch_prefix, key, stamp);
        let path = job_dir.join("repos").join(repo.name());
        // Record it first. If we die mid-way, the sweep still finds it.
        ctx.state.update(|s| {
            if let Some(job) = s.active_jobs.get_mut(job_id) {
                job.worktrees.push(ActiveWorktree {
                    repo: repo.path.clone(),
                    path: path.clone(),
                    branch: branch.clone(),
                });
            }
        })?;
        git::fetch(&repo.path, &repo.remote, &repo.base_branch).await?;
        git::worktree_add(&repo.path, &path, &branch, &repo.remote, &repo.base_branch).await?;
        worktrees.push(Worktree {
            repo: repo.clone(),
            path,
            branch,
        });
    }
    Ok(worktrees)
}

/// Remove everything a job created on disk and forget it in the state.
pub async fn cleanup_job(state: &StateStore, job_id: &str) {
    let Some(job) = state.read(|s| s.active_jobs.get(job_id).cloned()) else {
        return;
    };
    for wt in &job.worktrees {
        git::worktree_cleanup(&wt.repo, &wt.path, &wt.branch).await;
    }
    if job.job_dir.exists()
        && let Err(err) = std::fs::remove_dir_all(&job.job_dir)
    {
        warn!(
            "could not delete job folder {}: {err}",
            job.job_dir.display()
        );
    }
    if let Err(err) = state.update(|s| {
        s.active_jobs.remove(job_id);
    }) {
        warn!("could not update the state file: {err:#}");
    }
}

/// Tell telemetry about the jobs an earlier worker never finished: it died
/// or was killed in the middle of them, so their own traces have no end.
pub fn report_interrupted(state: &StateStore) {
    for (id, job) in state.read(|s| s.active_jobs.clone()) {
        telemetry::job_interrupted(&id, &job.key, job.started_at);
    }
}

/// True when a file the tool changed holds the telemetry token.
fn carries_telemetry_token(path: &Path) -> bool {
    const MAX_SCANNED: u64 = 32 * 1024 * 1024;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_SCANNED => std::fs::read(path)
            .map(|bytes| telemetry::contains_secret(&bytes))
            .unwrap_or(false),
        _ => false,
    }
}

/// Clean up after jobs that were running when the daemon last died.
pub async fn sweep_leftovers(state: &StateStore) -> usize {
    let ids: Vec<String> = state.read(|s| s.active_jobs.keys().cloned().collect());
    for id in &ids {
        info!(job = %id, "cleaning up a job left behind by an earlier run");
        cleanup_job(state, id).await;
    }
    ids.len()
}

pub async fn run_job(
    ctx: &JobCtx,
    project: &ResolvedProject,
    source: &dyn NotificationSource,
    n: &Notification,
    attempt: u32,
) -> JobOutcome {
    // One trace per job. The job runs inside it, so its log lines carry the
    // trace id and its subprocesses become child spans.
    let started = Utc::now();
    let job_id = format!("{}-{}", n.key, started.format("%Y%m%d%H%M%S"));
    let trace = telemetry::start_job(ctx, project, n, &job_id, attempt);
    trace
        .run(run_job_traced(
            ctx, project, source, n, attempt, started, &trace,
        ))
        .await
}

async fn run_job_traced(
    ctx: &JobCtx,
    project: &ResolvedProject,
    source: &dyn NotificationSource,
    n: &Notification,
    attempt: u32,
    started: DateTime<Utc>,
    trace: &telemetry::JobScope,
) -> JobOutcome {
    let stamp = started.format("%Y%m%d%H%M%S").to_string();
    let job_id = format!("{}-{stamp}", n.key);
    let job_dir = ctx.cfg.runtime.work_dir.join(&job_id);
    let final_attempt = attempt >= ctx.cfg.runtime.max_attempts_per_issue;

    info!(job = %job_id, uid = %n.uid, attempt, "starting job");
    let result = run_inner(
        ctx,
        project,
        source,
        n,
        attempt,
        final_attempt,
        &job_id,
        &job_dir,
        started,
    )
    .await;
    if let Err(err) = &result {
        trace.fail(err);
    }

    trace.phase("cleanup");
    let failed = result.is_err();
    if failed && ctx.cfg.runtime.keep_failed_worktrees {
        warn!(job = %job_id, "keeping {} for inspection", job_dir.display());
        let _ = ctx.state.update(|s| {
            s.active_jobs.remove(&job_id);
        });
    } else {
        cleanup_job(&ctx.state, &job_id).await;
    }

    match result {
        Ok(outcome) => {
            info!(job = %job_id, outcome = ?outcome.outcome, urls = ?outcome.urls, "job finished");
            trace.set("sre.job.urls", outcome.urls.join(" "));
            trace.finish(if outcome.outcome == Outcome::PrOpened {
                "pr"
            } else {
                "issue"
            });
            outcome
        }
        Err(err) => {
            warn!(job = %job_id, "job failed: {err:#}");
            trace.finish("failed");
            JobOutcome {
                outcome: Outcome::Failed,
                urls: Vec::new(),
                note: format!("{err:#}"),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    ctx: &JobCtx,
    project: &ResolvedProject,
    source: &dyn NotificationSource,
    n: &Notification,
    attempt: u32,
    final_attempt: bool,
    job_id: &str,
    job_dir: &Path,
    started: DateTime<Utc>,
) -> Result<JobOutcome> {
    let cfg = &ctx.cfg;
    telemetry::phase("collect_facts");
    let facts = collect_facts(&ctx.tw, n).await;

    let mut pickup_ack = String::new();
    if cfg.traceway.acknowledge == AckMode::OnPickup {
        if n.source == SourceKind::Pages {
            // Once acknowledged, the page is no longer in the open list the
            // source polls. Remember it first, so a job that fails or is
            // interrupted after this point is still picked up again.
            ctx.state.update(|s| {
                s.retries.insert(n.uid.clone(), n.clone());
            })?;
        }
        pickup_ack = acknowledge(source, n).await;
    }

    telemetry::phase("worktree");
    std::fs::create_dir_all(job_dir)
        .with_context(|| format!("cannot create job folder {}", job_dir.display()))?;
    register_active(ctx, job_id, &n.key, job_dir)?;
    let stamp = started.format("%Y%m%d%H%M%S").to_string();
    let worktrees = create_worktrees(ctx, project, job_id, job_dir, &n.key, &stamp).await?;
    let primary = worktrees.first().context("the project has no repos")?;

    let evidence_dir = job_dir.join("evidence");
    std::fs::create_dir_all(&evidence_dir)?;
    let bin_dir = job_dir.join("bin");
    write_shim(
        &bin_dir,
        &ctx.traceway_bin,
        &cfg.traceway.profile,
        &n.project_id,
    )?;
    let bundle = skills::install(job_dir, ctx.traceway_skill.as_deref())?;

    let restricted = cfg.agent.permission_mode == PermissionMode::Restricted;
    let infos: Vec<WorktreeInfo> = worktrees
        .iter()
        .map(|w| WorktreeInfo {
            name: w.repo.name(),
            path: w.path.clone(),
            allowed_commands: w.repo.allowed_commands.clone(),
        })
        .collect();
    let prompt_text = prompt::build(&PromptInput {
        notification: n,
        server_url: cfg.traceway.server_url(),
        worktrees: &infos,
        evidence_dir: &evidence_dir,
        bundle: &bundle,
        restricted,
    });

    let mut extra_dirs: Vec<PathBuf> = worktrees.iter().skip(1).map(|w| w.path.clone()).collect();
    extra_dirs.push(job_dir.to_path_buf());
    let mut allowed_commands: Vec<String> = Vec::new();
    for wt in &worktrees {
        for command in &wt.repo.allowed_commands {
            if !allowed_commands.contains(command) {
                allowed_commands.push(command.clone());
            }
        }
    }
    let request = AgentRequest {
        cwd: primary.path.clone(),
        extra_dirs,
        prompt: prompt_text,
        path_prefix: bin_dir,
        plugin_dir: bundle.plugin_dir.clone(),
        allowed_commands,
        scratch_dir: job_dir.join("scratch"),
        log_path: cfg.runtime.log_dir.join(format!("{job_id}.log")),
        // The traceway CLI refreshes its token into this folder.
        sandbox_writable: vec![traceway_state_dir()],
    };

    telemetry::phase("agent_run");
    info!(job = %job_id, tool = cfg.agent.tool.label(), "running the coding tool");
    let (run, agent_error) = match ctx.agent.run(&request).await {
        Ok(run) if run.report.key.trim() == n.key => (Some(run), None),
        Ok(run) => {
            let reason = format!(
                "the report was for key `{}` but the job was `{}`",
                report::one_line(&run.report.key, 60),
                n.key
            );
            telemetry::agent_rejected("CodingToolWrongKey", &reason);
            (None, Some(reason))
        }
        Err(err) => {
            telemetry::agent_failed(&err);
            (None, Some(format!("{err:#}")))
        }
    };

    let mut notes: Vec<String> = Vec::new();
    let (mut agent_report, cost_usd, turns) = match (run, agent_error) {
        (
            Some(AgentRun {
                report,
                cost_usd,
                turns,
                session_id,
                denied_commands,
            }),
            _,
        ) => {
            if !denied_commands.is_empty() {
                let shown: Vec<String> = denied_commands
                    .iter()
                    .take(5)
                    .map(|c| format!("`{}`", report::one_line(c, 90).replace('`', "'")))
                    .collect();
                notes.push(format!(
                    "The allowlist refused {} command(s) the coding tool tried: {}. Add a \
                     command to `allowed_commands` if the tool should be able to run it.",
                    denied_commands.len(),
                    shown.join(", ")
                ));
            }
            info!(
                job = %job_id,
                status = %report.status,
                session = session_id.as_deref().unwrap_or("n/a"),
                "the coding tool finished"
            );
            telemetry::job_attr("sre.agent.status", report.status.clone());
            telemetry::job_attr("sre.agent.confidence", report.confidence.clone());
            telemetry::job_attr("sre.agent.denied_commands", denied_commands.len() as i64);
            // What the tool tried to run is content, like its tool calls.
            if !denied_commands.is_empty() && telemetry::captures_content() {
                let shown: Vec<String> = denied_commands
                    .iter()
                    .take(10)
                    .map(|c| report::one_line(c, 120))
                    .collect();
                telemetry::job_attr(
                    "sre.agent.denied_commands.list",
                    telemetry::redact(&shown.join(" | ")).into_owned(),
                );
            }
            if let Some(cost) = cost_usd {
                telemetry::job_attr("sre.agent.cost_usd", cost);
            }
            if let Some(turns) = turns {
                telemetry::job_attr("sre.agent.turns", turns as i64);
            }
            if let Some(session) = &session_id {
                telemetry::job_attr("sre.agent.session_id", session.clone());
            }
            (report, cost_usd, turns)
        }
        (None, Some(reason)) => {
            if !final_attempt {
                bail!("coding tool failed: {reason}");
            }
            warn!(job = %job_id, "coding tool failed on the last attempt: {reason}");
            (
                AgentReport::agent_failed(&n.key, &report::one_line(&n.subject, 80), &reason),
                None,
                None,
            )
        }
        (None, None) => unreachable!("a run or an error is always present"),
    };
    // The tool can read files, the config with the telemetry token included.
    // Nothing it wrote may carry the token into a commit, a PR or an issue.
    agent_report.redact();

    telemetry::phase("validate");
    // Which repos did the tool actually change?
    let mut changed: Vec<(&Worktree, Vec<String>)> = Vec::new();
    for wt in &worktrees {
        let files = git::changed_files(&wt.path).await?;
        if !files.is_empty() {
            changed.push((wt, files));
        }
    }

    let mut fixed = agent_report.is_fixed();
    // The tool can read the config file. A change that carries the telemetry
    // token is thrown away, never committed or pushed.
    let leaked: Vec<String> = changed
        .iter()
        .flat_map(|(wt, files)| {
            files
                .iter()
                .filter(|file| carries_telemetry_token(&wt.path.join(file)))
                .map(|file| format!("`{}`", report::one_line(file, 120).replace('`', "'")))
        })
        .collect();
    if !leaked.is_empty() {
        let reason = format!(
            "The coding tool wrote this agent's telemetry token into {}, so its changes were \
             discarded instead of published.",
            leaked.join(", ")
        );
        telemetry::agent_rejected("CodingToolLeakedToken", &reason);
        warn!(job = %job_id, "{reason}");
        for (wt, _) in &changed {
            git::discard_changes(&wt.path).await?;
        }
        changed.clear();
        fixed = false;
        agent_report.status = "not_fixed".into();
        let claim = std::mem::take(&mut agent_report.why_not_fixed);
        agent_report.why_not_fixed = format!("{reason}\n\n{claim}").trim().to_string();
    } else if fixed && changed.is_empty() {
        fixed = false;
        agent_report.status = "not_fixed".into();
        let claim = std::mem::take(&mut agent_report.why_not_fixed);
        agent_report.why_not_fixed = format!(
            "The coding tool reported a fix but left no file changes in the worktree, so there \
             was nothing to open a pull request with.\n\n{claim}"
        )
        .trim()
        .to_string();
    } else if !fixed && !changed.is_empty() {
        let count: usize = changed.iter().map(|(_, files)| files.len()).sum();
        notes.push(format!(
            "The coding tool changed {count} file(s) but did not report a fix, so those changes \
             were discarded."
        ));
        for (wt, _) in &changed {
            git::discard_changes(&wt.path).await?;
        }
        changed.clear();
    }

    let (mut evidence, images) = gather_evidence(&evidence_dir, &agent_report);
    let kind = if fixed {
        Kind::PullRequest
    } else {
        Kind::Issue
    };
    let (ack_after, mut ack_note) = ack_plan(cfg.traceway.acknowledge, n, kind);
    if !pickup_ack.is_empty() {
        ack_note = format!("{pickup_ack} (on pickup)");
    }

    telemetry::phase("publish");
    telemetry::job_attr("sre.job.fixed", fixed);
    telemetry::job_attr(
        "sre.job.changed_files",
        changed.iter().map(|(_, files)| files.len()).sum::<usize>() as i64,
    );
    // Images need a public home before the body can embed them.
    if !images.is_empty() && cfg.forge.evidence_images == EvidenceImages::AssetsBranch {
        let target = changed.first().map(|(wt, _)| *wt).unwrap_or(primary);
        match ctx
            .forge
            .upload_assets(&target.repo.path, &target.repo.remote, job_id, &images)
            .await
        {
            Ok(uploaded) => {
                for item in evidence.iter_mut() {
                    if let Evidence::Image { name, url, .. } = item {
                        *url = uploaded
                            .iter()
                            .find(|u| &u.file_name == name)
                            .map(|u| u.url.clone());
                    }
                }
            }
            Err(err) => {
                warn!(job = %job_id, "could not upload evidence images: {err:#}");
                notes.push("Evidence images could not be uploaded.".to_string());
            }
        }
    }

    let run_details = RunDetails {
        tool_label: cfg.agent.tool.label().to_string(),
        tool_version: ctx.agent_version.clone(),
        model: cfg.agent.model.clone().unwrap_or_default(),
        effort: cfg.agent.effort.clone().unwrap_or_default(),
        restricted,
        started_at: started,
        finished_at: Utc::now(),
        cost_usd,
        turns,
        attempt,
        ack_note,
        notes,
    };
    let title = report::title(kind, &agent_report, n);
    let mut urls = Vec::new();

    if fixed {
        let message = report::commit_message(&agent_report, n);
        // Push every repo before opening any PR, so a push failure leaves
        // no half-published fix behind.
        let mut pushed: Vec<(&Worktree, String)> = Vec::new();
        for (wt, _) in &changed {
            git::commit_all(&wt.path, &message).await?;
            let stat = git::last_commit_stat(&wt.path).await;
            git::push(&wt.repo.path, &wt.repo.remote, &wt.branch, &wt.branch).await?;
            info!(job = %job_id, repo = %wt.repo.name(), branch = %wt.branch, "pushed");
            pushed.push((*wt, stat));
        }
        for (wt, stat) in &pushed {
            let body = report::render(&ReportInput {
                kind,
                notification: n,
                project_name: &project.name,
                server_url: cfg.traceway.server_url(),
                facts: &facts,
                report: &agent_report,
                run: &run_details,
                evidence: &evidence,
                diff_stat: stat,
                limit: ctx.forge.body_limit(),
            });
            let url = ctx
                .forge
                .open_pr(
                    &wt.path,
                    &PrRequest {
                        branch: wt.branch.clone(),
                        base: wt.repo.base_branch.clone(),
                        title: title.clone(),
                        body: telemetry::redact(&body).into_owned(),
                        draft: cfg.forge.draft_prs,
                        labels: cfg.forge.labels.clone(),
                        reviewers: cfg.forge.reviewers.clone(),
                    },
                )
                .await?;
            info!(job = %job_id, %url, "opened pull request");
            urls.push(url);
        }
    } else {
        let body = report::render(&ReportInput {
            kind,
            notification: n,
            project_name: &project.name,
            server_url: cfg.traceway.server_url(),
            facts: &facts,
            report: &agent_report,
            run: &run_details,
            evidence: &evidence,
            diff_stat: "",
            limit: ctx.forge.body_limit(),
        });
        let url = ctx
            .forge
            .open_issue(
                &primary.repo.path,
                &IssueRequest {
                    title,
                    body: telemetry::redact(&body).into_owned(),
                    labels: cfg.forge.labels.clone(),
                },
            )
            .await?;
        info!(job = %job_id, %url, "opened issue");
        urls.push(url);
    }

    if ack_after {
        telemetry::phase("acknowledge");
        acknowledge(source, n).await;
    }

    Ok(JobOutcome {
        outcome: if fixed {
            Outcome::PrOpened
        } else {
            Outcome::IssueOpened
        },
        urls,
        note: report::one_line(&agent_report.title, 120),
    })
}

/// Where the read CLI keeps its tokens.
fn traceway_state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local").join("state"))
        .join("traceway")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::EvidenceRef;
    use crate::exec::Cmd;
    use crate::traceway::models::Page;
    use crate::traceway::sources::notification_from_page;

    fn page_notification() -> Notification {
        notification_from_page(
            &Page {
                id: 5,
                issue_hash: "927eb0316311e138".into(),
                ..Default::default()
            },
            "proj",
        )
    }

    #[test]
    fn ack_policy() {
        let n = page_notification();
        assert!(ack_plan(AckMode::OnPr, &n, Kind::PullRequest).0);
        let (ack, note) = ack_plan(AckMode::OnPr, &n, Kind::Issue);
        assert!(!ack);
        assert!(note.contains("keeps escalating"));
        assert!(ack_plan(AckMode::OnAnyOutcome, &n, Kind::Issue).0);
        assert!(!ack_plan(AckMode::Never, &n, Kind::PullRequest).0);
        assert!(!ack_plan(AckMode::OnPickup, &n, Kind::PullRequest).0);

        let mut alert = n.clone();
        alert.source = SourceKind::AlertHistory;
        alert.page_id = None;
        assert_eq!(
            ack_plan(AckMode::OnPr, &alert, Kind::PullRequest),
            (false, String::new())
        );
    }

    #[tokio::test]
    async fn shim_pins_profile_and_blocks_login() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real traceway");
        std::fs::write(&real, "#!/bin/sh\necho \"$@\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = dir.path().join("bin");
        write_shim(&bin, &real, "it's prod", "proj-1").unwrap();
        let shim = bin.join("traceway");

        let out = Cmd::new(&shim)
            .args(["exceptions", "show", "abc", "--project", "other"])
            .run()
            .await
            .unwrap();
        // Our flags come last, so they win over anything the tool passes.
        assert_eq!(
            out.stdout.trim(),
            "exceptions show abc --project other --profile it's prod --project proj-1"
        );

        for blocked in [vec!["login"], vec!["logout"], vec!["projects", "use", "x"]] {
            let out = Cmd::new(&shim).args(&blocked).run().await.unwrap();
            assert_eq!(out.code, 2, "{blocked:?} should be blocked");
            assert!(out.stderr.contains("not available"));
        }
        let out = Cmd::new(&shim)
            .args(["projects", "list"])
            .run()
            .await
            .unwrap();
        assert_eq!(out.code, 0);
    }

    #[tokio::test]
    async fn shim_cannot_be_dodged_with_leading_flags_or_a_separator() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-traceway");
        std::fs::write(&real, "#!/bin/sh\necho \"$@\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = dir.path().join("bin");
        write_shim(&bin, &real, "prod", "proj-1").unwrap();
        let shim = bin.join("traceway");

        // The CLI takes its global flags before the command too, so the
        // command is not always the first argument.
        for blocked in [
            vec!["-o", "json", "logout"],
            vec!["--yes", "login"],
            vec!["--profile", "other", "profiles", "use", "other"],
            vec!["--output=json", "mcp"],
            vec!["--project", "x", "projects", "-o", "json", "use", "x"],
            // `--` ends flag parsing, which would turn the pinned flags
            // into plain arguments and let the tool's own flags win.
            vec!["exceptions", "list", "--project", "other", "--"],
        ] {
            let out = Cmd::new(&shim).args(&blocked).run().await.unwrap();
            assert_eq!(out.code, 2, "{blocked:?} should be blocked");
            assert!(out.stderr.contains("not available"));
        }

        let out = Cmd::new(&shim)
            .args(["-o", "json", "projects", "--fields", "id", "list"])
            .run()
            .await
            .unwrap();
        assert_eq!(
            out.stdout.trim(),
            "-o json projects --fields id list --profile prod --project proj-1"
        );
        // A flag value that happens to be a blocked word is not a command.
        let out = Cmd::new(&shim)
            .args(["exceptions", "list", "--search", "login"])
            .run()
            .await
            .unwrap();
        assert_eq!(out.code, 0);
    }

    #[test]
    fn evidence_stays_inside_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "top secret").unwrap();
        std::fs::write(
            evidence.join("01-query.txt"),
            "$ traceway exceptions show\n{}",
        )
        .unwrap();
        std::fs::write(evidence.join("02-unlisted.txt"), "extra").unwrap();
        std::fs::write(evidence.join("shot.PNG"), b"\x89PNG").unwrap();
        std::fs::write(evidence.join("blob.bin"), b"\x00\x01\x02").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), evidence.join("link.txt"))
            .unwrap();

        let report = AgentReport {
            evidence: vec![
                EvidenceRef {
                    caption: "The failing query".into(),
                    file: "01-query.txt".into(),
                },
                EvidenceRef {
                    caption: "Escape attempt".into(),
                    file: "../secret.txt".into(),
                },
                EvidenceRef {
                    caption: "Screenshot".into(),
                    file: "shot.PNG".into(),
                },
            ],
            ..Default::default()
        };
        let (items, images) = gather_evidence(&evidence, &report);

        let names: Vec<&str> = items
            .iter()
            .map(|e| match e {
                Evidence::Text { name, .. } | Evidence::Image { name, .. } => name.as_str(),
            })
            .collect();
        assert_eq!(names, vec!["01-query.txt", "shot.PNG", "02-unlisted.txt"]);
        assert_eq!(images, vec![evidence.join("shot.PNG")]);
        match &items[0] {
            Evidence::Text {
                caption, content, ..
            } => {
                assert_eq!(caption, "The failing query");
                assert!(content.contains("traceway exceptions show"));
            }
            _ => panic!("expected text"),
        }
        let all = format!("{items:?}");
        assert!(!all.contains("top secret"));
    }
}
