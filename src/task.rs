//! One task the operator describes, run the way a fix job runs: fresh
//! worktrees of the project's repos, the pinned `traceway` command, the
//! Traceway skill and the configured coding tool, model and permissions.
//!
//! A task publishes nothing. No commit, no push, no pull request, no issue
//! and no acknowledgement. What it produced is written to the folder named
//! with `--out`:
//!
//! - `answer.json`: the tool's final answer, shaped by `--answer-schema`.
//! - `transcript.jsonl`: what the tool did, step by step. See `transcript`.
//! - `changes/<repo>.patch`: the uncommitted changes it left in a worktree.
//! - `evidence/`: the files it saved in the evidence folder.
//! - `coding-tool.log`: the tool's raw output.
//! - `result.json`: how the run ended, and with which tool and model.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::agent::prompt::{self, TaskPromptInput, WorktreeInfo};
use crate::agent::{self, AgentRequest, skills};
use crate::config::{Config, PermissionMode, SourceKind};
use crate::daemon::{resolve_projects, shim_projects};
use crate::forge;
use crate::git;
use crate::job::{self, Access, JobCtx, ResolvedProject, Worktree};
use crate::observe::{HookEvent, JobIdent, listens};
use crate::state::{InstanceLock, StateStore};
use crate::telemetry;
use crate::traceway::Traceway;
use crate::traceway::sources::Notification;

const MAX_EVIDENCE_FILES: usize = 50;
const MAX_EVIDENCE_BYTES: u64 = 5 * 1024 * 1024;

pub struct TaskOptions {
    /// Traceway project id or name, as written in the config file.
    pub project: String,
    /// File holding the task. `-` reads standard input.
    pub prompt_file: PathBuf,
    /// JSON Schema the final answer has to match.
    pub answer_schema: Option<PathBuf>,
    /// Folder the results are written to.
    pub out: PathBuf,
    /// Give the tool `traceway-write`, so the task may change Traceway.
    pub write: bool,
    /// More skill folders (each with a SKILL.md) to hand to the tool.
    pub skills: Vec<PathBuf>,
    /// `traceway` commands to let through although a job refuses them.
    pub allow_cli: Vec<String>,
    /// Print the prompt and stop. The coding tool is not started.
    pub dry_run: bool,
}

/// What the answer looks like when no schema is given.
fn default_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["answer"],
        "properties": {
            "answer": {"type": "string", "description": "Your answer to the task, in Markdown"}
        }
    })
}

fn read_task(path: &Path) -> Result<String> {
    let text = if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("cannot read the task from standard input")?;
        text
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the task from {}", path.display()))?
    };
    if text.trim().is_empty() {
        bail!("the task is empty");
    }
    Ok(text)
}

fn read_schema(path: Option<&Path>) -> Result<Value> {
    let Some(path) = path else {
        return Ok(default_schema());
    };
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the answer schema {}", path.display()))?;
    let schema: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        bail!(
            "the answer schema in {} must describe an object (\"type\": \"object\")",
            path.display()
        );
    }
    Ok(schema)
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    // The tool can read files, the config with the telemetry token included.
    let text = telemetry::redact(&text);
    std::fs::write(path, format!("{text}\n"))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The notification a task stands for in telemetry and in the state file.
fn task_notification(project_id: &str, key: &str, started: DateTime<Utc>) -> Notification {
    Notification {
        uid: format!("task:{key}"),
        key: key.to_string(),
        source: SourceKind::Manual,
        project_id: project_id.to_string(),
        page_id: None,
        rule_id: None,
        rule_name: String::new(),
        rule_type: "task".to_string(),
        severity: String::new(),
        subject: String::new(),
        body: String::new(),
        url: String::new(),
        created_at: Some(started),
        issue_hash: None,
        occurrence_id: None,
        occurred_at: None,
    }
}

