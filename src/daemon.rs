//! The worker loop: poll the sources, decide what needs work, run jobs,
//! record what happened, and shut down cleanly.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::agent::{self, skills};
use crate::config::{AckMode, Config, SourceKind};
use crate::forge::{self, ExistingKind};
use crate::job::{self, JobCtx, JobOutcome, ResolvedProject};
use crate::report::{self, Kind, ReportInput, RunDetails};
use crate::state::{HandledRecord, InstanceLock, Outcome, State, StateStore};
use crate::telemetry;
use crate::traceway::sources::{
    AlertHistorySource, ManualSource, Notification, NotificationSource, PagesSource,
};
use crate::traceway::{MIN_ALERTING_VERSION, Traceway, version_at_least};

#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Handle what is pending now, then exit.
    pub once: bool,
    /// Show what would happen. No coding tool, no push, no PR, no ack.
    pub dry_run: bool,
}

/// Match every configured project to a project the profile can see.
pub async fn resolve_projects(cfg: &Config, tw: &Traceway) -> Result<Vec<ResolvedProject>> {
    let available = tw
        .projects()
        .await
        .context("cannot list Traceway projects. Is the profile logged in?")?;
    let mut resolved: Vec<ResolvedProject> = Vec::new();
    for project in &cfg.projects {
        let wanted = project.traceway_project.trim();
        let found = available.iter().find(|p| p.id == wanted).or_else(|| {
            available
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(wanted))
        });
        let Some(found) = found else {
            let names: Vec<String> = available
                .iter()
                .map(|p| format!("{} ({})", p.name, p.id))
                .collect();
            bail!(
                "Traceway project '{wanted}' was not found in profile '{}'. Available: {}",
                tw.profile,
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            );
        };
        if resolved.iter().any(|r| r.id == found.id) {
            bail!("Traceway project '{}' is configured twice", found.name);
        }
        resolved.push(ResolvedProject {
            id: found.id.clone(),
            name: found.name.clone(),
            repos: project.repos.clone(),
        });
    }
    Ok(resolved)
}

/// The projects of the config, as the shim knows them.
pub fn shim_projects(projects: &[ResolvedProject]) -> Vec<crate::shim::ShimProject> {
    projects
        .iter()
        .map(|p| crate::shim::ShimProject {
            id: p.id.clone(),
            name: p.name.clone(),
        })
        .collect()
}

pub fn build_sources(
    cfg: &Config,
    tw: &Arc<Traceway>,
    projects: &[ResolvedProject],
) -> Vec<Arc<dyn NotificationSource>> {
    let ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let mut sources: Vec<Arc<dyn NotificationSource>> = Vec::new();
    for kind in &cfg.traceway.sources {
        let already = sources.iter().any(|s| s.kind() == *kind);
        if already {
            continue;
        }
        match kind {
            SourceKind::Pages => sources.push(Arc::new(PagesSource::new(
                tw.clone(),
                ids.clone(),
                cfg.traceway.rule_types.clone(),
                cfg.traceway.only_paged_user.clone(),
            ))),
            SourceKind::AlertHistory => sources.push(Arc::new(AlertHistorySource::new(
                tw.clone(),
                ids.clone(),
                cfg.traceway.rule_types.clone(),
                cfg.traceway.alert_history_lookback_minutes,
            ))),
            // Only ever created by the `trigger` command.
            SourceKind::Manual => {}
        }
    }
    sources
}

enum Decision {
    Skip,
    Run { attempt: u32 },
}

struct Daemon {
    ctx: Arc<JobCtx>,
    projects: Vec<ResolvedProject>,
    sources: Vec<Arc<dyn NotificationSource>>,
    opts: RunOptions,
    /// Sources that failed on the last poll, to log an outage only once.
    failing: HashSet<SourceKind>,
}

type JobResult = (Notification, u32, JobOutcome);

impl Daemon {
    fn project(&self, id: &str) -> Option<&ResolvedProject> {
        self.projects.iter().find(|p| p.id == id)
    }

