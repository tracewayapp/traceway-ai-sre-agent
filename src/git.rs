//! Git plumbing: fetch, worktrees, commit and push. All work happens in
//! worktrees, so the user's own checkout is never touched.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::warn;

use crate::exec::{Cmd, Output};

const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

fn git(dir: &Path) -> Cmd {
    // Never stop to ask for credentials. A daemon has nobody to answer.
    Cmd::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
}

pub async fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    git(dir).args(args).run_ok().await
}

pub async fn is_repo(path: &Path) -> bool {
    path.is_dir()
        && git(path)
            .args(["rev-parse", "--git-dir"])
            .run()
            .await
            .is_ok_and(|o| o.ok())
}

pub async fn remote_url(repo: &Path, remote: &str) -> Result<String> {
    let out = run(repo, &["remote", "get-url", remote]).await?;
    Ok(out.stdout.trim().to_string())
}

pub async fn remote_branch_exists(repo: &Path, remote: &str, branch: &str) -> Result<bool> {
    // The full ref name. A bare `main` would also match `release/main`.
    let full = format!("refs/heads/{branch}");
    let out = git(repo)
        .args(["ls-remote", "--exit-code", "--heads", remote, &full])
        .timeout(NETWORK_TIMEOUT)
        .run()
        .await?;
    Ok(out.ok() && !out.stdout.trim().is_empty())
}

pub async fn fetch(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    git(repo)
        .args(["fetch", "--no-tags", remote, &refspec])
        .timeout(NETWORK_TIMEOUT)
        .run_ok()
        .await
        .with_context(|| format!("cannot fetch {remote}/{branch} in {}", repo.display()))?;
    Ok(())
}

/// Create `path` as a new worktree on a new branch that starts at
/// `<remote>/<base>`.
pub async fn worktree_add(
    repo: &Path,
    path: &Path,
    branch: &str,
    remote: &str,
    base: &str,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let start = format!("{remote}/{base}");
    git(repo)
        .args(["worktree", "add", "--no-track", "-b", branch])
        .arg(path)
        .arg(&start)
        .run_ok()
        .await
        .with_context(|| format!("cannot create worktree for {}", repo.display()))?;
    Ok(())
}

/// Remove a worktree and its local branch. Never fails: cleanup must always
/// make as much progress as it can.
pub async fn worktree_cleanup(repo: &Path, path: &Path, branch: &str) {
    if path.exists() {
        let removed = git(repo)
            .args(["worktree", "remove", "--force"])
            .arg(path)
            .run()
            .await
            .is_ok_and(|o| o.ok());
        if !removed
            && path.exists()
            && let Err(err) = std::fs::remove_dir_all(path)
        {
            warn!("could not delete worktree {}: {err}", path.display());
        }
    }
    let _ = git(repo).args(["worktree", "prune"]).run().await;
    if !branch.is_empty() {
        let _ = git(repo).args(["branch", "-D", branch]).run().await;
    }
}

/// Paths with uncommitted changes, untracked files included.
pub async fn changed_files(worktree: &Path) -> Result<Vec<String>> {
    let out = run(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .await?;
    Ok(out
        .stdout
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let path = &l[3..];
            // Renames print as `old -> new`. Keep the new name.
            path.rsplit(" -> ")
                .next()
                .unwrap_or(path)
                .trim_matches('"')
                .to_string()
        })
        .collect())
}

/// Everything that differs from the last commit as one patch `git apply`
/// accepts: edits, deletions and new files, binary ones included. The index
/// is left staged, which is fine for a worktree about to be removed.
pub async fn patch_of_changes(worktree: &Path) -> Result<String> {
    run(worktree, &["add", "-A"]).await?;
    let out = run(worktree, &["diff", "--cached", "--binary", "HEAD"]).await?;
    Ok(out.stdout)
}

pub async fn discard_changes(worktree: &Path) -> Result<()> {
    run(worktree, &["reset", "--hard", "--quiet"]).await?;
    run(worktree, &["clean", "-fd", "--quiet"]).await?;
    Ok(())
}

/// Stage everything and commit. Hooks are skipped because nobody is there
/// to fix what they complain about. CI on the PR is the gate.
pub async fn commit_all(worktree: &Path, message: &str) -> Result<String> {
    run(worktree, &["add", "-A"]).await?;
    git(worktree)
        .args(["commit", "--no-verify", "--quiet", "-F", "-"])
        .stdin(message)
        .run_ok()
        .await
        .context("git commit failed. Check that user.name and user.email are set")?;
    let out = run(worktree, &["rev-parse", "HEAD"]).await?;
    Ok(out.stdout.trim().to_string())
}

