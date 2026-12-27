//! GitHub through the `gh` CLI. Authentication stays inside `gh`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use tracing::warn;

use chrono::{DateTime, Utc};

use super::{
    Existing, ExistingKind, Forge, IssueRequest, PrRequest, UploadedAsset, WorkItem,
    branch_is_exact, branch_matches, title_marker, title_matches,
};
use crate::config::ForgeConfig;
use crate::exec::Cmd;
use crate::git;
use crate::state::IncidentStatus;

pub struct GithubGh {
    bin: String,
    assets_branch: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoView {
    #[serde(default)]
    name_with_owner: String,
    #[serde(default)]
    url: String,
    /// Empty for a GitHub App: GitHub reports this for people only.
    #[serde(default)]
    viewer_permission: String,
}

impl RepoView {
    fn push_access(&self) -> Result<String> {
        match self.viewer_permission.as_str() {
            known @ ("ADMIN" | "MAINTAIN" | "WRITE") => Ok(known.to_lowercase()),
            "" => Ok("GitHub App, push access not checked".to_string()),
            other => bail!(
                "{} is reachable, but your permission is {other}. Pushing a branch needs WRITE",
                self.name_with_owner,
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrItem {
    #[serde(default)]
    url: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
struct IssueItem {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
}

/// An issue or pull request as `gh ... view` and `gh ... list` print it.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ItemView {
    url: String,
    title: String,
    state: String,
    state_reason: String,
    merged_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    closed_at: Option<DateTime<Utc>>,
    body: String,
}

impl ItemView {
    fn status(&self, kind: ExistingKind) -> IncidentStatus {
        match (kind, self.state.to_ascii_uppercase().as_str()) {
            // A listing that leaves the state out (or a host that does not
            // know it) counts as open, so the item is never ignored.
            (_, "" | "OPEN") => IncidentStatus::Open,
            (ExistingKind::PullRequest, "MERGED") => IncidentStatus::Merged,
            (ExistingKind::PullRequest, _) if self.merged_at.is_some() => IncidentStatus::Merged,
            (ExistingKind::PullRequest, _) => IncidentStatus::Closed,
            (ExistingKind::Issue, _) => match self.state_reason.to_ascii_uppercase().as_str() {
                "COMPLETED" => IncidentStatus::Completed,
                "NOT_PLANNED" => IncidentStatus::NotPlanned,
                "DUPLICATE" => IncidentStatus::Duplicate,
                _ => IncidentStatus::Closed,
            },
        }
    }
}

/// Is this link a pull request? Anything else is treated as an issue.
fn is_pull_request(url: &str) -> bool {
    url.contains("/pull/")
}

impl GithubGh {
    pub fn new(cfg: &ForgeConfig) -> Self {
        GithubGh {
            bin: cfg.binary.clone(),
            assets_branch: cfg.assets_branch.clone(),
        }
    }

    fn gh(&self, cwd: &Path) -> Cmd {
        Cmd::new(&self.bin)
            .cwd(cwd)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1")
            .timeout(Duration::from_secs(120))
    }

    async fn repo_view(&self, repo: &Path) -> Result<RepoView> {
        let out = self
            .gh(repo)
            .args([
                "repo",
                "view",
                "--json",
                "nameWithOwner,url,viewerPermission",
            ])
            .run_ok()
            .await?;
        serde_json::from_str(out.stdout.trim()).context("unexpected JSON from `gh repo view`")
    }

    /// Labels must exist before they can be applied. Creating one that is
    /// already there fails, which is fine.
    async fn ensure_labels(&self, repo: &Path, labels: &[String]) {
        for label in labels {
            let _ = self
                .gh(repo)
                .args([
                    "label",
                    "create",
                    label,
                    "--color",
                    "5319E7",
                    "--description",
                    "Opened by the Traceway SRE agent",
                ])
                .run()
                .await;
        }
    }

    /// Run a create command. If it fails with labels attached, try once
    /// more without them, since a missing label should not lose the report.
    async fn create(
        &self,
        repo: &Path,
        base_args: Vec<String>,
        labels: &[String],
        body: &str,
        what: &str,
    ) -> Result<String> {
        self.ensure_labels(repo, labels).await;
        let mut with_labels = base_args.clone();
        for label in labels {
            with_labels.push("--label".into());
            with_labels.push(label.clone());
        }
        let first = self.gh(repo).args(&with_labels).stdin(body).run_ok().await;
        let out = match first {
            Ok(out) => out,
            Err(err) if !labels.is_empty() => {
                warn!("could not open the {what} with labels, retrying without: {err:#}");
                self.gh(repo).args(&base_args).stdin(body).run_ok().await?
            }
            Err(err) => return Err(err),
        };
        extract_url(&out.stdout)
            .with_context(|| format!("gh did not print a URL for the new {what}"))
    }
}

fn extract_url(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("https://") || l.starts_with("http://"))
        .map(str::to_string)
}

/// File names that are safe in a URL path without escaping.
fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == '-').to_string();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

#[async_trait]
impl Forge for GithubGh {
    fn name(&self) -> &'static str {
        "GitHub"
    }

    fn body_limit(&self) -> usize {
        // GitHub rejects bodies over 65536 characters. Leave headroom.
        60_000
    }

    async fn check(&self) -> Result<String> {
        let version = Cmd::new(&self.bin)
            .arg("--version")
            .run_ok()
            .await
            .with_context(|| format!("`{}` is not installed", self.bin))?;
        let version = version
            .stdout
            .lines()
            .next()
            .unwrap_or("gh")
            .trim()
            .to_string();
        let auth = Cmd::new(&self.bin)
            .args(["auth", "status"])
            .env("NO_COLOR", "1")
            .run()
            .await?;
        if !auth.ok() {
            bail!("{version}, but not logged in. Run `gh auth login`");
        }
        Ok(format!("{version}, logged in"))
    }

    async fn check_repo(&self, repo: &Path) -> Result<String> {
        let view = self.repo_view(repo).await?;
        Ok(format!(
            "{} ({})",
            view.name_with_owner,
            view.push_access()?
        ))
    }

    async fn find_existing(
        &self,
        repo: &Path,
        key: &str,
        branch_prefix: &str,
    ) -> Result<Option<Existing>> {
        let out = self
            .gh(repo)
            .args([
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                "url,headRefName,title",
            ])
            .run_ok()
            .await?;
        let prs: Vec<PrItem> =
            serde_json::from_str(out.stdout.trim()).context("unexpected JSON from `gh pr list`")?;
        if let Some(pr) = prs.iter().find(|pr| {
            branch_matches(&pr.head_ref_name, branch_prefix, key) || title_matches(&pr.title, key)
        }) {
            return Ok(Some(Existing {
                kind: ExistingKind::PullRequest,
                url: pr.url.clone(),
                exact: branch_is_exact(&pr.head_ref_name, branch_prefix, key)
                    || pr.title.contains(&title_marker(key)),
            }));
        }

        let search = format!("{key} in:title");
        let out = self
            .gh(repo)
            .args([
                "issue",
                "list",
                "--state",
                "open",
                "--limit",
                "50",
                "--search",
                &search,
                "--json",
                "url,title",
            ])
            .run_ok()
            .await?;
        let issues: Vec<IssueItem> = serde_json::from_str(out.stdout.trim())
            .context("unexpected JSON from `gh issue list`")?;
        Ok(issues
            .iter()
            .find(|issue| title_matches(&issue.title, key))
            .map(|issue| Existing {
                kind: ExistingKind::Issue,
                url: issue.url.clone(),
                exact: issue.title.contains(&title_marker(key)),
            }))
    }

    async fn open_pr(&self, repo: &Path, request: &PrRequest) -> Result<String> {
        let mut args: Vec<String> = vec![
            "pr".into(),
            "create".into(),
            "--head".into(),
            request.branch.clone(),
            "--base".into(),
            request.base.clone(),
            "--title".into(),
            request.title.clone(),
            "--body-file".into(),
            "-".into(),
        ];
        if request.draft {
            args.push("--draft".into());
        }
        for reviewer in &request.reviewers {
            args.push("--reviewer".into());
            args.push(reviewer.clone());
        }
        self.create(repo, args, &request.labels, &request.body, "pull request")
            .await
    }

    async fn open_issue(&self, repo: &Path, request: &IssueRequest) -> Result<String> {
        let args: Vec<String> = vec![
            "issue".into(),
            "create".into(),
            "--title".into(),
            request.title.clone(),
            "--body-file".into(),
            "-".into(),
        ];
        self.create(repo, args, &request.labels, &request.body, "issue")
            .await
    }

    async fn item_state(&self, repo: &Path, url: &str) -> Result<IncidentStatus> {
        let (kind, args) = if is_pull_request(url) {
            (
                ExistingKind::PullRequest,
                ["pr", "view", url, "--json", "url,state,mergedAt"],
            )
        } else {
            (
                ExistingKind::Issue,
                ["issue", "view", url, "--json", "url,state,stateReason"],
            )
        };
        let out = self.gh(repo).args(args).run_ok().await?;
        let view: ItemView = serde_json::from_str(out.stdout.trim())
            .with_context(|| format!("unexpected JSON from `gh {} view`", args[0]))?;
        Ok(view.status(kind))
    }

    async fn comment(&self, repo: &Path, url: &str, body: &str) -> Result<()> {
        let what = if is_pull_request(url) { "pr" } else { "issue" };
        self.gh(repo)
            .args([what, "comment", url, "--body-file", "-"])
            .stdin(body)
            .run_ok()
            .await?;
        Ok(())
    }

    async fn list_agent_work(
        &self,
        repo: &Path,
        labels: &[String],
        limit: usize,
    ) -> Result<Vec<WorkItem>> {
        let limit = limit.clamp(1, 200).to_string();
        // Without a label, the agent's title marker finds its work.
        let filter: Vec<String> = match labels.first() {
            Some(label) => vec!["--label".into(), label.clone()],
            None => vec!["--search".into(), "traceway in:title".into()],
        };
        let mut items = Vec::new();
        for (kind, what, fields) in [
            (
                ExistingKind::Issue,
                "issue",
                "url,title,state,stateReason,createdAt,closedAt,body",
            ),
            (
                ExistingKind::PullRequest,
                "pr",
                "url,title,state,mergedAt,createdAt,closedAt,body",
            ),
        ] {
            let mut args: Vec<String> = vec![
                what.into(),
                "list".into(),
                "--state".into(),
                "all".into(),
                "--limit".into(),
                limit.clone(),
                "--json".into(),
                fields.into(),
            ];
            args.extend(filter.iter().cloned());
            let out = self.gh(repo).args(&args).run_ok().await?;
            let views: Vec<ItemView> = serde_json::from_str(out.stdout.trim())
                .with_context(|| format!("unexpected JSON from `gh {what} list`"))?;
            for view in views {
                if view.url.is_empty() || !view.title.contains("[traceway ") {
                    continue;
                }
                items.push(WorkItem {
                    status: view.status(kind),
                    url: view.url,
                    kind,
                    title: view.title,
                    created_at: view.created_at,
                    closed_at: view.closed_at.or(view.merged_at),
                    body: view.body,
                });
            }
        }
        items.sort_by_key(|item| std::cmp::Reverse(item.created_at));
        Ok(items)
    }

    /// Commit the files to a dedicated branch through a throwaway worktree
    /// and return links GitHub renders inline for anyone who can see the repo.
    async fn upload_assets(
        &self,
        repo: &Path,
        remote: &str,
        folder: &str,
        files: &[PathBuf],
    ) -> Result<Vec<UploadedAsset>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let view = self.repo_view(repo).await?;
        let branch = &self.assets_branch;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let tmp = std::env::temp_dir().join(format!("traceway-sre-assets-{stamp}"));
        let tmp_branch = format!("traceway-sre-assets-tmp-{stamp}");

        let result = async {
            let exists = git::remote_branch_exists(repo, remote, branch).await?;
            if exists {
                git::fetch(repo, remote, branch).await?;
                git::worktree_add(repo, &tmp, &tmp_branch, remote, branch).await?;
            } else {
                Cmd::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["worktree", "add", "--detach", "--quiet"])
                    .arg(&tmp)
                    .run_ok()
                    .await?;
                git::run(&tmp, &["checkout", "--quiet", "--orphan", &tmp_branch]).await?;
                git::run(&tmp, &["rm", "-rf", "--quiet", "--ignore-unmatch", "."]).await?;
                git::run(&tmp, &["clean", "-fdx", "--quiet"]).await?;
                std::fs::write(
                    tmp.join("README.md"),
                    "# Traceway SRE agent assets\n\nImages referenced from pull requests and \
                     issues opened by the Traceway SRE agent. Safe to delete once those are closed.\n",
                )?;
            }

            let target = tmp.join(folder);
            std::fs::create_dir_all(&target)?;
            let mut uploaded = Vec::new();
            for file in files {
                let original = file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let name = safe_file_name(&original);
                std::fs::copy(file, target.join(&name))
                    .with_context(|| format!("cannot copy {}", file.display()))?;
                uploaded.push(UploadedAsset {
                    file_name: original,
                    url: format!("{}/blob/{branch}/{folder}/{name}?raw=true", view.url),
                });
            }
            git::commit_all(&tmp, &format!("Add evidence images for {folder}")).await?;
            git::push(repo, remote, &tmp_branch, branch).await?;
            Ok::<_, anyhow::Error>(uploaded)
        }
        .await;

