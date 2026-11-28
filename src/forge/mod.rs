//! Code hosting abstraction. The daemon only talks to this trait, so adding
//! GitLab or another host means one new file and one match arm in `build`.

pub mod github;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::config::{ForgeConfig, ForgeKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingKind {
    PullRequest,
    Issue,
}

#[derive(Debug, Clone)]
pub struct Existing {
    pub kind: ExistingKind,
    pub url: String,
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

/// Branch name for a fix: `<prefix>fix-<key>-<stamp>`.
pub fn branch_name(prefix: &str, key: &str, stamp: &str) -> String {
    format!("{prefix}fix-{key}-{stamp}")
}

/// Does this branch belong to a fix for `key`?
pub fn branch_matches(branch: &str, prefix: &str, key: &str) -> bool {
    branch.starts_with(&format!("{prefix}fix-{key}-"))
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
    }
}
