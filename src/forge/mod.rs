//! Code hosting abstraction. The daemon only talks to this trait, so adding
//! GitLab or another host means one new file and one match arm in `build`.

pub mod github;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::config::{ForgeConfig, ForgeKind};
use crate::state::IncidentStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingKind {
    PullRequest,
    Issue,
}

#[derive(Debug, Clone)]
pub struct Existing {
    pub kind: ExistingKind,
    pub url: String,
    /// Found by the key as this release writes it. False for a match on the
    /// dated rule key of an older release, which may be weeks old.
    pub exact: bool,
}

#[derive(Debug, Clone)]
pub struct PrRequest {
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub labels: Vec<String>,
    pub reviewers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IssueRequest {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

/// An issue or pull request the agent opened earlier, as the host lists it.
#[derive(Debug, Clone)]
pub struct WorkItem {
    pub url: String,
    pub kind: ExistingKind,
    pub status: IncidentStatus,
    pub title: String,
    pub created_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    /// The body as published. Read for its summary sections only.
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct UploadedAsset {
    pub file_name: String,
    pub url: String,
}

#[async_trait]
pub trait Forge: Send + Sync {
    fn name(&self) -> &'static str;

    /// Largest PR or issue body the host accepts, in bytes.
    fn body_limit(&self) -> usize;

    /// Is the tool installed and logged in? Returns a short description.
    async fn check(&self) -> Result<String>;

    /// Can we open PRs and issues on this repo? Returns its display name.
    async fn check_repo(&self, repo: &Path) -> Result<String>;

    /// An open PR or issue that already covers `key`, if any.
    async fn find_existing(
        &self,
        repo: &Path,
        key: &str,
        branch_prefix: &str,
    ) -> Result<Option<Existing>>;

    /// Open a PR for a branch that is already pushed. Returns its URL.
    async fn open_pr(&self, repo: &Path, request: &PrRequest) -> Result<String>;

    /// Open an issue. Returns its URL.
    async fn open_issue(&self, repo: &Path, request: &IssueRequest) -> Result<String>;

    /// Where the issue or pull request at `url` stands right now. Asked
    /// directly, never through search, which lags behind new items.
    async fn item_state(&self, repo: &Path, url: &str) -> Result<IncidentStatus>;

    /// Add a comment to the issue or pull request at `url`.
    async fn comment(&self, repo: &Path, url: &str, body: &str) -> Result<()>;

    /// Issues and pull requests this agent opened in `repo`, open or closed,
    /// newest first: the ones carrying the first of `labels`, or with the
    /// agent's title marker when there are no labels.
    async fn list_agent_work(
        &self,
        repo: &Path,
        labels: &[String],
        limit: usize,
    ) -> Result<Vec<WorkItem>>;

    /// Store image files somewhere a PR body can embed them from.
    async fn upload_assets(
        &self,
        repo: &Path,
        remote: &str,
        folder: &str,
        files: &[PathBuf],
    ) -> Result<Vec<UploadedAsset>>;
}

pub fn build(cfg: &ForgeConfig) -> Arc<dyn Forge> {
    match cfg.kind {
        ForgeKind::Github => Arc::new(github::GithubGh::new(cfg)),
    }
}

/// The marker that ties a PR or issue title to a work key.
pub fn title_marker(key: &str) -> String {
    format!("[traceway {key}]")
}

/// Does this title carry the marker of `key`? Also accepts the marker of an
/// older release, which put the day into rule keys (`rule-47-20261205`), so
/// issues opened before the change are still found.
pub fn title_matches(title: &str, key: &str) -> bool {
    if title.contains(&title_marker(key)) {
        return true;
    }
    if !key.starts_with("rule-") {
        return false;
    }
    let legacy = format!("[traceway {key}-");
    title.match_indices(&legacy).any(|(at, _)| {
        let rest = &title[at + legacy.len()..];
        rest.len() > 8
            && rest.as_bytes()[..8].iter().all(u8::is_ascii_digit)
            && rest.as_bytes()[8] == b']'
    })
}

/// The work keys named by the markers in a title: `[traceway <key>]`. The
/// day an older release added to rule keys is dropped.
pub fn title_keys(title: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for (at, _) in title.match_indices("[traceway ") {
        let rest = &title[at + "[traceway ".len()..];
        let Some(end) = rest.find(']') else { continue };
        let mut key = rest[..end].trim().to_string();
        if key.starts_with("rule-")
            && let Some((head, day)) = key.rsplit_once('-')
            && day.len() == 8
            && day.bytes().all(|b| b.is_ascii_digit())
            && head.len() > "rule-".len()
        {
            key = head.to_string();
        }
        let valid = !key.is_empty()
            && key.len() <= 64
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if valid && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Branch name for a fix: `<prefix>fix-<key>-<stamp>`.
pub fn branch_name(prefix: &str, key: &str, stamp: &str) -> String {
    format!("{prefix}fix-{key}-{stamp}")
}

/// Does this branch belong to a fix for `key`?
pub fn branch_matches(branch: &str, prefix: &str, key: &str) -> bool {
    branch.starts_with(&format!("{prefix}fix-{key}-"))
}

/// Is this branch named after `key` as this release names it, with only the
/// timestamp after the key?
pub fn branch_is_exact(branch: &str, prefix: &str, key: &str) -> bool {
    branch
        .strip_prefix(&format!("{prefix}fix-{key}-"))
        .is_some_and(|stamp| stamp.len() == 14 && stamp.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_round_trip() {
        let b = branch_name("traceway-sre/", "927eb0316311e138", "20261128101500");
        assert_eq!(b, "traceway-sre/fix-927eb0316311e138-20261128101500");
        assert!(branch_matches(&b, "traceway-sre/", "927eb0316311e138"));
        assert!(!branch_matches(&b, "traceway-sre/", "927eb0316311e13"));
        assert!(!branch_matches(&b, "other/", "927eb0316311e138"));
        // A rule key matches the branches of older releases, which had the day in the key.
        assert!(branch_matches(
            "traceway-sre/fix-rule-47-20261205-20261205220317",
            "traceway-sre/",
            "rule-47"
        ));
        assert!(!branch_matches(
            "traceway-sre/fix-rule-47-20261205",
            "traceway-sre/",
            "rule-4"
        ));
        assert!(branch_is_exact(&b, "traceway-sre/", "927eb0316311e138"));
        assert!(!branch_is_exact(
            "traceway-sre/fix-rule-47-20261205-20261205220317",
            "traceway-sre/",
            "rule-47"
        ));
    }

    #[test]
    fn titles_match_current_and_older_markers() {
        let old = "Traceway alert not auto-fixed: Oversized reports [traceway rule-47-20261205]";
        assert!(title_matches(old, "rule-47"));
        assert!(!title_matches(old, "rule-4"));
        assert!(title_matches("fix: x [traceway rule-47]", "rule-47"));
        assert!(!title_matches("fix: x [traceway rule-470]", "rule-47"));
        assert!(title_matches(
            "fix: x [traceway 927eb0316311e138]",
            "927eb0316311e138"
        ));
        assert!(!title_matches("[traceway rule-47-2026120]", "rule-47"));

        assert_eq!(title_keys(old), vec!["rule-47"]);
        assert_eq!(
            title_keys("fix: a [traceway 927eb0316311e138] [traceway rule-9]"),
            vec!["927eb0316311e138", "rule-9"]
        );
        assert!(title_keys("[traceway $(rm -rf)]").is_empty());
        assert!(title_keys("no marker").is_empty());
    }
}
