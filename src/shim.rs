//! The `traceway` command the coding tool sees. The job puts a small script
//! on the tool's PATH that calls back into this binary (`__cli`), which
//! decides what may run, pins the profile and the project, runs the real
//! CLI, and, when the job is observed, records what was asked and answered.
//!
//! The record goes to a spool folder inside the job folder, the one place a
//! sandboxed tool may write. The agent, outside the sandbox, picks it up
//! (see `observe`): it becomes a `traceway_call` line of the transcript and
//! an event for registered hooks. When a hook listens, the shim waits until
//! the agent has run it, so the hook is done before the tool sees the
//! command return.
//!
//! `ask-operator` (`__ask`) works the same way in the other direction: it
//! leaves a question in the spool and waits for the answer a `question`
//! hook gave.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Hidden commands of this binary that the shim scripts call.
pub const CLI_COMMAND: &str = "__cli";
pub const ASK_COMMAND: &str = "__ask";

/// What one invocation contributes to the record at most.
const MAX_STDOUT: usize = 4 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;
const POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShimProject {
    pub id: String,
    pub name: String,
}

/// How one shim behaves. Written next to the script as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShimSpec {
    /// Command name on the tool's PATH: `traceway` or `traceway-write`.
    pub name: String,
    /// Absolute path of the real CLI.
    pub real: PathBuf,
    /// Profile to pin. `None` leaves the CLI on its current profile.
    pub profile: Option<String>,
    /// Project used when the tool names none.
    pub project: String,
    /// Projects the tool may name with `--project`. Holds `project`.
    pub projects: Vec<ShimProject>,
    /// Where calls are recorded. `None` records nothing.
    pub spool: Option<PathBuf>,
    /// How long to wait for the agent to have run its hooks on a call. 0
    /// does not wait.
    pub wait_seconds: u64,
    /// Commands the operator let through although a job refuses them, such
    /// as `setup`. They run as typed, without the pinned profile and project.
    #[serde(default)]
    pub allow: Vec<String>,
}