/// Copy what the tool saved in the evidence folder next to the answer.
fn copy_evidence(from: &Path, to: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    let mut copied = Vec::new();
    for name in names.into_iter().take(MAX_EVIDENCE_FILES) {
        let source = from.join(&name);
        // symlink_metadata, so a link out of the folder is never followed.
        let Ok(meta) = std::fs::symlink_metadata(&source) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_EVIDENCE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&source) else {
            continue;
        };
        if telemetry::contains_secret(&bytes) {
            continue;
        }
        if copied.is_empty() && std::fs::create_dir_all(to).is_err() {
            break;
        }
        if std::fs::write(to.join(&name), bytes).is_ok() {
            copied.push(name);
        }
    }
    copied
}

/// Write one patch per repo the tool changed. A change that carries the
/// telemetry token is dropped, like a fix job drops it.
async fn collect_changes(worktrees: &[Worktree], out: &Path) -> Result<(Vec<Value>, Vec<String>)> {
    let mut repos = Vec::new();
    let mut notes = Vec::new();
    for wt in worktrees {
        let files = git::changed_files(&wt.path).await?;
        if files.is_empty() {
            continue;
        }
        let name = wt.repo.name();
        if files
            .iter()
            .any(|file| job::carries_telemetry_token(&wt.path.join(file)))
        {
            notes.push(format!(
                "The coding tool wrote this agent's telemetry token into a file in {name}, so \
                 its changes there were discarded."
            ));
            continue;
        }
        let patch = git::patch_of_changes(&wt.path).await?;
        let dir = out.join("changes");
        std::fs::create_dir_all(&dir)?;
        let file = format!("{name}.patch");
        std::fs::write(dir.join(&file), patch)
            .with_context(|| format!("cannot write the patch for {name}"))?;
        repos.push(json!({
            "name": name,
            "path": wt.repo.path,
            "base_branch": wt.repo.base_branch,
            "patch": format!("changes/{file}"),
            "files": files,
        }));
    }
    Ok((repos, notes))
}

