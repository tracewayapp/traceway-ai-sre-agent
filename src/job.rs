//! One notification, end to end: collect facts, make worktrees, run the
//! coding tool, publish a PR or an issue, acknowledge, and clean up.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use tracing::{error, info, warn};

use crate::agent::prompt::{self, IncidentsInfo, PromptInput, WorktreeInfo};
use crate::agent::{AgentReport, AgentRequest, AgentRun, CodingAgent, skills};
use crate::config::{
    AckMode, Config, EvidenceImages, EvidenceMode, PermissionMode, RepoConfig, SourceKind, home_dir,
};
use crate::forge::{Forge, IssueRequest, PrRequest, branch_name};
use crate::git;
use crate::incident::{self, KnownIncident};
use crate::redact::{self, Scrubber};
use crate::report::{self, CommentInput, Evidence, Facts, Kind, ReportInput, RunDetails};
use crate::state::{
    ActiveJob, ActiveWorktree, Incident, IncidentStatus, Outcome, StateStore, same_url,
};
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
    /// Every project of the config. A job's tool may read all of them.
    pub projects: Vec<crate::shim::ShimProject>,
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub outcome: Outcome,
    pub urls: Vec<String>,
    pub note: String,
    /// Uids of alerts the coding tool found unrelated to the rest of the
    /// job. They are investigated again, each on its own.
    pub unrelated: Vec<String>,
}

pub(crate) struct Worktree {
    pub(crate) repo: RepoConfig,
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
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

/// What the coding tool gets on its PATH for one job, and who watches it.
pub(crate) struct Access<'a> {
    /// Also give the tool `traceway-write`.
    pub write: bool,
    /// Where the transcript goes. `None` writes none.
    pub transcript_path: Option<&'a Path>,
    /// `traceway` commands to let through although a job refuses them.
    pub allow_cli: &'a [String],
}

