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
    /// An open incident already covered the key, so no coding tool ran. The
    /// firing was added to that incident instead.
    Covered,
    /// The coding tool investigated and tied the alert to an incident that
    /// already existed. It was reported there as a comment.
    Connected,
    /// The report still held a secret after redaction, so nothing was
    /// published. The body was saved for a person to look at.
    Withheld,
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

/// One problem in production and everything the agent published about it:
/// the issue or the pull requests, and the work keys (rules, issue hashes)
/// whose alerts turned out to be this problem. An incident stays open until
/// its issue is closed or its pull request is merged. Later alerts for one
/// of its keys are added to it instead of starting over.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    pub project_id: String,
    /// One line naming the problem, from the report that opened it.
    #[serde(default)]
    pub title: String,
    /// Where it lives. The first one takes the comments.
    pub urls: Vec<String>,
    /// Work keys tied to it.
    pub keys: Vec<String>,
    pub opened_at: DateTime<Utc>,
    /// The latest alert tied to it.
    pub last_seen: DateTime<Utc>,
    /// Alerts tied to it, the one that opened it included.
    #[serde(default)]
    pub alerts: u32,
    #[serde(default)]
    pub status: IncidentStatus,
    /// Alerts added since the last comment, waiting for the next one.
    #[serde(default)]
    pub pending: Vec<Firing>,
    /// When the agent last commented, or opened it.
    #[serde(default)]
    pub last_comment_at: Option<DateTime<Utc>>,
}

impl Incident {
    pub fn is_open(&self) -> bool {
        self.status == IncidentStatus::Open
    }
}

/// Where an incident stands, as its issue or pull request says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentStatus {
    /// The issue is open, or the pull request is open and not merged.
    #[default]
    Open,
    /// A pull request of it was merged.
    Merged,
    /// Closed as fixed.
    Completed,
    /// Closed as not planned: a person decided this is not worth acting on.
    NotPlanned,
    /// Closed as a duplicate of something else.
    Duplicate,
    /// Closed for another reason, or a pull request closed without merging.
    Closed,
}

impl IncidentStatus {
    pub fn label(&self) -> &'static str {
        match self {
            IncidentStatus::Open => "open",
            IncidentStatus::Merged => "merged",
            IncidentStatus::Completed => "closed as completed",
            IncidentStatus::NotPlanned => "closed as not planned",
            IncidentStatus::Duplicate => "closed as a duplicate",
            IncidentStatus::Closed => "closed",
        }
    }
}

/// One alert added to an incident without a run of the coding tool. Only
/// validated fields and text that is redacted before it is shown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Firing {
    pub at: DateTime<Utc>,
    pub uid: String,
    #[serde(default)]
    pub rule_name: String,
    #[serde(default)]
    pub subject: String,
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
    /// Incident id to the incident.
    #[serde(default)]
    pub incidents: BTreeMap<String, Incident>,
    /// Notification uid to the notification, for alerts the coding tool
    /// found unrelated to the rest of their group. Each one runs again on
    /// its own.
    #[serde(default)]
    pub solo: BTreeMap<String, Notification>,
}

impl State {
    /// The incident a work key was last tied to.
    pub fn incident_for_key(&self, key: &str) -> Option<(String, Incident)> {
        self.incidents
            .iter()
            .filter(|(_, inc)| inc.keys.iter().any(|k| k == key))
            .max_by_key(|(_, inc)| inc.last_seen)
            .map(|(id, inc)| (id.clone(), inc.clone()))
    }

    /// The incident that lives at `url`.
    pub fn incident_by_url(&self, url: &str) -> Option<(String, Incident)> {
        self.incidents
            .iter()
            .find(|(_, inc)| inc.urls.iter().any(|u| same_url(u, url)))
            .map(|(id, inc)| (id.clone(), inc.clone()))
    }
}

/// Two links to the same issue or pull request.
pub fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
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
            let before = s.handled.len() + s.incidents.len();
            s.handled.retain(|_, r| r.last_attempt >= cutoff);
            s.retries
                .retain(|_, r| r.created_at.is_none_or(|t| t >= cutoff));
            s.solo
                .retain(|_, r| r.created_at.is_none_or(|t| t >= cutoff));
            // An open incident is kept however old it is: its next alert
            // still belongs to it.
            s.incidents
                .retain(|_, inc| inc.is_open() || inc.last_seen >= cutoff);
            before - s.handled.len() - s.incidents.len()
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

    fn incident(keys: &[&str], url: &str, status: IncidentStatus, days_ago: i64) -> Incident {
        let at = Utc::now() - Duration::days(days_ago);
        Incident {
            project_id: "p".into(),
            title: String::new(),
            urls: vec![url.into()],
            keys: keys.iter().map(|k| k.to_string()).collect(),
            opened_at: at,
            last_seen: at,
            alerts: 1,
            status,
            pending: vec![],
            last_comment_at: None,
        }
    }

    #[test]
    fn incidents_are_found_by_key_and_link_and_open_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::load(&dir.path().join("state.json")).unwrap();
        store
            .update(|s| {
                let old = incident(
                    &["rule-51"],
                    "https://g/o/r/issues/2",
                    IncidentStatus::Completed,
                    9,
                );
                let new = incident(
                    &["rule-51", "rule-17"],
                    "https://g/o/r/issues/5",
                    IncidentStatus::NotPlanned,
                    2,
                );
                let ancient = incident(
                    &["rule-3"],
                    "https://g/o/r/issues/1",
                    IncidentStatus::Completed,
                    200,
                );
                let open = incident(
                    &["rule-4"],
                    "https://g/o/r/issues/3",
                    IncidentStatus::Open,
                    200,
                );
                s.incidents.insert("a".into(), old);
                s.incidents.insert("b".into(), new);
                s.incidents.insert("c".into(), ancient);
                s.incidents.insert("d".into(), open);
            })
            .unwrap();
        // The latest incident a key was tied to.
        let (id, _) = store.read(|s| s.incident_for_key("rule-51")).unwrap();
        assert_eq!(id, "b");
        assert!(store.read(|s| s.incident_for_key("rule-9")).is_none());
        let (id, _) = store
            .read(|s| s.incident_by_url("https://g/o/r/issues/2/"))
            .unwrap();
        assert_eq!(id, "a");

        store.prune(90).unwrap();
        let left: Vec<String> = store.read(|s| s.incidents.keys().cloned().collect());
        assert_eq!(left, ["a", "b", "d"]);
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