/// What `ask-operator` needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskSpec {
    pub spool: PathBuf,
    pub wait_seconds: u64,
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn write_script(path: &Path, command: &str, spec_path: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("cannot find the agent's own binary")?;
    let script = format!(
        "#!/bin/sh\n# Written by traceway-sre-agent for one job.\nexec {} {command} {} \"$@\"\n",
        quote(&exe.to_string_lossy()),
        quote(&spec_path.to_string_lossy()),
    );
    std::fs::write(path, script)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Put the shim for `spec` into `bin_dir`.
pub fn install(bin_dir: &Path, spec: &ShimSpec) -> Result<()> {
    std::fs::create_dir_all(bin_dir)?;
    if let Some(spool) = &spec.spool {
        std::fs::create_dir_all(spool)?;
    }
    let spec_path = bin_dir.join(format!("{}.shim.json", spec.name));
    std::fs::write(&spec_path, serde_json::to_vec_pretty(spec)?)?;
    write_script(&bin_dir.join(&spec.name), CLI_COMMAND, &spec_path)
}

/// Put `ask-operator` into `bin_dir`.
pub fn install_ask(bin_dir: &Path, spec: &AskSpec) -> Result<()> {
    std::fs::create_dir_all(bin_dir)?;
    std::fs::create_dir_all(&spec.spool)?;
    let spec_path = bin_dir.join("ask-operator.shim.json");
    std::fs::write(&spec_path, serde_json::to_vec_pretty(spec)?)?;
    write_script(&bin_dir.join("ask-operator"), ASK_COMMAND, &spec_path)
}

fn blocked(reason: &str) -> i32 {
    let message = json!({
        "error": "blocked",
        "message": format!("this command is not available inside an SRE agent job: {reason}"),
        "exit_code": 2,
    });
    eprintln!("{message}");
    2
}

/// Flags of the CLI whose value is the next argument, as far as finding the
/// command needs to know them.
const VALUE_FLAGS: &[&str] = &["--profile", "--project", "--output", "-o", "--fields"];

/// The arguments to run the real CLI with, or why the command is refused.
pub fn plan(spec: &ShimSpec, args: &[String]) -> Result<Vec<String>, String> {
    // The CLI accepts its global flags before the command, so the command
    // is the first word that is neither a flag nor the value of one.
    let mut cmd = "";
    let mut sub = "";
    let mut wanted: Vec<&str> = Vec::new();
    let mut skip = "";
    for arg in args {
        if !skip.is_empty() {
            if skip == "--project" {
                wanted.push(arg);
            }
            skip = "";
            continue;
        }
        if arg == "--" {
            // After `--` the pinned flags would count as plain arguments.
            return Err("`--` is not accepted".into());
        }
        if let Some(value) = arg.strip_prefix("--project=") {
            wanted.push(value);
        } else if VALUE_FLAGS.contains(&arg.as_str()) {
            skip = arg;
        } else if arg.starts_with('-') {
        } else if cmd.is_empty() {
            cmd = arg;
        } else if sub.is_empty() {
            sub = arg;
        }
    }
    if spec.allow.iter().any(|allowed| allowed == cmd) {
        return Ok(args.to_vec());
    }
    match cmd {
        "login" | "logout" | "profiles" | "mcp" | "setup" | "tokens" => {
            return Err(format!("`{cmd}` changes logins or credentials"));
        }
        "projects" if sub != "list" => {
            return Err(
                "only `projects list` is available. Name another project with `--project`".into(),
            );
        }
        _ => {}
    }

    let find = |wanted: &str| {
        spec.projects
            .iter()
            .find(|p| p.id == wanted || p.name.eq_ignore_ascii_case(wanted))
    };
    let mut chosen: Option<&ShimProject> = None;
    for name in wanted {
        match find(name) {
            Some(project) => chosen = Some(project),
            None => {
                let known: Vec<String> = spec
                    .projects
                    .iter()
                    .map(|p| format!("{} ({})", p.name, p.id))
                    .collect();
                return Err(format!(
                    "project `{name}` is not part of this job. Available: {}",
                    known.join(", ")
                ));
            }
        }
    }
    let project = chosen.map_or(spec.project.as_str(), |p| p.id.as_str());

    // The tool's own project flags are dropped and the chosen one is added
    // last, so a name becomes the id and nothing else can win.
    let mut out: Vec<String> = Vec::with_capacity(args.len() + 4);
    let mut drop_next = false;
    for arg in args {
        if drop_next {
            drop_next = false;
            continue;
        }
        if arg == "--project" {
            drop_next = true;
            continue;
        }
        if arg.starts_with("--project=") {
            continue;
        }
        out.push(arg.clone());
    }
    if let Some(profile) = &spec.profile {
        out.push("--profile".into());
        out.push(profile.clone());
    }
    out.push("--project".into());
    out.push(project.to_string());
    Ok(out)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A name that sorts by time and never collides between processes.
fn record_name(kind: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:020}-{}.{kind}", std::process::id())
}

/// Write a file so that a reader never sees half of it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn wait_for(path: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if path.exists() {
            return true;
        }
        std::thread::sleep(POLL);
    }
    path.exists()
}

/// Copy `from` to `to`, keeping the first `max` bytes.
fn tee(mut from: impl Read, mut to: impl Write, max: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = max.saturating_sub(kept.len());
                if n > room {
                    truncated = true;
                }
                kept.extend_from_slice(&buf[..n.min(room)]);
                let _ = to.write_all(&buf[..n]);
                let _ = to.flush();
            }
        }
    }
    (kept, truncated)
}

