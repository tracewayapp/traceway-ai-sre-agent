//! traceway-sre-agent: watch a Traceway server for notifications and open
//! fix pull requests with Claude Code or Codex.

mod agent;
mod check;
mod config;
mod daemon;
mod exec;
mod forge;
mod git;
mod incident;
mod job;
mod observe;
mod redact;
mod report;
mod service;
mod shim;
mod state;
mod supervisor;
mod task;
mod telemetry;
mod traceway;
mod transcript;
mod update;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing::error;

use config::Config;
use daemon::RunOptions;

#[derive(Parser)]
#[command(
    name = "traceway-sre-agent",
    version,
    about = "Watches a Traceway server for notifications and opens fix pull requests with Claude Code or Codex",
    after_help = "Typical use:\n  traceway-sre-agent config\n  traceway-sre-agent --config config.yaml --check\n  traceway-sre-agent --config config.yaml --once --dry-run\n  traceway-sre-agent --config config.yaml trigger --project Backend --issue 927eb0316311e138\n  traceway-sre-agent --config config.yaml task --project Backend --prompt-file task.md --out ./task-result\n  traceway-sre-agent --config config.yaml supervise\n  traceway-sre-agent --config config.yaml service install"
)]
struct Cli {
    /// Path to the YAML config. Defaults to ./config.yaml, then
    /// ~/.config/traceway-sre-agent/config.yaml
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Test this machine's setup and exit
    #[arg(long)]
    check: bool,

    /// With --check: skip the live request to the coding tool
    #[arg(long, global = true)]
    offline: bool,

    /// Handle what is pending right now, then exit
    #[arg(long, global = true)]
    once: bool,

    /// Show what would be done. No coding tool, no push, no PR, no acknowledgement
    #[arg(long, global = true)]
    dry_run: bool,

    /// Log more detail
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the worker loop in the foreground (the default)
    Run,
    /// Test this machine's setup and exit (same as --check)
    Check,
    /// Show where the config file is looked for, in order, and which one is used
    Config,
    /// Run one job now for a known issue, without waiting for an alert
    Trigger {
        /// Traceway project id or name, as written in the config file
        #[arg(long)]
        project: String,
        /// Issue hash (16 hex characters), as shown in the Traceway issue URL
        #[arg(long)]
        issue: String,
    },
    /// Run one task you describe, with the access a fix job has, and save what the
    /// coding tool answered and did. Nothing is committed, pushed or opened
    Task {
        /// Traceway project id or name, as written in the config file
        #[arg(long)]
        project: String,
        /// File with the task, in plain text or Markdown. `-` reads standard input
        #[arg(long, value_name = "FILE")]
        prompt_file: PathBuf,
        /// JSON Schema the final answer must match. Without it the answer is
        /// {"answer": "<Markdown>"}
        #[arg(long, value_name = "FILE")]
        answer_schema: Option<PathBuf>,
        /// Folder for the results: answer.json, transcript.jsonl, changes/, result.json
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Let the task change Traceway: the tool also gets `traceway-write`
        #[arg(long)]
        write: bool,
        /// Folder of one more skill (with a SKILL.md) to give the tool. Repeatable
        #[arg(long = "skill", value_name = "DIR")]
        skills: Vec<PathBuf>,
        /// Let the tool run a `traceway` command a job normally refuses, such as
        /// `setup`. It runs as typed, without the pinned profile and project.
        /// Repeatable
        #[arg(long = "allow-cli", value_name = "COMMAND")]
        allow_cli: Vec<String>,
    },
    /// Run the worker under a supervisor that restarts it when it dies
    Supervise,
    /// Install, remove or inspect the background service (launchd or systemd)
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Register the supervisor so it starts at login and after any kill
    Install {
        /// Print the service definition instead of installing it
        #[arg(long)]
        print: bool,
    },
    /// Stop and remove the service
    Uninstall,
    /// Show whether the service is running
    Status,
}

fn default_config_path() -> PathBuf {
    let paths = config::search_paths();
    match paths.iter().find(|p| p.is_file()) {
        Some(found) => found.clone(),
        // Nothing exists yet. Name the last place, where a new one belongs.
        None => paths.last().cloned().unwrap_or_default(),
    }
}

