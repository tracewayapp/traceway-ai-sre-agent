//! `supervise`: keep the worker alive. The worker is this same binary run
//! with `run`. If it dies for any reason, it is started again with backoff.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};

/// The worker cannot start with this config. Restarting will not help.
pub const EXIT_CONFIG: i32 = 78;

/// Set for the worker, so it can notice when its supervisor is gone.
pub const SUPERVISED_ENV: &str = "TRACEWAY_SRE_SUPERVISED";

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A worker that lived this long is considered healthy again.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
const STOP_GRACE: Duration = Duration::from_secs(30);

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

/// Run the worker until a signal arrives. Returns the exit code to use.
pub async fn supervise(config_path: &Path, verbose: bool) -> Result<i32> {
    let exe = std::env::current_exe().context("cannot find my own executable")?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut backoff = MIN_BACKOFF;

    info!("supervisor started, pid {}", std::process::id());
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

        let stop_signal = tokio::select! {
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
                if code == Some(EXIT_CONFIG) {
                    error!("the worker cannot start with this configuration. Not restarting");
                    return Ok(EXIT_CONFIG);
                }
                let lived = started.elapsed();
                backoff = next_backoff(backoff, lived);
                match code {
                    Some(code) => warn!("worker exited with code {code} after {}s", lived.as_secs()),
                    None => warn!("worker was killed by a signal after {}s", lived.as_secs()),
                }
                None
            }
            _ = sigterm.recv() => Some(143),
            _ = sigint.recv() => Some(130),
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
            return Ok(code);
        }

        info!("restarting the worker in {}s", backoff.as_secs());
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = sigterm.recv() => return Ok(143),
            _ = sigint.recv() => return Ok(130),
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