/// `traceway-sre-agent __cli <spec> <args...>`. Returns the exit code.
pub fn cli_main(spec_path: &Path, args: &[String]) -> i32 {
    let spec: ShimSpec = match std::fs::read(spec_path)
        .map_err(anyhow::Error::from)
        .and_then(|raw| Ok(serde_json::from_slice(&raw)?))
    {
        Ok(spec) => spec,
        Err(err) => {
            eprintln!(
                "{}: cannot read its job settings: {err:#}",
                spec_path.display()
            );
            return 2;
        }
    };
    let argv = match plan(&spec, args) {
        Ok(argv) => argv,
        Err(reason) => return blocked(&reason),
    };
    let Some(spool) = &spec.spool else {
        // Nothing to record: become the CLI.
        let err = Command::new(&spec.real).args(&argv).exec();
        eprintln!("{}: {err}", spec.real.display());
        return 127;
    };

    let started_at = now();
    let mut child = match Command::new(&spec.real)
        .args(&argv)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("{}: {err}", spec.real.display());
            return 127;
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || match stderr {
        Some(pipe) => tee(pipe, std::io::stderr(), MAX_STDERR).0,
        None => Vec::new(),
    });
    let (out, truncated) = match stdout {
        Some(pipe) => tee(pipe, std::io::stdout(), MAX_STDOUT),
        None => (Vec::new(), false),
    };
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    let err = err_thread.join().unwrap_or_default();

    // The project the call ran against is the last argument.
    let project = argv.last().cloned().unwrap_or_default();
    let mut record = json!({
        "type": "traceway_call",
        "binary": spec.name,
        "argv": args,
        "project": project,
        "started_at": started_at,
        "ended_at": now(),
        "exit_code": code,
        "output": String::from_utf8_lossy(&out),
        "stderr": String::from_utf8_lossy(&err),
    });
    if truncated {
        record["truncated"] = json!(true);
    }
    // Recording must never change what the tool sees.
    let path = spool.join(record_name("call.json"));
    if write_atomic(&path, record.to_string().as_bytes()).is_ok() && spec.wait_seconds > 0 {
        wait_for(
            &path.with_extension("done"),
            Duration::from_secs(spec.wait_seconds),
        );
    }
    code
}