/// `git show --stat` for the last commit, without the header.
pub async fn last_commit_stat(worktree: &Path) -> String {
    match run(worktree, &["show", "--stat", "--format=", "HEAD"]).await {
        Ok(out) => out.stdout.trim_end().to_string(),
        Err(_) => String::new(),
    }
}

/// Push a local branch. Runs in the main checkout, not the worktree, so a
/// remote configured with a relative path still resolves.
pub async fn push(
    repo: &Path,
    remote: &str,
    local_branch: &str,
    remote_branch: &str,
) -> Result<()> {
    let refspec = format!("refs/heads/{local_branch}:refs/heads/{remote_branch}");
    git(repo)
        .args(["push", "--no-verify", remote, &refspec])
        .timeout(NETWORK_TIMEOUT)
        .run_ok()
        .await
        .with_context(|| format!("cannot push {remote_branch} to {remote}"))?;
    Ok(())
}

#[cfg(test)]
pub mod testutil {
    use super::*;
    use std::path::PathBuf;

    /// A repo with one commit on `main` and a bare `origin` next to it.
    pub async fn repo_with_remote(root: &Path) -> (PathBuf, PathBuf) {
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        Cmd::new("git")
            .args(["init", "--bare", "--quiet", "-b", "main"])
            .arg(&bare)
            .run_ok()
            .await
            .unwrap();
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["config", "user.email", "sre@example.com"],
            vec!["config", "user.name", "SRE Test"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            run(&repo, &args).await.unwrap();
        }
        std::fs::write(repo.join("app.txt"), "broken\n").unwrap();
        run(&repo, &["add", "-A"]).await.unwrap();
        run(&repo, &["commit", "--quiet", "-m", "init"])
            .await
            .unwrap();
        run(&repo, &["remote", "add", "origin", bare.to_str().unwrap()])
            .await
            .unwrap();
        run(&repo, &["push", "--quiet", "origin", "main"])
            .await
            .unwrap();
        (repo, bare)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worktree_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, bare) = testutil::repo_with_remote(dir.path()).await;
        assert!(is_repo(&repo).await);
        assert!(!is_repo(dir.path()).await);
        assert!(remote_branch_exists(&repo, "origin", "main").await.unwrap());
        assert!(!remote_branch_exists(&repo, "origin", "nope").await.unwrap());

        let wt = dir.path().join("work").join("job1").join("repo");
        fetch(&repo, "origin", "main").await.unwrap();
        worktree_add(&repo, &wt, "sre/fix-abc", "origin", "main")
            .await
            .unwrap();
        assert!(changed_files(&wt).await.unwrap().is_empty());

        std::fs::write(wt.join("app.txt"), "fixed\n").unwrap();
        std::fs::write(wt.join("new file.txt"), "x\n").unwrap();
        let changed = changed_files(&wt).await.unwrap();
        assert_eq!(changed.len(), 2);
        assert!(changed.contains(&"new file.txt".to_string()));

        let sha = commit_all(&wt, "Fix the thing\n\nBody").await.unwrap();
        assert_eq!(sha.len(), 40);
        assert!(last_commit_stat(&wt).await.contains("app.txt"));
        push(&repo, "origin", "sre/fix-abc", "sre/fix-abc")
            .await
            .unwrap();
        assert!(
            remote_branch_exists(&repo, "origin", "sre/fix-abc")
                .await
                .unwrap()
        );

        worktree_cleanup(&repo, &wt, "sre/fix-abc").await;
        assert!(!wt.exists());
        let branches = run(&repo, &["branch", "--list"]).await.unwrap().stdout;
        assert!(!branches.contains("sre/fix-abc"));
        // The user's checkout was never touched.
        assert_eq!(
            std::fs::read_to_string(repo.join("app.txt")).unwrap(),
            "broken\n"
        );
        assert!(bare.exists());
    }

    #[tokio::test]
    async fn remote_branch_check_matches_the_whole_name() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, _) = testutil::repo_with_remote(dir.path()).await;
        run(
            &repo,
            &["push", "--quiet", "origin", "main:refs/heads/team/staging"],
        )
        .await
        .unwrap();
        assert!(
            remote_branch_exists(&repo, "origin", "team/staging")
                .await
                .unwrap()
        );
        // `git ls-remote` matches a bare name against the tail of every
        // ref, so `staging` alone would also find `team/staging`.
        assert!(
            !remote_branch_exists(&repo, "origin", "staging")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn discard_removes_edits_and_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, _) = testutil::repo_with_remote(dir.path()).await;
        std::fs::write(repo.join("app.txt"), "edited\n").unwrap();
        std::fs::write(repo.join("scratch.log"), "x\n").unwrap();
        discard_changes(&repo).await.unwrap();
        assert!(changed_files(&repo).await.unwrap().is_empty());
    }
}
