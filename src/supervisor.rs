//! `supervise`: keep the worker alive. The worker is this same binary run
//! with `run`. If it dies for any reason, it is started again with backoff.
//!
//! The supervisor also keeps the binary up to date. When `update` has
//! installed a newer release, the worker is asked to finish what it is
//! doing, and the supervisor then starts the new binary in its own place.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};

use crate::update;

/// The worker cannot start with this config. Restarting will not help.
pub const EXIT_CONFIG: i32 = 78;

/// Set for the worker, so it can notice when its supervisor is gone.
pub const SUPERVISED_ENV: &str = "TRACEWAY_SRE_SUPERVISED";

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A worker that lived this long is considered healthy again.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
const STOP_GRACE: Duration = Duration::from_secs(30);

/// How `supervise` ended.
#[derive(Debug, PartialEq)]
pub enum Exit {
    /// Stop, with this exit code.
    Code(i32),
    /// An update is installed. Start the new binary in place of this process.
    Restart,
}

/// The binary an update was installed over. Set once a restart is due.
static RESTART_INTO: OnceLock<PathBuf> = OnceLock::new();

/// Replace this process with the updated binary, run with the same
/// arguments. Returns when no restart is due, or when the binary could not
/// be started. Call it last, after telemetry was flushed.
pub fn restart_if_updated() {
    let Some(exe) = RESTART_INTO.get() else {
        return;
    };
    use std::os::unix::process::CommandExt;
    // Same pid, so launchd and systemd keep seeing their service.
    let err = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    // The service manager starts the supervisor again after this exit.
    eprintln!("cannot start the updated {}: {err}", exe.display());
}

/// The next installed update. Never resolves when auto update is off, or
/// once its one update has been delivered.
async fn next_update(
    updates: &mut Option<tokio::sync::mpsc::Receiver<semver::Version>>,
) -> semver::Version {
    if let Some(rx) = updates
        && let Some(version) = rx.recv().await
    {
        return version;
    }
    *updates = None;
    std::future::pending().await
}

pub fn next_backoff(current: Duration, lived: Duration) -> Duration {
    if lived >= HEALTHY_AFTER {
        MIN_BACKOFF
    } else {
        (current * 2).min(MAX_BACKOFF)
    }
}

/// Resolves when the process that started us is gone. Never resolves for a
/// worker that was started by hand.
pub async fn supervisor_gone() {
    if std::env::var_os(SUPERVISED_ENV).is_none() {
        return std::future::pending().await;
    }
    // SAFETY: getppid has no failure modes.
    let original = unsafe { libc::getppid() };
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let now = unsafe { libc::getppid() };
        if now != original {
            return;
        }
    }
}

/// Run the worker until a signal arrives or an update is installed. With
/// `auto_update`, newer releases are installed over this binary.
pub async fn supervise(
    config_path: &Path,
    verbose: bool,
    auto_update: Option<update::Plan>,
) -> Result<Exit> {
    // Read now: once an update replaced the file, the operating system no
    // longer reports this path.
    let exe = std::env::current_exe().context("cannot find my own executable")?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut backoff = MIN_BACKOFF;

    info!(
        "supervisor started, pid {}, version {}",
        std::process::id(),
        env!("CARGO_PKG_VERSION")
    );
    let mut updates = match auto_update {
        Some(plan) => {
            // The real file, so an update replaces it and not a link to it.
            let target = exe.canonicalize().unwrap_or_else(|_| exe.clone());
            info!(
                "auto update is on: checking for a newer release every {} hours",
                plan.interval.as_secs() / 3600
            );
            Some(update::spawn(plan, target))
        }
        None => {
            info!("auto update is off (runtime.auto_update)");
            None
        }
    };
    // Set once an update is installed and the worker was asked to finish.
    let mut updated = false;
    let restart = |exe: &Path| {
        info!("restarting onto the updated binary");
        let _ = RESTART_INTO.set(exe.to_path_buf());
        Ok(Exit::Restart)
    };

    loop {
        let mut cmd = Command::new(&exe);
        cmd.arg("--config").arg(config_path);
        if verbose {
            cmd.arg("--verbose");
        }
        cmd.arg("run").env(SUPERVISED_ENV, "1").kill_on_drop(true);
        let mut child = cmd.spawn().context("cannot start the worker")?;
        let pid = child.id().unwrap_or_default();
        let started = Instant::now();
        info!("worker started, pid {pid}");

        let stop_signal = loop {
            tokio::select! {
                version = next_update(&mut updates), if !updated => {
                    updated = true;
                    info!(
                        "version {version} is installed. Restarting onto it as soon as the \
                         worker has no job running"
                    );
                    // The worker starts no new job and exits when it is idle.
                    if pid != 0 {
                        // SAFETY: plain syscall on our own child.
                        unsafe {
                            libc::kill(pid as i32, libc::SIGUSR1);
                        }
                    }
                }
                status = child.wait() => {
                    let status = status?;
                    let code = status.code();
                    // Anything but a clean exit becomes an Issue in Traceway.
                    crate::telemetry::worker_exited(
                        pid,
                        code,
                        std::os::unix::process::ExitStatusExt::signal(&status),
                        started.elapsed(),
                    );
                    if updated {
                        // However the worker ended, the new binary is next.
                        return restart(&exe);
                    }
                    if code == Some(EXIT_CONFIG) {
                        error!("the worker cannot start with this configuration. Not restarting");
                        return Ok(Exit::Code(EXIT_CONFIG));
                    }
                    let lived = started.elapsed();
                    backoff = next_backoff(backoff, lived);
                    match code {
                        Some(code) => {
                            warn!("worker exited with code {code} after {}s", lived.as_secs())
                        }
                        None => warn!("worker was killed by a signal after {}s", lived.as_secs()),
                    }
                    break None;
                }
                _ = sigterm.recv() => break Some(143),
                _ = sigint.recv() => break Some(130),
            }
        };

        if let Some(code) = stop_signal {
            info!("supervisor stopping, asking the worker to finish");
            // SAFETY: plain syscall on our own child.
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
            if tokio::time::timeout(STOP_GRACE, child.wait())
                .await
                .is_err()
            {
                warn!("worker did not stop in time, killing it");
                let _ = child.kill().await;
            }
            return Ok(Exit::Code(code));
        }

        info!("restarting the worker in {}s", backoff.as_secs());
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            // No worker is running, so there is nothing to wait for.
            version = next_update(&mut updates) => {
                info!("version {version} is installed");
                return restart(&exe);
            }
            _ = sigterm.recv() => return Ok(Exit::Code(143)),
            _ = sigint.recv() => return Ok(Exit::Code(130)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_then_resets() {
        let quick = Duration::from_secs(1);
        assert_eq!(
            next_backoff(Duration::from_secs(1), quick),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(32), quick),
            Duration::from_secs(60)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(60), quick),
            Duration::from_secs(60)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(60), Duration::from_secs(600)),
            Duration::from_secs(1)
        );
    }
}