    /// Should this notification start a job right now?
    async fn decide(
        &self,
        source: &Arc<dyn NotificationSource>,
        project: &ResolvedProject,
        n: &Notification,
    ) -> Result<Decision> {
        let cfg = &self.ctx.cfg;
        let record = self.ctx.state.read(|s| s.handled.get(&n.key).cloned());
        let known_uid = record.as_ref().is_some_and(|r| r.uids.contains(&n.uid));
        // Another notification about a key whose last attempt failed is the
        // same work. It continues that attempt count and waits out the same
        // cooldown, instead of starting over as attempt 1 right away. A
        // manual trigger always starts fresh.
        let continues = known_uid
            || (n.source != SourceKind::Manual
                && record.as_ref().is_some_and(|r| {
                    !r.outcome.is_final() && r.attempts < cfg.runtime.max_attempts_per_issue
                }));

        if let (Some(record), true) = (&record, continues) {
            if record.outcome.is_final() {
                return Ok(Decision::Skip);
            }
            if record.attempts >= cfg.runtime.max_attempts_per_issue {
                return Ok(Decision::Skip);
            }
            let cooldown = chrono::Duration::minutes(cfg.runtime.retry_cooldown_minutes as i64);
            if Utc::now() - record.last_attempt < cooldown {
                return Ok(Decision::Skip);
            }
        }

        if !source.accepts(n).await? {
            return Ok(Decision::Skip);
        }

        if !known_uid {
            // A new notification about something already being worked on:
            // an open PR or issue covers it.
            // A fix is a pull request in every repo it changed, which need
            // not include the first one.
            let mut existing = None;
            for repo in &project.repos {
                existing = self
                    .ctx
                    .forge
                    .find_existing(&repo.path, &n.key, &cfg.forge.branch_prefix)
                    .await
                    .context("could not look for an existing PR or issue")?;
                if existing.is_some() {
                    break;
                }
            }
            if let Some(existing) = existing {
                info!(
                    uid = %n.uid, key = %n.key, url = %existing.url,
                    "already covered by an open {}",
                    if existing.kind == ExistingKind::PullRequest { "pull request" } else { "issue" }
                );
                telemetry::poll_event(
                    "notification.covered",
                    &[
                        ("sre.notification.uid", &n.uid),
                        ("sre.job.key", &n.key),
                        ("sre.job.urls", &existing.url),
                    ],
                );
                let should_ack = !self.opts.dry_run
                    && match cfg.traceway.acknowledge {
                        AckMode::OnPr => existing.kind == ExistingKind::PullRequest,
                        AckMode::OnAnyOutcome | AckMode::OnPickup => true,
                        AckMode::Never => false,
                    };
                if should_ack {
                    job::acknowledge(source.as_ref(), n).await;
                }
                self.ctx.state.update(|s| {
                    let entry = s
                        .handled
                        .entry(n.key.clone())
                        .or_insert_with(|| HandledRecord {
                            outcome: Outcome::Covered,
                            urls: Vec::new(),
                            attempts: 0,
                            last_attempt: Utc::now(),
                            uids: Vec::new(),
                            note: String::new(),
                        });
                    entry.outcome = Outcome::Covered;
                    entry.urls = vec![existing.url.clone()];
                    entry.last_attempt = Utc::now();
                    if !entry.uids.contains(&n.uid) {
                        entry.uids.push(n.uid.clone());
                    }
                    s.retries.retain(|_, r| r.key != n.key);
                })?;
                return Ok(Decision::Skip);
            }
        }

        let attempt = match (&record, continues) {
            (Some(record), true) => record.attempts + 1,
            _ => 1,
        };
        Ok(Decision::Run { attempt })
    }

    fn record(&self, n: &Notification, attempt: u32, outcome: &JobOutcome) {
        let cfg = &self.ctx.cfg;
        let will_retry =
            outcome.outcome == Outcome::Failed && attempt < cfg.runtime.max_attempts_per_issue;
        // A failed attempt is retried when its source returns the
        // notification again. Two kinds may never come back: a page this
        // agent acknowledged on pickup is no longer open, and an alert
        // firing ages out of the lookback window. Those are kept in the state.
        let keep_for_retry = will_retry
            && match n.source {
                SourceKind::Pages => cfg.traceway.acknowledge == AckMode::OnPickup,
                SourceKind::AlertHistory => true,
                SourceKind::Manual => false,
            };
        let result = self.ctx.state.update(|s| {
            if keep_for_retry {
                s.retries.insert(n.uid.clone(), n.clone());
            } else if will_retry {
                s.retries.remove(&n.uid);
            } else {
                // Published, or given up on: the key is done.
                s.retries.retain(|_, r| r.key != n.key);
            }
            let entry = s
                .handled
                .entry(n.key.clone())
                .or_insert_with(|| HandledRecord {
                    outcome: outcome.outcome,
                    urls: Vec::new(),
                    attempts: 0,
                    last_attempt: Utc::now(),
                    uids: Vec::new(),
                    note: String::new(),
                });
            entry.outcome = outcome.outcome;
            entry.urls = outcome.urls.clone();
            entry.attempts = attempt;
            entry.last_attempt = Utc::now();
            entry.note = outcome.note.clone();
            if !entry.uids.contains(&n.uid) {
                entry.uids.push(n.uid.clone());
            }
        });
        if let Err(err) = result {
            error!("could not save the state file: {err:#}");
        }
        if outcome.outcome == Outcome::Failed {
            let max = self.ctx.cfg.runtime.max_attempts_per_issue;
            if attempt >= max {
                error!(key = %n.key, "giving up after {attempt} attempt(s): {}", outcome.note);
            } else {
                warn!(
                    key = %n.key,
                    "attempt {attempt} of {max} failed, will retry in about {} minute(s)",
                    self.ctx.cfg.runtime.retry_cooldown_minutes
                );
            }
        }
    }

