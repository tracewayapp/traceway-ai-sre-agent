//! End-to-end tests. The real binary runs against a real git repo with a
//! local bare remote. `traceway`, `traceway-write`, `gh` and `claude` are
//! shell stubs that record how they were called.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_traceway-sre-agent");
const HASH: &str = "927eb0316311e138";
const PROJECT: &str = "11111111-2222-3333-4444-555555555555";

const TRACEWAY_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/traceway.log"
case "$1 $2" in
  "version "*) echo '{"version":"2.0.20"}' ;;
  "profiles list") echo '{"current":"test","data":[{"name":"test","url":"http://localhost:1","username":"sre@example.com","current":true}]}' ;;
  "projects list") echo '[{"id":"11111111-2222-3333-4444-555555555555","name":"Demo","role":"owner"}]' ;;
  "pages list") if [ -f "$STUB_DIR/acked" ]; then echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}'; else cat "$STUB_DIR/pages.json"; fi ;;
  "pages show") cat "$STUB_DIR/page.json" ;;
  "exceptions show") cat "$STUB_DIR/exception.json" ;;
  "exceptions list") echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}' ;;
  "notification-history list") echo '{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}' ;;
  *) echo '{"error":"usage_error","message":"unknown command","exit_code":2}' >&2; exit 2 ;;
esac
"#;

const TRACEWAY_WRITE_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/traceway-write.log"
case "$1 $2" in
  "version "*) echo '{"version":"2.0.20"}' ;;
  "profiles list") echo '{"current":"default","data":[{"name":"default","url":"http://localhost:1","username":"sre@example.com","current":true}]}' ;;
  "projects list") echo '[{"id":"11111111-2222-3333-4444-555555555555","name":"Demo","role":"owner"}]' ;;
  "pages ack")
    if [ -f "$STUB_DIR/acked" ]; then
      echo '{"error":"api_error","message":"{\"error\":\"Page is not open\",\"status\":\"acknowledged\"}","exit_code":1}' >&2; exit 1
    fi
    # Opt-in: behave like the server, where an acknowledged page is no longer open.
    if [ -f "$STUB_DIR/ack-closes-page" ]; then touch "$STUB_DIR/acked"; fi
    echo '{"action":"acknowledge","id":42,"message":"Acknowledged page 42."}' ;;
  *) echo '{"error":"usage_error","message":"unknown command","exit_code":2}' >&2; exit 2 ;;
esac
"#;

const GH_STUB: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/gh.log"
case "$1 $2" in
  "--version "*) echo "gh version 2.96.0 (stub)" ;;
  "auth status") exit 0 ;;
  "repo view") echo '{"nameWithOwner":"acme/demo","url":"https://github.com/acme/demo","viewerPermission":"WRITE"}' ;;
  "label create") exit 0 ;;
  "pr list")
    # open-prs-<repo folder>.json answers for one repo only.
    if [ -f "$STUB_DIR/open-prs-$(basename "$PWD").json" ]; then cat "$STUB_DIR/open-prs-$(basename "$PWD").json"
    elif [ -f "$STUB_DIR/open-prs.json" ]; then cat "$STUB_DIR/open-prs.json"; else echo '[]'; fi ;;
  "issue list") echo '[]' ;;
  "pr create") cat > "$STUB_DIR/pr-body.md"; echo "https://github.com/acme/demo/pull/7" ;;
  "issue create") cat > "$STUB_DIR/issue-body.md"; echo "https://github.com/acme/demo/issues/8" ;;
  *) exit 1 ;;
esac
"#;

const CLAUDE_STUB: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "9.9.9 (Claude Code stub)"; exit 0; fi
prompt=$(cat)
printf '%s\n' "$@" > "$STUB_DIR/claude-args.log"
printf '%s' "$prompt" > "$STUB_DIR/claude-prompt.txt"
printf '%s' "$PATH" > "$STUB_DIR/claude-path.txt"
env > "$STUB_DIR/claude-env.txt"
evidence=$(printf '%s\n' "$prompt" | sed -n 's/^- evidence folder: //p')
key=$(printf '%s\n' "$prompt" | sed -n 's/^- key: //p')
report() {
  cat <<EOF
{"type":"result","subtype":"success","is_error":false,"num_turns":5,"total_cost_usd":0.42,"session_id":"s-1","result":"done","structured_output":{"status":"$1","key":"$key","title":"App text was broken","impact":"IMPACT-TEXT","root_cause":"ROOT-CAUSE-TEXT","reasoning":"REASONING-TEXT","fix_summary":"FIX-TEXT","verification":"VERIFY-TEXT","why_not_fixed":"$2","next_steps":"NEXT-TEXT","confidence":"high","evidence":[{"caption":"State before the fix","file":"01-before.txt"}]}}
EOF
}
case "$STUB_SCENARIO" in
  smoke)
    echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}' ;;
  fixed)
    traceway exceptions show from-the-agent > /dev/null 2>&1
    printf '$ cat app.txt\nbroken\n' > "$evidence/01-before.txt"
    echo "fixed" > app.txt
    report fixed "" ;;
  not_fixed)
    echo "half an idea" > app.txt
    printf '$ cat app.txt\nbroken\n' > "$evidence/01-before.txt"
    report not_fixed "WHY-NOT-TEXT" ;;
  claims_fix)
    report fixed "" ;;
  slow)
    # Works until the test says go, like a job that takes a while.
    while [ ! -f "$STUB_DIR/go" ]; do sleep 0.1; done
    printf '$ cat app.txt\nbroken\n' > "$evidence/01-before.txt"
    echo "fixed" > app.txt
    report fixed "" ;;
  crash)
    echo "boom" >&2; exit 1 ;;