/// What `config` prints: every place the config is looked for, in order, and
/// the one file that is used. The flag is false when that file is missing or
/// does not load.
fn config_report(explicit: Option<&Path>, search: &[PathBuf]) -> (String, bool) {
    let full = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = String::from(
        "Config files, in the order they are looked for.\n\
         The first one found is used. Files are never merged.\n\n",
    );
    let mut used: Option<PathBuf> = None;
    match explicit {
        Some(path) => {
            let state = if path.is_file() { "found" } else { "missing" };
            out.push_str(&format!(
                "  1. --config {}  ({state})\n",
                full(path).display()
            ));
            used = Some(full(path));
        }
        None => out.push_str("  1. --config FILE  (not given)\n"),
    }
    for (i, path) in search.iter().enumerate() {
        let state = if explicit.is_some() {
            "not looked at, --config was given"
        } else if used.is_some() {
            "not looked at, an earlier one was found"
        } else if path.is_file() {
            used = Some(full(path));
            "found"
        } else {
            "not found"
        };
        out.push_str(&format!(
            "  {}. {}  ({state})\n",
            i + 2,
            full(path).display()
        ));
    }
    out.push('\n');
    let Some(used) = used else {
        let home = search.last().map(|p| full(p)).unwrap_or_default();
        out.push_str(&format!(
            "No config file was found. Create one at {}, starting from config.example.yaml:\n  \
             https://github.com/tracewayapp/traceway-ai-sre-agent/blob/main/config.example.yaml\n",
            home.display()
        ));
        return (out, false);
    };
    match Config::load(&used) {
        Ok(_) => {
            out.push_str(&format!(
                "Used: {}\nIt loads without errors.\n",
                used.display()
            ));
            (out, true)
        }
        Err(err) => {
            out.push_str(&format!(
                "Used: {}\nIt does not load: {err:#}\n",
                used.display()
            ));
            (out, false)
        }
    }
}

fn init_logging(verbose: bool, telemetry: &telemetry::Telemetry) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    // --verbose is about this program. The HTTP stack under the telemetry
    // export stays at info unless TRACEWAY_SRE_LOG asks for more.
    let default = if verbose {
        "debug,hyper_util=info,reqwest=info,rustls=info,opentelemetry=info,\
         opentelemetry_sdk=info,opentelemetry-otlp=info,opentelemetry-http=info"
    } else {
        "info"
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("TRACEWAY_SRE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_target(false);
    // The same lines go to Traceway's Logs page when telemetry is on.
    tracing_subscriber::registry()
        .with(filter)
        .with(stderr)
        .with(telemetry.log_layer())
        .init();
}

fn load_config(path: &Path) -> Result<Config, ExitCode> {
    Config::load(path).map_err(|err| {
        error!("{err:#}");
        eprintln!(
            "\nSee config.example.yaml for every option, and run with --check to test the setup."
        );
        ExitCode::from(supervisor::EXIT_CONFIG as u8)
    })
}

async fn run_worker(
    config_path: &Path,
    once: bool,
    dry_run: bool,
    manual: Option<daemon::ManualTrigger>,
) -> ExitCode {
    let cfg = match load_config(config_path) {
        Ok(cfg) => cfg,
        Err(code) => return code,
    };
    match daemon::run(cfg, RunOptions { once, dry_run }, manual).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("{err:#}");
            telemetry::report_error("WorkerFailed", &err);
            ExitCode::FAILURE
        }
    }
}

/// Telemetry belongs to the processes that do work: the worker (`run`,
/// `trigger`) and the supervisor. Not to a dry run, which changes nothing,
/// and not to `--check`, which only probes the endpoint.
fn telemetry_role(cli: &Cli) -> Option<&'static str> {
    if cli.check || cli.dry_run {
        return None;
    }
    match &cli.command {
        None | Some(Command::Run) => Some("worker"),
        Some(Command::Trigger { .. }) => Some("trigger"),
        Some(Command::Task { .. }) => Some("task"),
        Some(Command::Supervise) => Some("supervisor"),
        Some(Command::Check) | Some(Command::Config) | Some(Command::Service { .. }) => None,
    }
}

/// The job's own commands call back into this binary. They are not part of
/// the command line a person uses, and must start fast and quietly.
fn shim_command() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    let command = args.next()?;
    let run: fn(&Path, &[String]) -> i32 = match command.as_str() {
        shim::CLI_COMMAND => shim::cli_main,
        shim::ASK_COMMAND => shim::ask_main,
        _ => return None,
    };
    let spec = PathBuf::from(args.next()?);
    let rest: Vec<String> = args.collect();
    Some(run(&spec, &rest))
}