    /// Dry run: print what a job would be based on, without doing it.
    async fn preview(&self, project: &ResolvedProject, n: &Notification, attempt: u32) {
        let cfg = &self.ctx.cfg;
        let facts = job::collect_facts(&self.ctx.tw, n).await;
        let placeholder = agent::AgentReport {
            status: "fixed".into(),
            key: n.key.clone(),
            title: "(the coding tool writes the title)".into(),
            impact: "_Dry run. The coding tool was not started, so the analysis sections are \
                      placeholders. Everything under \"How Traceway detected it\" is real._"
                .into(),
            ..Default::default()
        };
        let now = Utc::now();
        let run = RunDetails {
            tool_label: cfg.agent.tool.label().to_string(),
            tool_version: self.ctx.agent_version.clone(),
            model: cfg.agent.model.clone().unwrap_or_default(),
            effort: cfg.agent.effort.clone().unwrap_or_default(),
            restricted: cfg.agent.permission_mode == crate::config::PermissionMode::Restricted,
            started_at: now,
            finished_at: now,
            cost_usd: None,
            turns: None,
            attempt,
            ack_note: String::new(),
            notes: vec!["Dry run preview.".into()],
        };
        let body = report::render(&ReportInput {
            kind: Kind::PullRequest,
            notification: n,
            project_name: &project.name,
            server_url: cfg.traceway.server_url(),
            facts: &facts,
            report: &placeholder,
            run: &run,
            evidence: &[],
            diff_stat: "",
            limit: self.ctx.forge.body_limit(),
        });
        let repos: Vec<String> = project
            .repos
            .iter()
            .map(|r| r.path.display().to_string())
            .collect();
        println!("\n================ dry run: {} ================", n.uid);
        println!("key:      {}", n.key);
        println!("source:   {}", n.source.label());
        println!("project:  {} ({})", project.name, project.id);
        println!("repos:    {}", repos.join(", "));
        println!(
            "branch:   {}",
            forge::branch_name(&cfg.forge.branch_prefix, &n.key, "<timestamp>")
        );
        println!(
            "would run {} and then open a PR or an issue.",
            cfg.agent.tool.label()
        );
        println!("---------------- body preview ----------------");
        println!("{body}");
        println!("==============================================\n");
    }