esac
"#;

struct Env {
    _root: tempfile::TempDir,
    dir: PathBuf,
    repo: PathBuf,
    bare: PathBuf,
    stubs: PathBuf,
    config: PathBuf,
}

fn sh(dir: &Path, command: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`{command}` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn setup(extra_traceway: &str, extra_runtime: &str) -> Env {
    let root = tempfile::tempdir().unwrap();
    // Canonical, so paths match what git prints on macOS (/private/var).
    let dir = root.path().canonicalize().unwrap();
    let repo = dir.join("demo");
    let bare = dir.join("origin.git");
    let stubs = dir.join("stubs");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&stubs).unwrap();

    sh(&dir, "git init --bare --quiet -b main origin.git");
    sh(
        &repo,
        "git init --quiet -b main && git config user.email sre@example.com && \
         git config user.name 'SRE Test' && git config commit.gpgsign false && \
         echo broken > app.txt && git add -A && git commit --quiet -m init && \
         git remote add origin ../origin.git && git push --quiet origin main",
    );

    write_stub(&stubs, "traceway", TRACEWAY_STUB);
    write_stub(&stubs, "traceway-write", TRACEWAY_WRITE_STUB);
    write_stub(&stubs, "gh", GH_STUB);
    write_stub(&stubs, "claude", CLAUDE_STUB);

    let page = format!(
        r#"{{"id":42,"organizationId":3,"projectId":"{PROJECT}","ruleId":7,"ruleName":"New errors","ruleType":"new_error","subject":"New error in Demo","body":"New error\n\nException ID: 0b7e7d0c-1111-2222-3333-444455556666\nHash: {HASH}\nOccurred at: 2026-11-25 21:55:32 UTC","url":"/issues/{HASH}","severity":"critical","urgency":"high","status":"open","eventCount":1,"createdAt":"2026-11-25T21:56:00Z","issueHash":"{HASH}"}}"#
    );
    fs::write(
        stubs.join("pages.json"),
        format!(r#"{{"data":[{page}],"pagination":{{"page":1,"pageSize":100,"total":1,"totalPages":1}}}}"#),
    )
    .unwrap();
    fs::write(
        stubs.join("page.json"),
        format!(
            r#"{{"page":{page},"notifications":[{{"id":1,"pageId":42,"level":1,"iteration":0,"userId":12,"targetDesc":"Sam","methodType":"email","status":"sent","sentAt":"2026-11-25T21:56:05Z"}}],"users":{{"12":"Sam"}}}}"#
        ),
    )
    .unwrap();
    fs::write(
        stubs.join("exception.json"),
        format!(
            r#"{{"group":{{"exceptionHash":"{HASH}","stackTrace":"boom\nmain()","firstSeen":"2026-11-25T21:55:32Z","lastSeen":"2026-11-25T23:10:00Z","count":9}},"occurrences":[{{"id":"0b7e7d0c-1111-2222-3333-444455556666","exceptionHash":"{HASH}","stackTrace":"boom\nmain() app.txt:1","recordedAt":"2026-11-25T23:10:00Z","traceId":"trace123","serverName":"api-1","appVersion":"1.4.2"}},{{"id":"0b7e7d0c-1111-2222-3333-444455556667","recordedAt":"2026-11-25T21:55:32Z"}}],"pagination":{{"page":1,"pageSize":100,"total":2,"totalPages":1}},"relatedEntity":{{"traceType":"endpoint","id":"0b7e7d0c-1111-2222-3333-444455556668","name":"GET /api/demo","statusCode":500,"duration":1500000,"recordedAt":"2026-11-25T23:10:00Z","traceId":"trace123"}}}}"#
        ),
    )
    .unwrap();

    let config = dir.join("config.yaml");
    fs::write(
        &config,
        format!(
            r#"agent:
  tool: claude-code
  model: opus
  effort: high
  timeout_minutes: 2
  binary: {stubs}/claude
traceway:
  server_url: http://localhost:1
  profile: test
  poll_interval_seconds: 5
  binary: {stubs}/traceway
  write_binary: {stubs}/traceway-write
  skills_dir: {dir}/no-skill-here
{extra_traceway}
forge:
  binary: {stubs}/gh
projects:
  - traceway_project: Demo
    repos:
      - path: {repo}
        allowed_commands: ["cargo test"]
runtime:
  work_dir: {dir}/work
  state_file: {dir}/state/state.json
  log_dir: {dir}/logs
{extra_runtime}
"#,
            stubs = stubs.display(),
            dir = dir.display(),
            repo = repo.display(),
        ),
    )
    .unwrap();

    Env {
        _root: root,
        dir,
        repo,
        bare,
        stubs,
        config,
    }
}

impl Env {
    fn run(&self, scenario: &str, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env("STUB_DIR", &self.stubs)
            .env("STUB_SCENARIO", scenario)
            .env("GH_TOKEN", "must-not-reach-the-agent")
            .output()
            .unwrap()
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.stubs.join(name)).unwrap_or_default()
    }

    fn remote_branches(&self) -> String {
        sh(&self.bare, "git branch --list --format='%(refname:short)'")
    }

    fn state(&self) -> serde_json::Value {
        let text = fs::read_to_string(self.dir.join("state/state.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// Nothing of a job may remain on disk or in git.
    fn assert_clean(&self) {
        let leftovers: Vec<_> = fs::read_dir(self.dir.join("work"))
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "job folders left behind: {leftovers:?}"
        );
        let worktrees = sh(&self.repo, "git worktree list");
        assert_eq!(worktrees.lines().count(), 1, "worktrees left: {worktrees}");
        let branches = sh(&self.repo, "git branch --list --format='%(refname:short)'");
        assert_eq!(branches.trim(), "main", "local branches left: {branches}");
        assert_eq!(
            fs::read_to_string(self.repo.join("app.txt")).unwrap(),
            "broken\n"
        );
        assert_eq!(self.state()["active_jobs"], serde_json::json!({}));
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn fix_opens_a_pull_request_acknowledges_and_cleans_up() {
    let env = setup("", "");
    let out = env.run("fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));

    // The fix was pushed to a fresh branch, and only there.
    let branches = env.remote_branches();
    let branch = branches
        .lines()
        .find(|b| b.starts_with(&format!("traceway-sre/fix-{HASH}-")))
        .unwrap_or_else(|| panic!("no fix branch in: {branches}\n{}", text(&out)));
    assert_eq!(
        sh(&env.bare, &format!("git show {branch}:app.txt")).trim(),
        "fixed"
    );
    assert_eq!(sh(&env.bare, "git show main:app.txt").trim(), "broken");
    let message = sh(&env.bare, &format!("git log -1 --format=%B {branch}"));
    assert!(message.starts_with("fix: App text was broken"));
    assert!(message.contains(&format!("Traceway-Issue: {HASH}")));

    // The PR was opened as a draft with the marker in its title.
    let gh = env.log("gh.log");
    let create = gh
        .lines()
        .find(|l| l.starts_with("pr create"))
        .expect("no pr create");
    assert!(create.contains(&format!("--head {branch}")));
    assert!(create.contains("--base main"));
    assert!(create.contains("--draft"));
    assert!(create.contains(&format!("fix: App text was broken [traceway {HASH}]")));
    assert!(create.contains("--label traceway-sre"));
    assert!(!gh.contains("issue create"));

    // The body carries the detection facts, the analysis and the evidence.
    let body = env.log("pr-body.md");
    for expected in [
        "on-call page #42",
        "## Impact\n\nIMPACT-TEXT",
        "## What went wrong\n\nROOT-CAUSE-TEXT",
        "## The fix\n\nFIX-TEXT",
        "### Verification\n\nVERIFY-TEXT",
        "REASONING-TEXT",
        "| **Occurrences** | 9 |",
        "`GET /api/demo`",
        "Escalation level 1: `email` to `Sam` (sent)",
        "xychart-beta",
        "State before the fix (01-before.txt)",
        "$ cat app.txt",
        "app.txt | 2 +-",
        "$0.42",
        "`opus`",
        "http://localhost:1/issues/927eb0316311e138?projectId=11111111-2222-3333-4444-555555555555",
        "acknowledged once this pull request was opened",
    ] {
        assert!(
            body.contains(expected),
            "PR body is missing {expected:?}\n{body}"
        );
    }

    // The page was acknowledged through the write CLI, after the PR.
    let writes = env.log("traceway-write.log");
    assert!(
        writes.contains(&format!("pages ack 42 --project {PROJECT} -o json --yes")),
        "{writes}"
    );

    // The coding tool ran restricted, with the model and effort asked for.
    let args = env.log("claude-args.log");
    for expected in [
        "-p",
        "--model",
        "opus",
        "--effort",
        "high",
        "--json-schema",
        "--plugin-dir",
        "--allowedTools",
        "Bash(traceway *)",
        "Bash(cargo test *)",
        "acceptEdits",
    ] {
        assert!(
            args.lines().any(|l| l == expected),
            "claude was not given {expected:?}"
        );
    }
    assert!(!args.contains("dangerously"));
    assert!(!args.contains("traceway-write"));

    // It saw the pinned shim first on PATH, and no forge token.
    let path = env.log("claude-path.txt");
    assert!(path.split(':').next().unwrap().ends_with("/bin"), "{path}");
    assert!(env.log("traceway.log").contains(&format!(
        "exceptions show from-the-agent --profile test --project {PROJECT}"
    )));
    assert!(
        !env.log("claude-env.txt")
            .contains("must-not-reach-the-agent")
    );

    // The prompt names the skill and holds no free text from the alert.
    let prompt = env.log("claude-prompt.txt");
    assert!(prompt.contains("traceway-sre:fix"));
    assert!(prompt.contains(&format!("- issue hash: {HASH}")));
    assert!(prompt.contains("- occurrence id: 0b7e7d0c-1111-2222-3333-444455556666"));
    assert!(!prompt.contains("New error in Demo"));

    env.assert_clean();
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "pr_opened");
    assert_eq!(
        state["handled"][HASH]["urls"][0],
        "https://github.com/acme/demo/pull/7"
    );
    assert!(env.dir.join("logs").read_dir().unwrap().count() >= 1);

    // A second run sees the same open page and does nothing.
    let out = env.run("fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.log("gh.log").matches("pr create").count(), 1);
    assert_eq!(
        env.log("traceway-write.log").matches("pages ack").count(),
        1
    );
}

#[test]
fn no_fix_opens_an_issue_and_leaves_the_page_open() {
    let env = setup("", "");
    let out = env.run("not_fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));

    let gh = env.log("gh.log");
    let create = gh
        .lines()
        .find(|l| l.starts_with("issue create"))
        .expect("no issue create");
    assert!(create.contains(&format!(
        "Traceway alert not auto-fixed: App text was broken [traceway {HASH}]"
    )));
    assert!(!gh.contains("pr create"));

    let body = env.log("issue-body.md");
    // Same pattern as a pull request: impact, cause, then the proposed fix.
    assert!(body.contains("## Impact\n\nIMPACT-TEXT"), "{body}");
    assert!(body.contains("## What went wrong\n\nROOT-CAUSE-TEXT"));
    assert!(body.contains(
        "## Proposed fix\n\nFIX-TEXT\n\n### Why the agent did not make this change\n\nWHY-NOT-TEXT"
    ));
    assert!(body.contains("### Next steps\n\nNEXT-TEXT"));
    assert!(body.contains("did not report a fix, so those changes were discarded"));
    assert!(body.contains("left open on purpose, so it keeps escalating to a person"));
    assert!(body.contains("State before the fix (01-before.txt)"));

    // Nothing was pushed, and the page was not acknowledged.
    assert_eq!(env.remote_branches().trim(), "main");
    assert!(!env.log("traceway-write.log").contains("pages ack"));

    env.assert_clean();
    assert_eq!(env.state()["handled"][HASH]["outcome"], "issue_opened");
}

#[test]
fn a_claimed_fix_without_changes_becomes_an_issue() {
    let env = setup("  acknowledge: on_any_outcome", "");
    let out = env.run("claims_fix", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));

    assert!(!env.log("gh.log").contains("pr create"));
    let body = env.log("issue-body.md");
    assert!(
        body.contains("reported a fix but left no file changes"),
        "{body}"
    );
    // on_any_outcome acknowledges for an issue too.
    assert!(env.log("traceway-write.log").contains("pages ack 42"));
    env.assert_clean();
}

#[test]
fn a_crashing_tool_is_retried_then_reported() {
    // With no cooldown, one --once run makes both attempts back to back.
    let env = setup("", "  retry_cooldown_minutes: 0");
    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    let output = text(&out);
    assert!(output.contains("attempt 1 of 2 failed"), "{output}");

    // The last attempt opens an issue that says why, with the detection facts.
    let gh = env.log("gh.log");
    assert_eq!(gh.matches("issue create").count(), 1);
    assert!(!gh.contains("pr create"));
    let body = env.log("issue-body.md");
    assert!(body.contains("The coding agent run failed"), "{body}");
    assert!(body.contains("on-call page #42"));
    assert!(body.contains("| **Attempt** | 2 |"));
    assert_eq!(env.state()["handled"][HASH]["outcome"], "issue_opened");
    assert_eq!(env.state()["handled"][HASH]["attempts"], 2);
    assert!(!env.log("traceway-write.log").contains("pages ack"));
    env.assert_clean();

    // The raw tool output of both attempts is kept for debugging.
    let logs: Vec<_> = fs::read_dir(env.dir.join("logs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(!logs.is_empty());
    assert!(
        logs.iter()
            .all(|l| fs::read_to_string(l.path()).unwrap().contains("boom"))
    );
}

#[test]
fn a_failed_attempt_waits_for_the_cooldown() {
    let env = setup("", "");
    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    // One attempt, nothing published, and the retry is left for later.
    assert!(!env.log("gh.log").contains("create"));
    assert_eq!(env.state()["handled"][HASH]["outcome"], "failed");
    assert_eq!(env.state()["handled"][HASH]["attempts"], 1);
    env.assert_clean();
}

#[test]
fn a_page_acknowledged_on_pickup_is_still_retried() {
    let env = setup("  acknowledge: on_pickup", "");
    // As on a real server, acknowledging takes the page out of the open list.
    fs::write(env.stubs.join("ack-closes-page"), "").unwrap();

    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(env.log("traceway-write.log").contains("pages ack 42"));
    assert!(env.stubs.join("acked").exists());
    assert!(!env.log("gh.log").contains("create"));
    assert_eq!(env.state()["handled"][HASH]["outcome"], "failed");
    assert_eq!(env.state()["handled"][HASH]["attempts"], 1);
    env.assert_clean();

    // A later run no longer finds the page in the open list. It still owes
    // the second attempt, because nobody else is being paged any more.
    let no_cooldown = fs::read_to_string(&env.config)
        .unwrap()
        .replace("runtime:\n", "runtime:\n  retry_cooldown_minutes: 0\n");
    fs::write(&env.config, no_cooldown).unwrap();
    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        env.log("gh.log").matches("issue create").count(),
        1,
        "{}",
        text(&out)
    );
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "issue_opened");
    assert_eq!(state["handled"][HASH]["attempts"], 2);
    assert_eq!(state["retries"], serde_json::json!({}));
    env.assert_clean();

    // Finished work is not picked up a third time.
    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.log("gh.log").matches("issue create").count(), 1);
}

#[test]
fn a_second_page_for_a_failing_issue_shares_attempts_and_cooldown() {
    let env = setup("", "");
    // Two open pages about the same issue.
    let pages = fs::read_to_string(env.stubs.join("pages.json")).unwrap();
    let one = pages
        .strip_prefix(r#"{"data":["#)
        .and_then(|p| p.split_once(r#"],"pagination""#))
        .map(|(page, _)| page.to_string())
        .unwrap();
    let two = one
        .replacen(r#""id":42"#, r#""id":43"#, 1)
        .replace("21:56:00Z", "21:57:00Z");
    fs::write(
        env.stubs.join("pages.json"),
        format!(
            r#"{{"data":[{one},{two}],"pagination":{{"page":1,"pageSize":100,"total":2,"totalPages":1}}}}"#
        ),
    )
    .unwrap();

    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    // One attempt for the issue. The second page must not start another
    // run right away, inside the cooldown, as a fresh "attempt 1".
    let jobs = env
        .log("traceway.log")
        .matches(&format!("exceptions show {HASH} --page-size 100"))
        .count();
    assert_eq!(jobs, 1, "{}", text(&out));
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "failed");
    assert_eq!(state["handled"][HASH]["attempts"], 1);
    assert_eq!(
        state["handled"][HASH]["uids"],
        serde_json::json!(["page:42"])
    );

    // After the cooldown the next attempt is the last one, whichever page
    // it is started for.
    let no_cooldown = fs::read_to_string(&env.config)
        .unwrap()
        .replace("runtime:\n", "runtime:\n  retry_cooldown_minutes: 0\n");
    fs::write(&env.config, no_cooldown).unwrap();
    fs::write(
        env.stubs.join("pages.json"),
        format!(
            r#"{{"data":[{two}],"pagination":{{"page":1,"pageSize":100,"total":1,"totalPages":1}}}}"#
        ),
    )
    .unwrap();
    let out = env.run("crash", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.log("gh.log").matches("issue create").count(), 1);
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "issue_opened");
    assert_eq!(state["handled"][HASH]["attempts"], 2);
    env.assert_clean();
}

#[test]
fn an_open_pull_request_for_the_same_issue_is_not_duplicated() {
    let env = setup("", "");
    fs::write(
        env.stubs.join("open-prs.json"),
        format!(
            r#"[{{"url":"https://github.com/acme/demo/pull/3","headRefName":"traceway-sre/fix-{HASH}-20261101000000","title":"fix: earlier"}}]"#
        ),
    )
    .unwrap();
    let out = env.run("fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));

    assert!(!env.log("gh.log").contains("create"));
    assert!(
        env.log("claude-prompt.txt").is_empty(),
        "the coding tool should not have run"
    );
    // The existing PR counts as the fix, so the page is acknowledged.
    assert!(env.log("traceway-write.log").contains("pages ack 42"));
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "covered");
    assert_eq!(
        state["handled"][HASH]["urls"][0],
        "https://github.com/acme/demo/pull/3"
    );
}

#[test]
fn an_open_pull_request_in_a_second_repo_covers_the_issue() {
    let env = setup("", "");
    // The project spans two repos, and the earlier fix only touched the second.
    sh(
        &env.dir,
        "git clone --quiet origin.git web && cd web && git config user.email sre@example.com && \
         git config user.name 'SRE Test'",
    );
    let config = fs::read_to_string(&env.config).unwrap().replace(
        "        allowed_commands: [\"cargo test\"]\n",
        &format!(
            "        allowed_commands: [\"cargo test\"]\n      - path: {}/web\n",
            env.dir.display()
        ),
    );
    fs::write(&env.config, config).unwrap();
    fs::write(
        env.stubs.join("open-prs-web.json"),
        format!(
            r#"[{{"url":"https://github.com/acme/web/pull/5","headRefName":"traceway-sre/fix-{HASH}-20261101000000","title":"fix: earlier"}}]"#
        ),
    )
    .unwrap();

    let out = env.run("fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!env.log("gh.log").contains("create"), "{}", text(&out));
    assert!(
        env.log("claude-prompt.txt").is_empty(),
        "the coding tool should not have run"
    );
    let state = env.state();
    assert_eq!(state["handled"][HASH]["outcome"], "covered");
    assert_eq!(
        state["handled"][HASH]["urls"][0],
        "https://github.com/acme/web/pull/5"
    );
}

#[test]
fn dry_run_changes_nothing() {
    let env = setup("", "");
    let out = env.run("fixed", &["--once", "--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("dry run: page:42"), "{stdout}");
    assert!(stdout.contains("<summary>How Traceway detected it"));
    assert!(stdout.contains("| **Occurrences** | 9 |"));
    assert!(stdout.contains(&format!("traceway-sre/fix-{HASH}-<timestamp>")));

    assert!(!env.log("gh.log").contains("create"));
    assert!(env.log("claude-prompt.txt").is_empty());
    assert!(env.log("traceway-write.log").is_empty());
    assert_eq!(env.remote_branches().trim(), "main");
    assert!(!env.dir.join("state/state.json").exists());
}

#[test]
fn leftovers_from_a_killed_run_are_swept_at_startup() {
    let env = setup("", "");
    // Simulate a worker that died mid-job: a worktree, a job folder, and a
    // state file that still lists them.
    let job_dir = env.dir.join("work/deadbeefdeadbeef-20261101000000");
    let worktree = job_dir.join("repos/demo");
    fs::create_dir_all(job_dir.join("repos")).unwrap();
    sh(
        &env.repo,
        &format!(
            "git worktree add --quiet -b traceway-sre/fix-deadbeefdeadbeef-20261101000000 '{}' main",
            worktree.display()
        ),
    );
    fs::create_dir_all(env.dir.join("state")).unwrap();
    fs::write(
        env.dir.join("state/state.json"),
        serde_json::json!({
            "version": 0,
            "handled": {},
            "active_jobs": {
                "deadbeefdeadbeef-20261101000000": {
                    "key": "deadbeefdeadbeef",
                    "started_at": "2026-11-01T00:00:00Z",
                    "job_dir": job_dir,
                    "worktrees": [{
                        "repo": env.repo,
                        "path": worktree,
                        "branch": "traceway-sre/fix-deadbeefdeadbeef-20261101000000"
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    // No pending pages this time.
    fs::write(
        env.stubs.join("pages.json"),
        r#"{"data":[],"pagination":{"page":1,"pageSize":100,"total":0,"totalPages":0}}"#,
    )
    .unwrap();

    let out = env.run("fixed", &["--once"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("left behind by an earlier run"));
    assert!(!job_dir.exists());
    env.assert_clean();
}

#[test]
fn check_passes_on_a_working_setup_and_fails_on_a_broken_one() {
    let env = setup("", "");
    let out = env.run("smoke", &["--check"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for expected in [
        "PASS  config file",
        "PASS  Claude Code: 9.9.9",
        "PASS  GitHub: gh version 2.96.0 (stub), logged in",
        "PASS  traceway CLI: 2.0.20",
        "PASS  traceway-write CLI: 2.0.20",
        "PASS  profile: 'test' at http://localhost:1 as sre@example.com",
        "PASS  project: Demo (11111111-2222-3333-4444-555555555555) -> 1 repo(s)",
        "PASS  on-call pages: Demo: 1 open right now",
        "PASS  write profile: 'default' at http://localhost:1 is logged in",
        "NOTE  agent writes",
        "PASS  demo:",
        "acme/demo (write)",
        "WARN  Traceway skill",
        "PASS  live test: answered \"ok\"",
        "0 failed",
    ] {
        assert!(
            stdout.contains(expected),
            "check output is missing {expected:?}\n{stdout}"
        );
    }

    // Point the config at a profile that does not exist.
    let broken = fs::read_to_string(&env.config)
        .unwrap()
        .replace("profile: test", "profile: nope");
    fs::write(&env.config, broken).unwrap();
    let out = env.run("smoke", &["--check", "--offline"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!out.status.success());
    assert!(stdout.contains("FAIL  profile: 'nope' does not exist. Run: traceway login --url http://localhost:1 --profile nope"), "{stdout}");
    assert!(stdout.contains("NOTE  live test: skipped because of --offline"));
}

#[test]
fn a_bad_config_exits_with_the_config_error_code() {
    let env = setup("", "");
    fs::write(&env.config, "agent:\n  tool: copilot\n").unwrap();
    let out = env.run("fixed", &["--once"]);
    assert_eq!(out.status.code(), Some(78), "{}", text(&out));
    let out = env.run("fixed", &["supervise"]);
    assert_eq!(out.status.code(), Some(78));
}

// ---------------------------------------------------------- auto update

/// Wait for a child, and fail the test when it is still running after
/// `seconds`, so a supervisor that never restarts cannot hang the suite.
fn wait_for_exit(mut child: std::process::Child, seconds: u64, what: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("{what} did not exit within {seconds}s\n{}", text(&out));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

fn wait_until(seconds: u64, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Serve one release on localhost the way GitHub does: the latest tag, its
/// checksums and the archive for this machine. Returns the base URL.
fn serve_release(version: &str, binary: &str) -> String {
    use std::io::{Read, Write};

    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", arch) => format!("{arch}-unknown-linux-musl"),
        (_, arch) => format!("{arch}-apple-darwin"),
    };
    let mut header = tar::Header::new_gnu();
    header.set_size(binary.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gz);
    archive
        .append_data(
            &mut header,
            format!("traceway-sre-agent-{target}/traceway-sre-agent"),
            binary.as_bytes(),
        )
        .unwrap();
    let archive = archive.into_inner().unwrap().finish().unwrap();
    let sum: String = ring::digest::digest(&ring::digest::SHA256, &archive)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let name = format!("traceway-sre-agent-{target}.tar.gz");
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "/releases/latest".into(),
            format!(r#"{{"tag_name":"v{version}"}}"#).into_bytes(),
        ),
        (
            format!("/releases/download/v{version}/checksums.txt"),
            format!("{sum}  {name}\n").into_bytes(),
        ),
        (format!("/releases/download/v{version}/{name}"), archive),
    ];

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => request.push(byte[0]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).to_string();
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let (status, body) = match files.iter().find(|(p, _)| p == path) {
                Some((_, body)) => ("200 OK", body.clone()),
                None => ("404 Not Found", b"not found".to_vec()),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    url
}

/// The "new release": reports its version, and when it is started for real
/// it records how, in place of running a supervisor.
const NEW_RELEASE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "traceway-sre-agent 99.0.0"; exit 0; fi
echo "$@" > "$STUB_DIR/restarted.txt"
"#;

/// The agent binary under its own name in a folder of its own, so that an
/// update replaces that file and never the build output. The folder is
/// removed with the returned guard.
fn installed_copy() -> (tempfile::TempDir, PathBuf) {
    // Next to the build output, where a hard link costs no disk space. An
    // update replaces a file by rename, so the linked original is untouched.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let exe = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("traceway-sre-agent");
    if fs::hard_link(BIN, &exe).is_err() {
        fs::copy(BIN, &exe).unwrap();
    }
    (dir, exe)
}

#[test]
fn the_supervisor_installs_a_newer_release_and_restarts_onto_it() {
    let env = setup("", "");
    // No open page, so the worker is idle.
    fs::write(env.stubs.join("acked"), "").unwrap();
    let (_install_dir, exe) = installed_copy();
    let url = serve_release("99.0.0", NEW_RELEASE);

    let child = Command::new(&exe)
        .arg("--config")
        .arg(&env.config)
        .arg("supervise")
        .env("STUB_DIR", &env.stubs)
        .env("STUB_SCENARIO", "fixed")
        .env("TRACEWAY_SRE_UPDATE_URL", &url)
        .env("TRACEWAY_SRE_UPDATE_FIRST_CHECK_SECONDS", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_for_exit(child, 60, "the supervisor");
    let log = text(&out);

    // The supervisor became the new binary, with the arguments it had.
    assert_eq!(out.status.code(), Some(0), "{log}");
    assert_eq!(
        env.log("restarted.txt").trim(),
        format!("--config {} supervise", env.config.display()),
        "{log}"
    );
    assert_eq!(fs::read_to_string(&exe).unwrap(), NEW_RELEASE);
    for expected in [
        "auto update is on: checking for a newer release every 8 hours",
        "auto update: installed 99.0.0 over",
        "version 99.0.0 is installed. Restarting onto it as soon as the worker has no job",
        "restarting onto the updated binary",
    ] {
        assert!(log.contains(expected), "missing {expected:?}\n{log}");
    }
    // The worker is gone and left nothing locked behind.
    let again = env.run("fixed", &["--once"]);
    assert!(again.status.success(), "{}", text(&again));
}

#[test]
fn auto_update_can_be_turned_off() {
    let env = setup("", "  auto_update: false");
    fs::write(env.stubs.join("acked"), "").unwrap();
    let (_install_dir, exe) = installed_copy();
    let url = serve_release("99.0.0", NEW_RELEASE);

    let mut child = Command::new(&exe)
        .arg("--config")
        .arg(&env.config)
        .arg("supervise")
        .env("STUB_DIR", &env.stubs)
        .env("STUB_SCENARIO", "fixed")
        .env("TRACEWAY_SRE_UPDATE_URL", &url)
        .env("TRACEWAY_SRE_UPDATE_FIRST_CHECK_SECONDS", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Long enough for the worker to start polling and for a check that was
    // due at once to have run.
    wait_until(30, "the worker to poll", || {
        env.log("traceway.log").contains("pages list")
    });
    std::thread::sleep(Duration::from_secs(2));
    assert!(child.try_wait().unwrap().is_none(), "the supervisor exited");
    Command::new("kill")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    let out = wait_for_exit(child, 60, "the supervisor");
    let log = text(&out);

    assert!(
        log.contains("auto update is off (runtime.auto_update)"),
        "{log}"
    );
    assert!(env.log("restarted.txt").is_empty(), "{log}");
    assert_eq!(fs::read(&exe).unwrap(), fs::read(BIN).unwrap());

    let check = env.run("smoke", &["--check", "--offline"]);
    let stdout = String::from_utf8_lossy(&check.stdout).to_string();
    assert!(
        stdout.contains("NOTE  auto update: off (runtime.auto_update is false)"),
        "{stdout}"
    );
}

#[test]
fn a_worker_asked_to_make_way_for_an_update_finishes_its_job_first() {
    let env = setup("", "");
    let child = Command::new(BIN)
        .arg("--config")
        .arg(&env.config)
        .arg("run")
        .env("STUB_DIR", &env.stubs)
        .env("STUB_SCENARIO", "slow")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // The job is running: the coding tool was started and is still working.
    wait_until(30, "the coding tool to start", || {
        !env.log("claude-prompt.txt").is_empty()
    });
    // What the supervisor sends once an update is installed.
    Command::new("kill")
        .args(["-USR1", &child.id().to_string()])
        .status()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        env.log("gh.log")
            .lines()
            .all(|l| !l.starts_with("pr create"))
    );
    fs::write(env.stubs.join("go"), "").unwrap();

    let out = wait_for_exit(child, 60, "the worker");
    let log = text(&out);
    assert_eq!(out.status.code(), Some(0), "{log}");
    assert!(
        log.contains(
            "an update is installed. Taking no new work and letting 1 running job(s) finish"
        ),
        "{log}"
    );
    assert!(
        log.contains("no job is running, exiting so the update can start"),
        "{log}"
    );
    // The job was not cut short: its pull request exists and nothing is left.
    assert!(
        env.log("gh.log")
            .lines()
            .any(|l| l.starts_with("pr create")),
        "{log}"
    );
    assert_eq!(env.state()["handled"][HASH]["outcome"], "pr_opened");
    env.assert_clean();
}