        git::worktree_cleanup(repo, &tmp, &tmp_branch).await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_url_in_gh_output() {
        let out =
            "Creating pull request for x into main in o/r\n\nhttps://github.com/o/r/pull/12\n";
        assert_eq!(
            extract_url(out).as_deref(),
            Some("https://github.com/o/r/pull/12")
        );
        assert_eq!(extract_url("nothing here"), None);
    }

    #[test]
    fn reads_item_states() {
        let view = |json: &str| serde_json::from_str::<ItemView>(json).unwrap();
        let issue = ExistingKind::Issue;
        let pr = ExistingKind::PullRequest;
        assert_eq!(
            view(r#"{"state":"OPEN"}"#).status(issue),
            IncidentStatus::Open
        );
        assert_eq!(view("{}").status(pr), IncidentStatus::Open);
        assert_eq!(
            view(r#"{"state":"CLOSED","stateReason":"NOT_PLANNED"}"#).status(issue),
            IncidentStatus::NotPlanned
        );
        assert_eq!(
            view(r#"{"state":"CLOSED","stateReason":"COMPLETED"}"#).status(issue),
            IncidentStatus::Completed
        );
        assert_eq!(
            view(r#"{"state":"CLOSED","stateReason":"DUPLICATE"}"#).status(issue),
            IncidentStatus::Duplicate
        );
        assert_eq!(
            view(r#"{"state":"MERGED"}"#).status(pr),
            IncidentStatus::Merged
        );
        assert_eq!(
            view(r#"{"state":"CLOSED"}"#).status(pr),
            IncidentStatus::Closed
        );
        assert!(is_pull_request("https://github.com/o/r/pull/3"));
        assert!(!is_pull_request("https://github.com/o/r/issues/3"));
    }

    #[test]
    fn cleans_file_names() {
        assert_eq!(safe_file_name("before fix (1).png"), "before-fix--1-.png");
        assert_eq!(safe_file_name("../../etc/passwd"), "etc-passwd");
        assert_eq!(safe_file_name("..."), "file");
    }

    #[test]
    fn push_access_accepts_an_app_and_refuses_a_reader() {
        for (permission, accepted) in [("", true), ("WRITE", true), ("READ", false)] {
            let printed = format!(r#"{{"nameWithOwner":"o/r","viewerPermission":"{permission}"}}"#);
            let view: RepoView = serde_json::from_str(&printed).unwrap();
            assert_eq!(view.push_access().is_ok(), accepted, "{permission}");
        }
    }

    #[tokio::test]
    async fn uploads_assets_to_a_new_and_then_existing_branch() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, _bare) = git::testutil::repo_with_remote(dir.path()).await;

        // A stand-in for gh that only answers `repo view`.
        let stub = dir.path().join("gh");
        std::fs::write(
            &stub,
            "#!/bin/sh\necho '{\"nameWithOwner\":\"o/r\",\"url\":\"https://github.com/o/r\",\"viewerPermission\":\"WRITE\"}'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let forge = GithubGh {
            bin: stub.to_string_lossy().to_string(),
            assets_branch: "sre-assets".into(),
        };
        let image = dir.path().join("shot one.png");
        std::fs::write(&image, b"png").unwrap();

        let first = forge
            .upload_assets(&repo, "origin", "abc-1", std::slice::from_ref(&image))
            .await
            .unwrap();
        assert_eq!(
            first[0].url,
            "https://github.com/o/r/blob/sre-assets/abc-1/shot-one.png?raw=true"
        );
        assert_eq!(first[0].file_name, "shot one.png");
        assert!(
            git::remote_branch_exists(&repo, "origin", "sre-assets")
                .await
                .unwrap()
        );

        // Second upload appends to the existing branch.
        forge
            .upload_assets(&repo, "origin", "abc-2", &[image])
            .await
            .unwrap();
        git::fetch(&repo, "origin", "sre-assets").await.unwrap();
        let tree = git::run(
            &repo,
            &["ls-tree", "-r", "--name-only", "origin/sre-assets"],
        )
        .await
        .unwrap()
        .stdout;
        assert!(tree.contains("abc-1/shot-one.png"));
        assert!(tree.contains("abc-2/shot-one.png"));
        assert!(tree.contains("README.md"));
        assert!(!tree.contains("app.txt"));

        // No stray worktrees or branches are left behind.
        let worktrees = git::run(&repo, &["worktree", "list"]).await.unwrap().stdout;
        assert_eq!(worktrees.lines().count(), 1);
        let branches = git::run(&repo, &["branch", "--list"]).await.unwrap().stdout;
        assert!(!branches.contains("assets-tmp"));
    }
}