    /// One pass over every source. Starts jobs up to the concurrency limit
    /// and returns how many it started.
    async fn poll_once(
        &mut self,
        jobs: &mut JoinSet<JobResult>,
        in_flight: &mut HashSet<String>,
    ) -> usize {
        let limit = self.ctx.cfg.runtime.max_concurrent_jobs;
        let mut started = 0;

        for source in self.sources.clone() {
            let kind = source.kind();
            let mut notifications = match source.poll().await {
                Ok(list) => {
                    if self.failing.remove(&kind) {
                        info!("the {} source recovered", kind.label());
                        telemetry::poll_event("source.recovered", &[("sre.source", kind.label())]);
                    }
                    list
                }
                Err(err) => {
                    // Log an outage once, then stay quiet until it recovers.
                    if self.failing.insert(kind) {
                        warn!("could not poll the {} source: {err:#}", kind.label());
                        telemetry::poll_error(
                            "SourcePollFailed",
                            &err,
                            &[("sre.source", kind.label())],
                        );
                    } else {
                        debug!("the {} source is still failing: {err:#}", kind.label());
                    }
                    continue;
                }
            };
            // Unfinished work this source no longer returns.
            let retries: Vec<Notification> = self.ctx.state.read(|s| {
                let pending = s.retries.values().filter(|r| r.source == kind);
                pending.cloned().collect()
            });
            for retry in retries {
                if !notifications.iter().any(|n| n.uid == retry.uid) {
                    notifications.push(retry);
                }
            }
            debug!(
                "{} pending {} notification(s)",
                notifications.len(),
                kind.label()
            );

            for n in notifications {
                if in_flight.contains(&n.key) {
                    continue;
                }
                if jobs.len() >= limit {
                    break;
                }
                let Some(project) = self.project(&n.project_id).cloned() else {
                    continue;
                };
                let attempt = match self.decide(&source, &project, &n).await {
                    Ok(Decision::Skip) => continue,
                    Ok(Decision::Run { attempt }) => attempt,
                    Err(err) => {
                        warn!(uid = %n.uid, "could not decide what to do: {err:#}");
                        telemetry::poll_error(
                            "DecideFailed",
                            &err,
                            &[("sre.notification.uid", &n.uid)],
                        );
                        continue;
                    }
                };

                if self.opts.dry_run {
                    self.preview(&project, &n, attempt).await;
                    // Remember it in memory so one dry run shows it once.
                    let _ = self.ctx.state.update(|s| {
                        s.handled.insert(
                            n.key.clone(),
                            HandledRecord {
                                outcome: Outcome::Covered,
                                urls: Vec::new(),
                                attempts: attempt,
                                last_attempt: Utc::now(),
                                uids: vec![n.uid.clone()],
                                note: "dry run".into(),
                            },
                        );
                    });
                    started += 1;
                    continue;
                }

                in_flight.insert(n.key.clone());
                let ctx = self.ctx.clone();
                let source = source.clone();
                telemetry::poll_event(
                    "job.started",
                    &[("sre.notification.uid", &n.uid), ("sre.job.key", &n.key)],
                );
                // The job is a trace of its own that links back to this poll.
                jobs.spawn(telemetry::PollScope::current().spawnable(async move {
                    let outcome = job::run_job(&ctx, &project, source.as_ref(), &n, attempt).await;
                    (n, attempt, outcome)
                }));
                started += 1;
            }
        }
        started
    }
}

/// Run one job by hand for a known issue, instead of waiting for an alert.
#[derive(Debug, Clone)]
pub struct ManualTrigger {
    /// Traceway project id or name. Must be one of the configured projects.
    pub project: String,
    pub issue: String,
}