/// Put the job's commands into `bin_dir` and say how the run is observed:
/// the pinned `traceway`, `traceway-write` when the job may write, and
/// `ask-operator` when a hook answers questions. Calls are recorded when a
/// transcript or a hook wants them.
pub(crate) fn install_access(
    ctx: &JobCtx,
    job_dir: &Path,
    bin_dir: &Path,
    project_id: &str,
    job: crate::observe::JobIdent,
    access: &Access,
) -> Result<crate::observe::ObserveSpec> {
    use crate::observe::{HookEvent, ObserveSpec, listens, shim_wait_seconds};
    use crate::shim::{self, AskSpec, ShimSpec};

    let cfg = &ctx.cfg;
    let hooks = cfg.hooks.clone();
    let asks = listens(&hooks, HookEvent::Question);
    let records = access.transcript_path.is_some() || listens(&hooks, HookEvent::TracewayCall);
    let spool = (records || asks).then(|| job_dir.join("spool"));
    let call_spool = if records { spool.clone() } else { None };
    // A shim always waits until its call is in the transcript, so the call
    // is written before the tool call that ran it ends. Without hooks that
    // takes one tick of the observer.
    let wait_seconds = shim_wait_seconds(&hooks, HookEvent::TracewayCall).max(5);

    shim::install(
        bin_dir,
        &ShimSpec {
            name: "traceway".into(),
            real: ctx.traceway_bin.clone(),
            profile: Some(cfg.traceway.profile.clone()),
            project: project_id.to_string(),
            projects: ctx.projects.clone(),
            spool: call_spool.clone(),
            wait_seconds,
            allow: access.allow_cli.to_vec(),
        },
    )?;
    if access.write {
        let real = which::which(&cfg.traceway.write_binary)
            .with_context(|| format!("`{}` is not on PATH", cfg.traceway.write_binary))?;
        shim::install(
            bin_dir,
            &ShimSpec {
                name: "traceway-write".into(),
                real,
                profile: cfg.traceway.write_profile.clone(),
                project: project_id.to_string(),
                projects: ctx.projects.clone(),
                spool: call_spool,
                wait_seconds,
                allow: Vec::new(),
            },
        )?;
    }
    if asks && let Some(spool) = &spool {
        shim::install_ask(
            bin_dir,
            &AskSpec {
                spool: spool.clone(),
                wait_seconds: shim_wait_seconds(&hooks, HookEvent::Question),
            },
        )?;
    }
    Ok(ObserveSpec {
        transcript_path: access.transcript_path.map(Path::to_path_buf),
        hooks,
        spool,
        job,
    })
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

pub(crate) fn register_active(ctx: &JobCtx, job_id: &str, key: &str, job_dir: &Path) -> Result<()> {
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

pub(crate) async fn create_worktrees(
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
pub(crate) fn carries_telemetry_token(path: &Path) -> bool {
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

/// One alert of a job, with the source that raised it. The source is what
/// acknowledges it.
#[derive(Clone)]
pub struct JobAlert {
    pub source: Arc<dyn NotificationSource>,
    pub n: Notification,
}

/// Run one job for a group of alerts. The first alert names the job: its
/// key is the branch and the title marker, its details head the report.
pub async fn run_job(
    ctx: &JobCtx,
    project: &ResolvedProject,
    alerts: &[JobAlert],
    attempt: u32,
) -> JobOutcome {
    // One trace per job. The job runs inside it, so its log lines carry the
    // trace id and its subprocesses become child spans.
    let n = &alerts[0].n;
    let started = Utc::now();
    let job_id = format!("{}-{}", n.key, started.format("%Y%m%d%H%M%S"));
    let trace = telemetry::start_job(ctx, project, n, &job_id, attempt);
    trace
        .run(run_job_traced(
            ctx, project, alerts, attempt, started, &trace,
        ))
        .await
}

async fn run_job_traced(
    ctx: &JobCtx,
    project: &ResolvedProject,
    alerts: &[JobAlert],
    attempt: u32,
    started: DateTime<Utc>,
    trace: &telemetry::JobScope,
) -> JobOutcome {
    let n = &alerts[0].n;
    let stamp = started.format("%Y%m%d%H%M%S").to_string();
    let job_id = format!("{}-{stamp}", n.key);
    let job_dir = ctx.cfg.runtime.work_dir.join(&job_id);
    let final_attempt = attempt >= ctx.cfg.runtime.max_attempts_per_issue;

    info!(job = %job_id, uid = %n.uid, alerts = alerts.len(), attempt, "starting job");
    telemetry::job_attr("sre.job.alerts", alerts.len() as i64);
    let result = run_inner(
        ctx,
        project,
        alerts,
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
            trace.finish(match outcome.outcome {
                Outcome::PrOpened => "pr",
                Outcome::Connected => "connected",
                Outcome::Withheld => "withheld",
                _ => "issue",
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
                unrelated: Vec::new(),
            }
        }
    }
}

/// Hosts whose links keep their query strings through redaction: the
/// Traceway server the agent links to, and the code host.
pub(crate) fn keep_query_hosts(cfg: &Config) -> Vec<String> {
    let mut hosts = vec!["github.com".to_string()];
    let url = cfg.traceway.server_url();
    if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
        let host = rest.split(['/', ':']).next().unwrap_or_default();
        if !host.is_empty() {
            hosts.push(host.to_string());
        }
    }
    hosts
}

/// The incidents the coding tool is shown: the agent's issues and pull
/// requests in every repo of the project, joined with what the state knows.
/// Fails only when no repo could be listed.
async fn load_known_incidents(
    ctx: &JobCtx,
    project: &ResolvedProject,
    job_keys: &[String],
) -> Result<Vec<KnownIncident>> {
    let cfg = &ctx.cfg;
    let mut items = Vec::new();
    let mut failures = Vec::new();
    for repo in &project.repos {
        match ctx
            .forge
            .list_agent_work(&repo.path, &cfg.forge.labels, 100)
            .await
        {
            Ok(found) => items.extend(found),
            Err(err) => failures.push(format!("{}: {err:#}", repo.name())),
        }
    }
    if !failures.is_empty() && failures.len() == project.repos.len() {
        bail!("{}", failures.join("; "));
    }
    for failure in &failures {
        warn!("could not list earlier incidents in {failure}");
    }
    let tracked: Vec<Incident> = ctx.state.read(|s| {
        s.incidents
            .values()
            .filter(|inc| inc.project_id == project.id)
            .cloned()
            .collect()
    });
    Ok(incident::known_incidents(
        &items,
        &tracked,
        job_keys,
        Utc::now(),
        cfg.incidents.history_days,
        cfg.incidents.history_limit,
    ))
}

/// The distinct work keys of some alerts, in order.
fn keys_of<'a>(alerts: impl IntoIterator<Item = &'a Notification>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for n in alerts {
        if !keys.contains(&n.key) {
            keys.push(n.key.clone());
        }
    }
    keys
}

/// Record a new incident for what this job published.
fn open_incident(
    ctx: &JobCtx,
    job_id: &str,
    project: &ResolvedProject,
    title: &str,
    urls: &[String],
    linked: &[Notification],
) {
    let now = Utc::now();
    let incident = Incident {
        project_id: project.id.clone(),
        title: report::one_line(title, 120),
        urls: urls.to_vec(),
        keys: keys_of(linked),
        opened_at: now,
        last_seen: linked
            .iter()
            .filter_map(|n| n.created_at)
            .max()
            .unwrap_or(now),
        alerts: linked.len() as u32,
        status: IncidentStatus::Open,
        pending: Vec::new(),
        last_comment_at: Some(now),
    };
    if let Err(err) = ctx.state.update(|s| {
        s.incidents.insert(job_id.to_string(), incident);
    }) {
        warn!("could not record the incident: {err:#}");
    }
}

/// Tie alerts to an incident the agent reported earlier, and record any
/// pull requests opened for it.
fn link_incident(
    ctx: &JobCtx,
    job_id: &str,
    project: &ResolvedProject,
    target: &KnownIncident,
    linked: &[Notification],
    new_urls: &[String],
) {
    let now = Utc::now();
    let last = linked
        .iter()
        .filter_map(|n| n.created_at)
        .max()
        .unwrap_or(now);
    let result = ctx.state.update(|s| {
        let id = s
            .incident_by_url(&target.url)
            .map(|(id, _)| id)
            .unwrap_or_else(|| format!("{job_id}-linked"));
        let entry = s.incidents.entry(id).or_insert_with(|| Incident {
            project_id: project.id.clone(),
            title: target.title.clone(),
            urls: vec![target.url.clone()],
            keys: target.keys.clone(),
            opened_at: now,
            last_seen: last,
            alerts: target.alerts_tied_to_it,
            status: target.state,
            pending: Vec::new(),
            last_comment_at: Some(now),
        });
        for key in keys_of(linked) {
            if !entry.keys.contains(&key) {
                entry.keys.push(key);
            }
        }
        for url in new_urls {
            if !entry.urls.iter().any(|u| same_url(u, url)) {
                entry.urls.push(url.clone());
            }
        }
        if !new_urls.is_empty() {
            entry.status = IncidentStatus::Open;
        }
        entry.last_seen = entry.last_seen.max(last);
        entry.alerts += linked.len() as u32;
        entry.last_comment_at = Some(now);
    });
    if let Err(err) = result {
        warn!("could not record the incident: {err:#}");
    }
}

/// Keep a body that still held a secret where a person can look at it, and
/// publish nothing.
fn withhold(ctx: &JobCtx, job_id: &str, what: &str, body: &str) -> JobOutcome {
    let path = ctx
        .cfg
        .runtime
        .log_dir
        .join(format!("{job_id}-withheld.md"));
    let _ = std::fs::create_dir_all(&ctx.cfg.runtime.log_dir);
    if let Err(err) = std::fs::write(&path, telemetry::redact(body).as_bytes()) {
        warn!("could not save the withheld report: {err}");
    }
    let note = format!(
        "nothing was published: the report still held a {what} after redaction. It was saved to {}",
        path.display()
    );
    error!(job = %job_id, "{note}");
    telemetry::agent_rejected("ReportWithheld", &note);
    JobOutcome {
        outcome: Outcome::Withheld,
        urls: Vec::new(),
        note,
        unrelated: Vec::new(),
    }
}

/// Copy the evidence next to the job logs, since the job folder is removed
/// and the files are not published.
fn keep_evidence(dir: &Path, log_dir: &Path, job_id: &str) -> Option<PathBuf> {
    let target = log_dir.join(format!("{job_id}-evidence"));
    let entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .collect();
    if entries.is_empty() {
        return None;
    }
    std::fs::create_dir_all(&target).ok()?;
    for entry in entries.into_iter().take(MAX_EVIDENCE_FILES) {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_file() {
            let _ = std::fs::copy(entry.path(), target.join(entry.file_name()));
        }
    }
    Some(target)
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    ctx: &JobCtx,
    project: &ResolvedProject,
    alerts: &[JobAlert],
    attempt: u32,
    final_attempt: bool,
    job_id: &str,
    job_dir: &Path,
    started: DateTime<Utc>,
) -> Result<JobOutcome> {
    let cfg = &ctx.cfg;
    let n = &alerts[0].n;
    telemetry::phase("collect_facts");
    let mut facts = collect_facts(&ctx.tw, n).await;

    let mut pickup_ack = String::new();
    if cfg.traceway.acknowledge == AckMode::OnPickup {
        for alert in alerts {
            if alert.n.source == SourceKind::Pages {
                // Once acknowledged, the page is no longer in the open list
                // the source polls. Remember it first, so a job that fails
                // or is interrupted after this point is still picked up again.
                ctx.state.update(|s| {
                    s.retries.insert(alert.n.uid.clone(), alert.n.clone());
                })?;
            }
            let note = acknowledge(alert.source.as_ref(), &alert.n).await;
            if alert.n.uid == n.uid {
                pickup_ack = note;
            }
        }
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
    let observe = install_access(
        ctx,
        job_dir,
        &bin_dir,
        &n.project_id,
        crate::observe::JobIdent {
            id: job_id.to_string(),
            key: n.key.clone(),
            project_id: n.project_id.clone(),
        },
        &Access {
            write: false,
            transcript_path: None,
            allow_cli: &[],
        },
    )?;
    let bundle = skills::install(job_dir, ctx.traceway_skill.as_deref(), &[])?;

    // What the agent already reported, so the coding tool can tie these
    // alerts to it instead of reporting the same problem again.
    telemetry::phase("incidents");
    let all_alerts: Vec<Notification> = alerts.iter().map(|a| a.n.clone()).collect();
    let job_keys = keys_of(&all_alerts);
    let incidents_path = job_dir.join("incidents.json");
    let mut notes: Vec<String> = Vec::new();
    let known = match load_known_incidents(ctx, project, &job_keys).await {
        Ok(known) => {
            if !known.is_empty() {
                incident::write_known_incidents(&incidents_path, &known)?;
            }
            Some(known)
        }
        Err(err) => {
            warn!(job = %job_id, "could not list the incidents reported earlier: {err:#}");
            notes.push(
                "The incidents reported earlier could not be listed, so the coding tool could \
                 not check whether this is one of them."
                    .to_string(),
            );
            None
        }
    };
    let known_list: &[KnownIncident] = known.as_deref().unwrap_or(&[]);
    let incidents_info = match &known {
        Some(list) if !list.is_empty() => IncidentsInfo::File {
            path: &incidents_path,
            count: list.len(),
            days: cfg.incidents.history_days,
        },
        Some(_) => IncidentsInfo::None,
        None => IncidentsInfo::Unavailable,
    };

    let restricted = cfg.agent.permission_mode == PermissionMode::Restricted;
    let infos: Vec<WorktreeInfo> = worktrees
        .iter()
        .map(|w| WorktreeInfo {
            name: w.repo.name(),
            path: w.path.clone(),
            allowed_commands: w.repo.allowed_commands.clone(),
        })
        .collect();
    let others = other_projects(ctx, &n.project_id);
    let prompt_text = prompt::build(&PromptInput {
        notification: n,
        server_url: cfg.traceway.server_url(),
        worktrees: &infos,
        evidence_dir: &evidence_dir,
        bundle: &bundle,
        restricted,
        other_projects: &others,
        alerts: &all_alerts,
        incidents: incidents_info,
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
        answer_schema: None,
        observe,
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

    let (mut agent_report, cost_usd, turns) = match (run, agent_error) {
        (
            Some(AgentRun {
                report,
                cost_usd,
                turns,
                session_id,
                denied_commands,
                ..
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
    // The incident the tool tied the alerts to must be one it was shown.
    let mut target: Option<KnownIncident> = None;
    if !agent_report.incident.trim().is_empty() {
        match incident::find_known(known_list, &agent_report.incident) {
            Some(known) => target = Some(known.clone()),
            None => notes.push(format!(
                "The coding tool tied these alerts to `{}`, which is not one of the incidents \
                 it was shown, so they were reported as a new incident.",
                report::one_line(&agent_report.incident, 120).replace('`', "'")
            )),
        }
    }
    if agent_report.is_connected() && target.is_none() {
        agent_report.status = "not_fixed".into();
    }
    // Alerts with another cause run again on their own. The alert the job
    // is named after always stays.
    let mut unrelated: Vec<String> = Vec::new();
    for uid in &agent_report.unrelated_alerts {
        if uid != &n.uid && alerts.iter().any(|a| &a.n.uid == uid) && !unrelated.contains(uid) {
            unrelated.push(uid.clone());
        }
    }
    let linked: Vec<&JobAlert> = alerts
        .iter()
        .filter(|a| !unrelated.contains(&a.n.uid))
        .collect();
    if !unrelated.is_empty() {
        info!(job = %job_id, "{} alert(s) will be investigated on their own", unrelated.len());
    }
    telemetry::job_attr("sre.job.connected", target.is_some());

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
    // Without a fix, alerts tied to a known incident become a comment there.
    let comment_only = !fixed && target.is_some();

    let (mut evidence, images) = gather_evidence(&evidence_dir, &agent_report);
    let kind = if fixed {
        Kind::PullRequest
    } else {
        Kind::Issue
    };
    // A comment acknowledges the way the incident it lands on would.
    let ack_kind = match &target {
        Some(t) if comment_only && t.is_pull_request => Kind::PullRequest,
        _ => kind,
    };
    // The page of the group, when one of its alerts opened one.
    let paged = linked
        .iter()
        .map(|a| &a.n)
        .find(|a| a.source == SourceKind::Pages && a.page_id.is_some())
        .unwrap_or(n);
    let (_, mut ack_note) = ack_plan(cfg.traceway.acknowledge, paged, ack_kind);
    if !pickup_ack.is_empty() {
        ack_note = format!("{pickup_ack} (on pickup)");
    }

    // Everything from production or from the tool is redacted before it is
    // shown anywhere, the stack trace and the alert subjects included.
    telemetry::phase("redact");
    let mut scrubber = Scrubber::new(&cfg.redact, &keep_query_hosts(cfg))
        .map_err(|err| anyhow::anyhow!("redact: {err}"))?;
    let mut shown: Vec<Notification> = linked.iter().map(|a| a.n.clone()).collect();
    report::scrub_inputs(
        &mut scrubber,
        &mut agent_report,
        &mut evidence,
        &mut shown,
        &mut facts,
    );
    telemetry::job_attr("sre.job.redacted", scrubber.total() as i64);
    let kept_at = if cfg.forge.evidence == EvidenceMode::Summary {
        keep_evidence(&evidence_dir, &cfg.runtime.log_dir, job_id)
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };

    telemetry::phase("publish");
    telemetry::job_attr("sre.job.fixed", fixed);
    telemetry::job_attr(
        "sre.job.changed_files",
        changed.iter().map(|(_, files)| files.len()).sum::<usize>() as i64,
    );
    // Images need a public home before the body can embed them.
    if !comment_only
        && !images.is_empty()
        && cfg.forge.evidence_images == EvidenceImages::AssetsBranch
    {
        let target_wt = changed.first().map(|(wt, _)| *wt).unwrap_or(primary);
        match ctx
            .forge
            .upload_assets(
                &target_wt.repo.path,
                &target_wt.repo.remote,
                job_id,
                &images,
            )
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

    // A note can quote a command the tool tried, headers and tokens included.
    let notes: Vec<String> = notes.iter().map(|note| scrubber.scrub(note)).collect();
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
        redacted: scrubber.summary(),
        notes,
    };
    let shown_n = &shown[0];
    let title = report::title(kind, &agent_report, shown_n);
    let linked_n: Vec<Notification> = linked.iter().map(|a| a.n.clone()).collect();
    let mut urls = Vec::new();

    let outcome = if comment_only {
        let target = target.as_ref().expect("a comment has a target");
        let body = report::render_incident_comment(&CommentInput {
            alerts: &shown,
            report: &agent_report,
            run: &run_details,
            facts: &facts,
            server_url: cfg.traceway.server_url(),
            pull_requests: &[],
            limit: ctx.forge.body_limit(),
        });
        if let Some(what) = redact::find_secret(&body) {
            return Ok(withhold(ctx, job_id, what, &body));
        }
        ctx.forge
            .comment(&primary.repo.path, &target.url, &telemetry::redact(&body))
            .await?;
        info!(job = %job_id, url = %target.url, "tied the alerts to a known incident");
        link_incident(ctx, job_id, project, target, &linked_n, &[]);
        urls.push(target.url.clone());
        Outcome::Connected
    } else if fixed {
        let message = report::commit_message(&agent_report, shown_n);
        let mut ready: Vec<(&Worktree, String)> = Vec::new();
        for (wt, _) in &changed {
            git::commit_all(&wt.path, &message).await?;
            let stat = git::last_commit_stat(&wt.path).await;
            let body = report::render(&ReportInput {
                kind,
                notification: shown_n,
                project_name: &project.name,
                server_url: cfg.traceway.server_url(),
                facts: &facts,
                report: &agent_report,
                run: &run_details,
                evidence: &evidence,
                diff_stat: &stat,
                limit: ctx.forge.body_limit(),
                alerts: &shown,
                incident: target.as_ref().map(|t| t.url.as_str()),
                evidence_mode: cfg.forge.evidence,
                evidence_kept_at: &kept_at,
            });
            if let Some(what) = redact::find_secret(&body) {
                return Ok(withhold(ctx, job_id, what, &body));
            }
            ready.push((*wt, body));
        }
        // Push every repo before opening any PR, so a push failure leaves
        // no half-published fix behind.
        for (wt, _) in &ready {
            git::push(&wt.repo.path, &wt.repo.remote, &wt.branch, &wt.branch).await?;
            info!(job = %job_id, repo = %wt.repo.name(), branch = %wt.branch, "pushed");
        }
        for (wt, body) in &ready {
            let url = ctx
                .forge
                .open_pr(
                    &wt.path,
                    &PrRequest {
                        branch: wt.branch.clone(),
                        base: wt.repo.base_branch.clone(),
                        title: title.clone(),
                        body: telemetry::redact(body).into_owned(),
                        draft: cfg.forge.draft_prs,
                        labels: cfg.forge.labels.clone(),
                        reviewers: cfg.forge.reviewers.clone(),
                    },
                )
                .await?;
            info!(job = %job_id, %url, "opened pull request");
            urls.push(url);
        }
        match &target {
            Some(target) => {
                let body = report::render_incident_comment(&CommentInput {
                    alerts: &shown,
                    report: &agent_report,
                    run: &run_details,
                    facts: &facts,
                    server_url: cfg.traceway.server_url(),
                    pull_requests: &urls,
                    limit: ctx.forge.body_limit(),
                });
                // The pull request is out. A comment that fails only costs
                // the link on the incident.
                if redact::find_secret(&body).is_none()
                    && let Err(err) = ctx
                        .forge
                        .comment(&primary.repo.path, &target.url, &telemetry::redact(&body))
                        .await
                {
                    warn!(job = %job_id, "could not comment on {}: {err:#}", target.url);
                }
                link_incident(ctx, job_id, project, target, &linked_n, &urls);
            }
            None => open_incident(ctx, job_id, project, &agent_report.title, &urls, &linked_n),
        }
        Outcome::PrOpened
    } else {
        let body = report::render(&ReportInput {
            kind,
            notification: shown_n,
            project_name: &project.name,
            server_url: cfg.traceway.server_url(),
            facts: &facts,
            report: &agent_report,
            run: &run_details,
            evidence: &evidence,
            diff_stat: "",
            limit: ctx.forge.body_limit(),
            alerts: &shown,
            incident: None,
            evidence_mode: cfg.forge.evidence,
            evidence_kept_at: &kept_at,
        });
        if let Some(what) = redact::find_secret(&body) {
            return Ok(withhold(ctx, job_id, what, &body));
        }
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
        open_incident(ctx, job_id, project, &agent_report.title, &urls, &linked_n);
        Outcome::IssueOpened
    };

    let to_ack: Vec<&&JobAlert> = linked
        .iter()
        .filter(|a| ack_plan(cfg.traceway.acknowledge, &a.n, ack_kind).0)
        .collect();
    if !to_ack.is_empty() {
        telemetry::phase("acknowledge");
        for alert in to_ack {
            acknowledge(alert.source.as_ref(), &alert.n).await;
        }
    }

    Ok(JobOutcome {
        outcome,
        urls,
        note: report::one_line(&agent_report.title, 120),
        unrelated,
    })
}

/// The projects of the config other than the job's own.
pub(crate) fn other_projects(ctx: &JobCtx, project_id: &str) -> Vec<crate::shim::ShimProject> {
    ctx.projects
        .iter()
        .filter(|p| p.id != project_id)
        .cloned()
        .collect()
}

/// Where the read CLI keeps its tokens.
pub(crate) fn traceway_state_dir() -> PathBuf {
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
