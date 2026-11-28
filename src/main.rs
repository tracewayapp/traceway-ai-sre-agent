//! traceway-sre-agent: watch a Traceway server for notifications and open
//! fix pull requests with Claude Code or Codex.

mod agent;
mod check;
mod config;
mod daemon;
mod exec;
mod forge;
mod git;
mod job;
mod report;
mod service;
mod state;
mod supervisor;
mod traceway;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing::error;

use config::{Config, home_dir};
use daemon::RunOptions;

#[derive(Parser)]
#[command(
    name = "traceway-sre-agent",
    version,
    about = "Watches a Traceway server for notifications and opens fix pull requests with Claude Code or Codex",
    after_help = "Typical use:\n  traceway-sre-agent --config config.yaml --check\n  traceway-sre-agent --config config.yaml --once --dry-run\n  traceway-sre-agent --config config.yaml trigger --project Backend --issue 927eb0316311e138\n  traceway-sre-agent --config config.yaml supervise\n  traceway-sre-agent --config config.yaml service install"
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
    /// Run one job now for a known issue, without waiting for an alert
    Trigger {
        /// Traceway project id or name, as written in the config file
        #[arg(long)]
        project: String,
        /// Issue hash (16 hex characters), as shown in the Traceway issue URL
        #[arg(long)]
        issue: String,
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
    let local = PathBuf::from("config.yaml");
    if local.is_file() {
        return local;
    }
    home_dir().join(".config/traceway-sre-agent/config.yaml")
}

fn init_logging(verbose: bool) {
    let default = if verbose { "debug" } else { "info" };
    let filter = tracing_subscriber::EnvFilter::try_from_env("TRACEWAY_SRE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_target(false)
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
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    let config_path = cli.config.clone().unwrap_or_else(default_config_path);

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
        Command::Run => run_worker(&config_path, cli.once, cli.dry_run, None).await,
        Command::Trigger { project, issue } => {
            let manual = daemon::ManualTrigger { project, issue };
            run_worker(&config_path, true, cli.dry_run, Some(manual)).await
        }
        Command::Supervise => {
            // Fail fast on a broken config instead of looping on it.
            if let Err(code) = load_config(&config_path) {
                return code;
            }
            if cli.once || cli.dry_run {
                error!("--once and --dry-run belong to `run`, not `supervise`");
                return ExitCode::from(2);
            }
            match supervisor::supervise(&config_path, cli.verbose).await {
                Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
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