pub async fn run(cfg: Config, mut opts: RunOptions, manual: Option<ManualTrigger>) -> Result<()> {
    let cfg = Arc::new(cfg);
    std::fs::create_dir_all(&cfg.runtime.work_dir)
        .with_context(|| format!("cannot create {}", cfg.runtime.work_dir.display()))?;
    std::fs::create_dir_all(&cfg.runtime.log_dir)
        .with_context(|| format!("cannot create {}", cfg.runtime.log_dir.display()))?;

    // A dry run reads the real state but never writes it, and may run next
    // to a live daemon.
    let (_lock, state) = if opts.dry_run {
        let seed = StateStore::load(&cfg.runtime.state_file)
            .map(|s| s.read(State::clone))
            .unwrap_or_default();
        (None, StateStore::in_memory(seed))
    } else {
        let lock = InstanceLock::acquire(&cfg.runtime.state_file)?;
        (Some(lock), StateStore::load(&cfg.runtime.state_file)?)
    };
    let state = Arc::new(state);

    let tw = Arc::new(Traceway::new(&cfg.traceway));
    let projects = resolve_projects(&cfg, &tw).await?;
    let traceway_bin = which::which(&cfg.traceway.binary)
        .with_context(|| format!("`{}` is not on PATH", cfg.traceway.binary))?;

    if manual.is_none()
        && cfg.traceway.sources.contains(&SourceKind::AlertHistory)
        && let Ok(version) = tw.version().await
        && !version_at_least(&version, MIN_ALERTING_VERSION)
    {
        warn!(
            "traceway CLI {version} is older than {MIN_ALERTING_VERSION}, so the \
                     alert_history source will not work until it is upgraded"
        );
    }

    let agent = agent::build(&cfg.agent);
    let agent_version = agent.version().await.unwrap_or_default();
    let forge = forge::build(&cfg.forge);
    let traceway_skill = skills::find_traceway_skill(cfg.traceway.skills_dir.as_deref());
    if traceway_skill.is_none() {
        warn!("the Traceway skill was not found. Jobs will fall back to `traceway --help`");
    }

    let sources: Vec<Arc<dyn NotificationSource>> = match &manual {
        Some(trigger) => {
            let wanted = trigger.project.trim();
            let project = projects
                .iter()
                .find(|p| p.id == wanted || p.name.eq_ignore_ascii_case(wanted))
                .with_context(|| {
                    format!("project '{wanted}' is not one of the projects in the config file")
                })?;
            opts.once = true;
            vec![Arc::new(ManualSource::for_issue(
                &project.id,
                &trigger.issue,
            )?)]
        }
        None => build_sources(&cfg, &tw, &projects),
    };
    let ctx = Arc::new(JobCtx {
        cfg: cfg.clone(),
        tw,
        agent,
        forge,
        state: state.clone(),
        traceway_skill,
        agent_version,
        traceway_bin,
        projects: shim_projects(&projects),
    });

    if !opts.dry_run {
        job::report_interrupted(&state);
        let swept = job::sweep_leftovers(&state).await;
        if swept > 0 {
            info!("cleaned up {swept} job(s) left behind by an earlier run");
        }
        if let Ok(pruned) = state.prune(90)
            && pruned > 0
        {
            debug!("dropped {pruned} old record(s) from the state file");
        }
    }

    let mut daemon = Daemon {
        ctx,
        projects,
        sources,
        opts,
        failing: HashSet::new(),
    };

    let names: Vec<String> = daemon
        .projects
        .iter()
        .map(|p| format!("{} -> {} repo(s)", p.name, p.repos.len()))
        .collect();
    info!(
        tool = cfg.agent.tool.label(),
        model = cfg.agent.model.as_deref().unwrap_or("default"),
        effort = cfg.agent.effort.as_deref().unwrap_or("default"),
        sources = ?daemon.sources.iter().map(|s| s.kind()).collect::<Vec<_>>(),
        "{} {}: {}",
        if manual.is_some() {
            "running one manual job against".to_string()
        } else {
            format!("polling every {}s,", cfg.traceway.poll_interval_seconds)
        },
        cfg.traceway.server_url(),
        names.join("; ")
    );

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    // The supervisor sends this once an update is installed.
    let mut sigusr1 = signal(SignalKind::user_defined1())?;
    let mut draining = false;
    let mut jobs: JoinSet<JobResult> = JoinSet::new();
    let mut in_flight: HashSet<String> = HashSet::new();
    let interval = Duration::from_secs(cfg.traceway.poll_interval_seconds);
    let parent_gone = crate::supervisor::supervisor_gone();
    tokio::pin!(parent_gone);

    loop {
        if draining {
            // No new work. What is running is allowed to finish, so an
            // update never costs a job.
            if jobs.is_empty() {
                info!("no job is running, exiting so the update can start");
                return Ok(());
            }
        } else {
            // A poll cycle is exported only when it did something, failed,
            // or a heartbeat is due. See `telemetry::scope`.
            let poll = telemetry::begin_poll();
            let started = poll.run(daemon.poll_once(&mut jobs, &mut in_flight)).await;
            poll.finish(started);

            if opts.once && jobs.is_empty() && (started == 0 || opts.dry_run) {
                break;
            }
        }

        tokio::select! {
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down");
                shutdown(&mut jobs, &state).await;
                return Ok(());
            }
            _ = sigint.recv() => {
                info!("interrupted, shutting down");
                shutdown(&mut jobs, &state).await;
                return Ok(());
            }
            _ = sigusr1.recv(), if !draining => {
                info!(
                    "an update is installed. Taking no new work and letting {} running job(s) finish",
                    jobs.len()
                );
                draining = true;
            }
            _ = &mut parent_gone => {
                // Without this, a killed supervisor would leave an orphan
                // worker holding the lock while its replacement cannot start.
                warn!("the supervisor is gone, shutting down so a new one can take over");
                shutdown(&mut jobs, &state).await;
                return Ok(());
            }
            Some(joined) = jobs.join_next(), if !jobs.is_empty() => {
                match joined {
                    Ok((n, attempt, outcome)) => {
                        in_flight.remove(&n.key);
                        daemon.record(&n, attempt, &outcome);
                    }
                    Err(err) => {
                        // A panic inside a job. The key stays in flight until
                        // restart, which the supervisor takes care of.
                        error!("a job crashed: {err}");
                        if jobs.is_empty() {
                            in_flight.clear();
                        }
                    }
                }
            }
            _ = tokio::time::sleep(interval), if !opts.once || !jobs.is_empty() => {}
        }
    }

    if opts.once {
        info!("nothing left to do, exiting");
    }
    Ok(())
}

/// Stop running jobs and remove their worktrees before exiting.
async fn shutdown(jobs: &mut JoinSet<JobResult>, state: &StateStore) {
    if !jobs.is_empty() {
        warn!("stopping {} running job(s)", jobs.len());
        jobs.abort_all();
        while jobs.join_next().await.is_some() {}
    }
    let swept = job::sweep_leftovers(state).await;
    if swept > 0 {
        info!("removed the worktrees of {swept} interrupted job(s)");
    }
}
