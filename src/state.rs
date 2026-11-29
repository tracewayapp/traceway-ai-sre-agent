//! Durable daemon state: what was already handled and which jobs are in
//! flight. Stored as one JSON file, rewritten atomically on every change.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::traceway::sources::Notification;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    PrOpened,
    IssueOpened,
    /// An open PR or issue for the same key already existed.
    Covered,
    /// The run broke before anything could be published.
    Failed,
}

impl Outcome {
    pub fn is_final(&self) -> bool {
        !matches!(self, Outcome::Failed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandledRecord {
    pub outcome: Outcome,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub attempts: u32,
    pub last_attempt: DateTime<Utc>,
    /// Notification uids folded into this record.
    #[serde(default)]
    pub uids: Vec<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveJob {
    pub key: String,
    pub started_at: DateTime<Utc>,
    pub job_dir: PathBuf,
    #[serde(default)]
    pub worktrees: Vec<ActiveWorktree>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    /// Work key (issue hash, or rule and day) to what happened.
    #[serde(default)]
    pub handled: BTreeMap<String, HandledRecord>,
    /// Job id to the worktrees it owns. Anything left here at startup
    /// belongs to a run that died and gets swept.
    #[serde(default)]
    pub active_jobs: BTreeMap<String, ActiveJob>,
    /// Notification uid to the notification, for work that is not finished
    /// and that its source may never return again: a page acknowledged on
    /// pickup is no longer open, and an alert firing ages out of the
    /// lookback window. The daemon adds these back to every poll.
    #[serde(default)]
    pub retries: BTreeMap<String, Notification>,
}

pub struct StateStore {
    path: PathBuf,
    state: Mutex<State>,
    persist: bool,
}

impl StateStore {
    pub fn load(path: &Path) -> Result<Self> {
        let state = if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read state file {}", path.display()))?;
            if text.trim().is_empty() {
                State::default()
            } else {
                serde_json::from_str(&text).with_context(|| {
                    format!(
                        "state file {} is corrupt. Move it aside to start fresh",
                        path.display()
                    )
                })?
            }
        } else {
            State::default()
        };
        Ok(StateStore {
            path: path.to_path_buf(),
            state: Mutex::new(state),
            persist: true,
        })
    }

    /// A store that never touches disk. Used by `--dry-run`.
    pub fn in_memory(seed: State) -> Self {
        StateStore {
            path: PathBuf::new(),
            state: Mutex::new(seed),
            persist: false,
        }
    }

    pub fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&self.state.lock().unwrap())
    }

    /// Change the state and write it to disk before returning.
    pub fn update<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
        let mut guard = self.state.lock().unwrap();
        let result = f(&mut guard);
        if self.persist {
            write_atomic(&self.path, &guard)?;
        }
        Ok(result)
    }

    /// Drop final records older than `days` so the file does not grow forever.
    pub fn prune(&self, days: i64) -> Result<usize> {
        let cutoff = Utc::now() - Duration::days(days);
        self.update(|s| {
            let before = s.handled.len();
            s.handled.retain(|_, r| r.last_attempt >= cutoff);
            s.retries
                .retain(|_, r| r.created_at.is_none_or(|t| t >= cutoff));
            before - s.handled.len()
        })
    }
}

fn write_atomic(path: &Path, state: &State) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut file = File::create(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    file.write_all(serde_json::to_string_pretty(state)?.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

/// Exclusive lock that keeps two daemons from sharing one state file. It is
/// released when the value is dropped or the process dies.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    pub fn acquire(state_file: &Path) -> Result<InstanceLock> {
        let path = state_file.with_extension("lock");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open lock file {}", path.display()))?;
        // SAFETY: flock on a file descriptor we own.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            bail!(
                "another traceway-sre-agent is already running with state file {}",
                state_file.display()
            );
        }
        Ok(InstanceLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");
        let store = StateStore::load(&path).unwrap();
        store
            .update(|s| {
                s.handled.insert(
                    "fresh".into(),
                    HandledRecord {
                        outcome: Outcome::PrOpened,
                        urls: vec!["https://example/pr/1".into()],
                        attempts: 1,
                        last_attempt: Utc::now(),
                        uids: vec!["page:1".into()],
                        note: String::new(),
                    },
                );
                s.handled.insert(
                    "old".into(),
                    HandledRecord {
                        outcome: Outcome::IssueOpened,
                        urls: vec![],
                        attempts: 1,
                        last_attempt: Utc::now() - Duration::days(200),
                        uids: vec![],
                        note: String::new(),
                    },
                );
            })
            .unwrap();

        let reloaded = StateStore::load(&path).unwrap();
        assert_eq!(reloaded.read(|s| s.handled.len()), 2);
        assert_eq!(reloaded.prune(90).unwrap(), 1);
        assert!(reloaded.read(|s| s.handled.contains_key("fresh")));
    }

    #[test]
    fn second_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let first = InstanceLock::acquire(&path).unwrap();
        assert!(InstanceLock::acquire(&path).is_err());
        drop(first);
        // Other tests fork child processes, and a child holds a copy of the
        // lock between fork and exec. Give that window time to close.
        let mut reacquired = false;
        for _ in 0..100 {
            if InstanceLock::acquire(&path).is_ok() {
                reacquired = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(reacquired);
    }

    #[test]
    fn in_memory_store_writes_nothing() {
        let store = StateStore::in_memory(State::default());
        store.update(|s| s.version = 3).unwrap();
        assert_eq!(store.read(|s| s.version), 3);
    }
}