/// Run the task. `Ok(true)` when the tool answered, `Ok(false)` when it did
/// not: `result.json` says why.
pub async fn run(cfg: Config, opts: TaskOptions) -> Result<bool> {
    let task = read_task(&opts.prompt_file)?;
    let schema = read_schema(opts.answer_schema.as_deref())?;
    let cfg = Arc::new(cfg);

    std::fs::create_dir_all(&cfg.runtime.work_dir)
        .with_context(|| format!("cannot create {}", cfg.runtime.work_dir.display()))?;
    std::fs::create_dir_all(&cfg.runtime.log_dir)
        .with_context(|| format!("cannot create {}", cfg.runtime.log_dir.display()))?;
    std::fs::create_dir_all(&opts.out)
        .with_context(|| format!("cannot create {}", opts.out.display()))?;
    let out = opts
        .out
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", opts.out.display()))?;

    // Like `trigger`, a task takes the place of the worker while it runs.
    let _lock = InstanceLock::acquire(&cfg.runtime.state_file)?;
    let state = Arc::new(StateStore::load(&cfg.runtime.state_file)?);

    let tw = Arc::new(Traceway::new(&cfg.traceway));
    let projects = resolve_projects(&cfg, &tw).await?;
    let wanted = opts.project.trim();
    let project: ResolvedProject = projects
        .iter()
        .find(|p| p.id == wanted || p.name.eq_ignore_ascii_case(wanted))
        .cloned()
        .with_context(|| {
            format!("project '{wanted}' is not one of the projects in the config file")
        })?;
    let traceway_bin = which::which(&cfg.traceway.binary)
        .with_context(|| format!("`{}` is not on PATH", cfg.traceway.binary))?;

    let tool = agent::build(&cfg.agent);
    let tool_version = tool.version().await.unwrap_or_default();
    let traceway_skill = skills::find_traceway_skill(cfg.traceway.skills_dir.as_deref());
    if traceway_skill.is_none() {
        warn!("the Traceway skill was not found. The task falls back to `traceway --help`");
    }
    let ctx = JobCtx {
        cfg: cfg.clone(),
        tw,
        agent: tool,
        forge: forge::build(&cfg.forge),
        state: state.clone(),
        traceway_skill,
        agent_version: tool_version,
        traceway_bin,
        projects: shim_projects(&projects),
    };
    let swept = job::sweep_leftovers(&state).await;
    if swept > 0 {
        info!("cleaned up {swept} job(s) left behind by an earlier run");
    }

    let started = Utc::now();
    let key = format!("task-{}", started.format("%Y%m%d%H%M%S"));
    let n = task_notification(&project.id, &key, started);
    let trace = telemetry::start_job(&ctx, &project, &n, &key, 1);
    let result = trace
        .run(run_traced(
            &ctx, &project, &key, &task, schema, &out, &opts, started,
        ))
        .await;

    telemetry::phase("cleanup");
    job::cleanup_job(&state, &key).await;
    match &result {
        Ok(true) => trace.finish("answered"),
        Ok(false) => trace.finish("failed"),
        Err(err) => {
            trace.fail(err);
            trace.finish("failed");
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_traced(
    ctx: &JobCtx,
    project: &ResolvedProject,
    key: &str,
    task: &str,
    schema: Value,
    out: &Path,
    opts: &TaskOptions,
    started: DateTime<Utc>,
) -> Result<bool> {
    let cfg = &ctx.cfg;
    let job_dir = cfg.runtime.work_dir.join(key);

    telemetry::phase("worktree");
    std::fs::create_dir_all(&job_dir)
        .with_context(|| format!("cannot create job folder {}", job_dir.display()))?;
    job::register_active(ctx, key, key, &job_dir)?;
    let stamp_text = started.format("%Y%m%d%H%M%S").to_string();
    let worktrees = job::create_worktrees(ctx, project, key, &job_dir, key, &stamp_text).await?;
    let primary = worktrees.first().context("the project has no repos")?;

    let evidence_dir = job_dir.join("evidence");
    std::fs::create_dir_all(&evidence_dir)?;
    let bin_dir = job_dir.join("bin");
    let transcript_path = out.join("transcript.jsonl");
    let observe = job::install_access(
        ctx,
        &job_dir,
        &bin_dir,
        &project.id,
        JobIdent {
            id: key.to_string(),
            key: key.to_string(),
            project_id: project.id.clone(),
        },
        &Access {
            write: opts.write,
            // A dry run records nothing.
            transcript_path: (!opts.dry_run).then_some(transcript_path.as_path()),
            allow_cli: &opts.allow_cli,
        },
    )?;
    let ask = listens(&observe.hooks, HookEvent::Question);
    let bundle = skills::install(&job_dir, ctx.traceway_skill.as_deref(), &opts.skills)?;

    let restricted = cfg.agent.permission_mode == PermissionMode::Restricted;
    let infos: Vec<WorktreeInfo> = worktrees
        .iter()
        .map(|w| WorktreeInfo {
            name: w.repo.name(),
            path: w.path.clone(),
            allowed_commands: w.repo.allowed_commands.clone(),
        })
        .collect();
    let others = job::other_projects(ctx, &project.id);
    let prompt_text = prompt::build_task(&TaskPromptInput {
        task,
        worktrees: &infos,
        evidence_dir: &evidence_dir,
        bundle: &bundle,
        restricted,
        other_projects: &others,
        write: opts.write,
        ask,
    });
    if opts.dry_run {
        println!("{prompt_text}");
        return Ok(true);
    }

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
    // The job's own commands, for a tool that allows shell commands one by one.
    if opts.write {
        allowed_commands.push("traceway-write".to_string());
    }
    if ask {
        allowed_commands.push("ask-operator".to_string());
    }
    let request = AgentRequest {
        cwd: primary.path.clone(),
        extra_dirs,
        prompt: prompt_text,
        path_prefix: bin_dir,
        plugin_dir: bundle.plugin_dir.clone(),
        allowed_commands,
        scratch_dir: job_dir.join("scratch"),
        log_path: out.join("coding-tool.log"),
        sandbox_writable: vec![job::traceway_state_dir()],
        answer_schema: Some(schema),
        observe,
    };

    telemetry::phase("agent_run");
    info!(job = %key, tool = cfg.agent.tool.label(), "running the coding tool on the task");
    let run = ctx.agent.run(&request).await;
    let finished = Utc::now();

    telemetry::phase("collect");
    let mut result = json!({
        "status": "failed",
        "tool": cfg.agent.tool.label(),
        "tool_version": ctx.agent_version,
        "model": cfg.agent.model,
        "effort": cfg.agent.effort,
        "permission_mode": if restricted { "restricted" } else { "bypass" },
        "project": {"id": project.id, "name": project.name},
        "started_at": stamp(started),
        "finished_at": stamp(finished),
        "transcript": "transcript.jsonl",
    });
    let mut notes: Vec<String> = Vec::new();
    let answered = match run {
        Ok(run) => {
            let answer = run.answer.unwrap_or(Value::Null);
            write_json(&out.join("answer.json"), &answer)?;
            result["status"] = json!("answered");
            result["answer"] = json!("answer.json");
            result["cost_usd"] = json!(run.cost_usd);
            result["turns"] = json!(run.turns);
            result["session_id"] = json!(run.session_id);
            result["denied_commands"] = json!(run.denied_commands);
            telemetry::job_attr(
                "sre.agent.denied_commands",
                run.denied_commands.len() as i64,
            );
            if let Some(cost) = run.cost_usd {
                telemetry::job_attr("sre.agent.cost_usd", cost);
            }
            true
        }
        Err(err) => {
            telemetry::agent_failed(&err);
            let (kind, message) = agent::failure_parts(&err);
            warn!(job = %key, "the coding tool gave no answer: {message}");
            result["failure"] = json!({"kind": kind, "message": message});
            false
        }
    };

    // What the tool changed is kept either way: a run that ran out of time
    // may still have left the right fix behind.
    let (repos, change_notes) = collect_changes(&worktrees, out).await?;
    notes.extend(change_notes);
    telemetry::job_attr(
        "sre.job.changed_files",
        repos
            .iter()
            .map(|r| r["files"].as_array().map_or(0, Vec::len))
            .sum::<usize>() as i64,
    );
    result["repos"] = json!(repos);
    result["evidence"] = json!(copy_evidence(&evidence_dir, &out.join("evidence")));
    result["notes"] = json!(notes);
    write_json(&out.join("result.json"), &result)?;
    info!(
        job = %key,
        status = result["status"].as_str().unwrap_or_default(),
        out = %out.display(),
        "task finished"
    );
    Ok(answered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_and_the_schema_are_checked_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "  \n").unwrap();
        assert!(read_task(&empty).unwrap_err().to_string().contains("empty"));
        assert!(read_task(&dir.path().join("missing.md")).is_err());
        let task = dir.path().join("task.md");
        std::fs::write(&task, "Why is checkout slow?\n").unwrap();
        assert_eq!(read_task(&task).unwrap(), "Why is checkout slow?\n");

        assert_eq!(read_schema(None).unwrap()["required"][0], "answer");
        let schema = dir.path().join("schema.json");
        std::fs::write(&schema, r#"{"type":"array"}"#).unwrap();
        assert!(
            read_schema(Some(&schema))
                .unwrap_err()
                .to_string()
                .contains("object")
        );
        std::fs::write(&schema, "{").unwrap();
        assert!(read_schema(Some(&schema)).is_err());
        std::fs::write(&schema, r#"{"type":"object","properties":{}}"#).unwrap();
        assert!(read_schema(Some(&schema)).is_ok());
    }

    #[test]
    fn evidence_is_copied_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("evidence");
        let to = dir.path().join("out/evidence");
        std::fs::create_dir_all(from.join("nested")).unwrap();
        std::fs::write(from.join("02-b.txt"), "b").unwrap();
        std::fs::write(from.join("01-a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "s").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), from.join("03-link.txt"))
            .unwrap();
        assert_eq!(copy_evidence(&from, &to), vec!["01-a.txt", "02-b.txt"]);
        assert_eq!(std::fs::read_to_string(to.join("01-a.txt")).unwrap(), "a");
        assert!(!to.join("03-link.txt").exists());
        // Nothing saved, nothing created.
        assert!(copy_evidence(&dir.path().join("none"), &dir.path().join("out2")).is_empty());
        assert!(!dir.path().join("out2").exists());
    }
}