/// `traceway-sre-agent __ask <spec> <question...>`. Prints the answer.
pub fn ask_main(spec_path: &Path, args: &[String]) -> i32 {
    let question = args.join(" ");
    if question.trim().is_empty() {
        eprintln!("usage: ask-operator \"<your question>\"");
        return 2;
    }
    let spec: AskSpec = match std::fs::read(spec_path)
        .map_err(anyhow::Error::from)
        .and_then(|raw| Ok(serde_json::from_slice(&raw)?))
    {
        Ok(spec) => spec,
        Err(err) => {
            eprintln!("ask-operator: cannot read its job settings: {err:#}");
            return 2;
        }
    };
    let path = spec.spool.join(record_name("ask.json"));
    let record = json!({"type": "question", "at": now(), "text": question.trim()});
    let answer_path = path.with_extension("answer");
    let answered = write_atomic(&path, record.to_string().as_bytes()).is_ok()
        && wait_for(&answer_path, Duration::from_secs(spec.wait_seconds));
    let answer = if answered {
        std::fs::read_to_string(&answer_path).unwrap_or_default()
    } else {
        String::new()
    };
    if answer.trim().is_empty() {
        println!(
            "Nobody answered. Decide with what you know, and say in your answer that you did."
        );
        return 1;
    }
    println!("{}", answer.trim());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ShimSpec {
        ShimSpec {
            name: "traceway".into(),
            real: "/usr/bin/true".into(),
            profile: Some("prod".into()),
            project: "proj-1".into(),
            projects: vec![
                ShimProject {
                    id: "proj-1".into(),
                    name: "Shop App".into(),
                },
                ShimProject {
                    id: "proj-2".into(),
                    name: "Shop API".into(),
                },
            ],
            spool: None,
            wait_seconds: 0,
            allow: Vec::new(),
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_profile_and_the_project_are_pinned() {
        let planned = plan(&spec(), &args(&["exceptions", "show", "abc", "-o", "json"])).unwrap();
        assert_eq!(
            planned,
            args(&[
                "exceptions",
                "show",
                "abc",
                "-o",
                "json",
                "--profile",
                "prod",
                "--project",
                "proj-1"
            ])
        );
        // The profile the tool names loses to the pinned one, which comes last.
        let planned = plan(&spec(), &args(&["--profile", "other", "logs", "query"])).unwrap();
        assert_eq!(
            planned[planned.len() - 4..],
            args(&["--profile", "prod", "--project", "proj-1"])
        );

        let mut write = spec();
        write.profile = None;
        let planned = plan(&write, &args(&["pages", "ack", "7", "--yes"])).unwrap();
        assert_eq!(
            planned,
            args(&["pages", "ack", "7", "--yes", "--project", "proj-1"])
        );
    }

    #[test]
    fn another_project_of_the_job_can_be_named_by_id_or_name() {
        for form in [
            args(&["endpoints", "list", "--project", "proj-2"]),
            args(&["--project=proj-2", "endpoints", "list"]),
            args(&["endpoints", "list", "--project", "shop api"]),
        ] {
            let planned = plan(&spec(), &form).unwrap();
            assert_eq!(
                planned,
                args(&[
                    "endpoints",
                    "list",
                    "--profile",
                    "prod",
                    "--project",
                    "proj-2"
                ]),
                "{form:?}"
            );
        }
        let err = plan(&spec(), &args(&["endpoints", "list", "--project", "other"])).unwrap_err();
        assert!(err.contains("not part of this job"), "{err}");
        assert!(err.contains("Shop API (proj-2)"), "{err}");
    }

    #[test]
    fn logins_and_separators_are_refused_wherever_the_command_sits() {
        for refused in [
            vec!["login"],
            vec!["logout"],
            vec!["projects", "use", "x"],
            vec!["-o", "json", "logout"],
            vec!["--yes", "login"],
            vec!["--profile", "other", "profiles", "use", "other"],
            vec!["--output=json", "mcp"],
            vec!["--project", "proj-2", "projects", "-o", "json", "use", "x"],
            vec!["setup", "apply"],
            vec!["tokens", "create"],
            // `--` ends flag parsing, which would turn the pinned flags into
            // plain arguments.
            vec!["exceptions", "list", "--"],
        ] {
            assert!(
                plan(&spec(), &args(&refused)).is_err(),
                "{refused:?} should be refused"
            );
        }
        assert!(
            plan(
                &spec(),
                &args(&["-o", "json", "projects", "--fields", "id", "list"])
            )
            .is_ok()
        );
        // A flag value that happens to be a refused word is not a command.
        assert!(plan(&spec(), &args(&["exceptions", "list", "--search", "login"])).is_ok());
    }

    #[test]
    fn a_command_the_operator_allowed_runs_as_typed() {
        let mut spec = spec();
        spec.allow = vec!["setup".into()];
        let typed = args(&["setup", "apply", "--url", "http://x", "--token-stdin"]);
        assert_eq!(plan(&spec, &typed).unwrap(), typed);
        // Everything else is still pinned or refused.
        assert!(plan(&spec, &args(&["login"])).is_err());
        assert!(
            plan(&spec, &args(&["logs", "query"]))
                .unwrap()
                .contains(&"--project".to_string())
        );
    }

    #[test]
    fn tee_keeps_the_start_and_passes_everything_on() {
        let mut passed = Vec::new();
        let (kept, truncated) = tee(&b"0123456789"[..], &mut passed, 4);
        assert_eq!((kept.as_slice(), truncated), (&b"0123"[..], true));
        assert_eq!(passed, b"0123456789");
        let (kept, truncated) = tee(&b"abc"[..], std::io::sink(), 4);
        assert_eq!((kept.as_slice(), truncated), (&b"abc"[..], false));
    }
}