fn main() -> ExitCode {
    if let Some(code) = shim_command() {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    let cli = Cli::parse();
    let config_path = cli.config.clone().unwrap_or_else(default_config_path);

    // Export is set up before the runtime exists and shut down after it is
    // gone, so every way out of `run` below ends with a flush. A config that
    // does not load is reported by the command itself.
    let telemetry_cfg = telemetry_role(&cli).and_then(|role| {
        let cfg = Config::load(&config_path).ok()?.telemetry?;
        Some((cfg, role))
    });
    let telemetry = match &telemetry_cfg {
        Some((cfg, role)) => telemetry::init(Some(cfg), role),
        None => telemetry::init(None, ""),
    };
    init_logging(cli.verbose, &telemetry);
    if let Some(reason) = &telemetry.startup_error {
        tracing::warn!("telemetry is off: {reason}");
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!("cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(cli, config_path));
    drop(runtime);
    telemetry.shutdown();
    // After an update, the new binary takes over from here and this never
    // returns. If it cannot start, the failure exit code makes the service
    // manager start the supervisor again.
    supervisor::restart_if_updated();
    code
}

async fn run(cli: Cli, config_path: PathBuf) -> ExitCode {
    let command = match (cli.check, cli.command) {
        (true, _) => Command::Check,
        (false, Some(command)) => command,
        (false, None) => Command::Run,
    };

    match command {
        Command::Check => {
            if check::run(&config_path, cli.offline).await {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Config => {
            let (report, usable) = config_report(cli.config.as_deref(), &config::search_paths());
            print!("{report}");
            if usable {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Run => run_worker(&config_path, cli.once, cli.dry_run, None).await,
        Command::Trigger { project, issue } => {
            let manual = daemon::ManualTrigger { project, issue };
            run_worker(&config_path, true, cli.dry_run, Some(manual)).await
        }
        Command::Task {
            project,
            prompt_file,
            answer_schema,
            out,
            write,
            skills,
            allow_cli,
        } => {
            let cfg = match load_config(&config_path) {
                Ok(cfg) => cfg,
                Err(code) => return code,
            };
            let opts = task::TaskOptions {
                project,
                prompt_file,
                answer_schema,
                out,
                write,
                skills,
                allow_cli,
                dry_run: cli.dry_run,
            };
            match task::run(cfg, opts).await {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::FAILURE,
                Err(err) => {
                    error!("{err:#}");
                    telemetry::report_error("TaskFailed", &err);
                    ExitCode::FAILURE
                }
            }
        }
        Command::Supervise => {
            // Fail fast on a broken config instead of looping on it.
            let cfg = match load_config(&config_path) {
                Ok(cfg) => cfg,
                Err(code) => return code,
            };
            if cli.once || cli.dry_run {
                error!("--once and --dry-run belong to `run`, not `supervise`");
                return ExitCode::from(2);
            }
            let auto_update = cfg.runtime.auto_update.then(update::Plan::from_env);
            match supervisor::supervise(&config_path, cli.verbose, auto_update).await {
                Ok(supervisor::Exit::Code(code)) => ExitCode::from(code.clamp(0, 255) as u8),
                // `main` starts the new binary once telemetry is flushed.
                Ok(supervisor::Exit::Restart) => ExitCode::FAILURE,
                Err(err) => {
                    error!("{err:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Service { action } => {
            let result = match action {
                ServiceAction::Install { print } => {
                    let cfg = match load_config(&config_path) {
                        Ok(cfg) => cfg,
                        Err(code) => return code,
                    };
                    match service::ServiceSpec::from_config(&config_path, &cfg) {
                        Ok(spec) => service::install(&spec, print).await,
                        Err(err) => Err(err),
                    }
                }
                ServiceAction::Uninstall => service::uninstall().await,
                ServiceAction::Status => service::status().await,
            };
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    error!("{err:#}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = "agent:\n  tool: claude-code\ntraceway:\n  server_url: https://tw.example\n  profile: p\nprojects:\n  - traceway_project: Demo\n    repos:\n      - path: .\n";

    #[test]
    fn config_report_lists_the_search_order_and_the_file_used() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("config.yaml");
        let second = dir.path().join("home/config.yaml");
        let search = vec![first.clone(), second.clone()];

        // Nothing exists: both are listed, and the last one is where to create it.
        let (text, usable) = config_report(None, &search);
        assert!(!usable);
        assert!(text.contains("1. --config FILE  (not given)"));
        assert!(text.contains(&format!("2. {}  (not found)", first.display())));
        assert!(text.contains(&format!("3. {}  (not found)", second.display())));
        assert!(text.contains(&format!("Create one at {}", second.display())));

        // Only the second exists: it is used.
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        std::fs::write(&second, MINIMAL).unwrap();
        let (text, usable) = config_report(None, &search);
        assert!(usable, "{text}");
        assert!(text.contains(&format!("3. {}  (found)", second.display())));
        assert!(text.contains(&format!(
            "Used: {}\nIt loads without errors.",
            second.display()
        )));

        // Both exist: the first wins, and a broken one is reported.
        std::fs::write(&first, "agent: [").unwrap();
        let (text, usable) = config_report(None, &search);
        assert!(!usable);
        assert!(text.contains(&format!("2. {}  (found)", first.display())));
        assert!(text.contains("(not looked at, an earlier one was found)"));
        assert!(text.contains(&format!("Used: {}\nIt does not load:", first.display())));

        // --config beats both, whether or not it exists.
        let explicit = dir.path().join("other.yaml");
        let (text, usable) = config_report(Some(&explicit), &search);
        assert!(!usable);
        assert!(text.contains(&format!("1. --config {}  (missing)", explicit.display())));
        assert!(text.contains("(not looked at, --config was given)"));
        std::fs::write(&explicit, MINIMAL).unwrap();
        let (text, usable) = config_report(Some(&explicit), &search);
        assert!(usable, "{text}");
        assert!(text.contains(&format!("1. --config {}  (found)", explicit.display())));
    }

    #[test]
    fn help_lists_every_command() {
        use clap::CommandFactory;
        let help = Cli::command().render_help().to_string();
        for command in [
            "run",
            "check",
            "config",
            "trigger",
            "task",
            "supervise",
            "service",
            "help",
        ] {
            assert!(
                help.lines().any(|l| l.trim_start().starts_with(command)),
                "`{command}` is missing from the help:\n{help}"
            );
        }
    }
}
