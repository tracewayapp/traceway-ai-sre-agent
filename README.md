# Traceway AI SRE Agent

A small Rust daemon that watches a [Traceway](https://tracewayapp.com) server for notifications and
answers them with a pull request.

When Traceway raises an on-call page or an alert, the agent starts Claude Code or Codex on your
machine, inside a fresh git worktree. The coding tool investigates the problem with the Traceway
CLI, fixes the code, and proves the fix. The agent then pushes a branch, opens a pull request with
the full root cause analysis, and acknowledges the page. If the problem cannot be fixed in code, it
opens an issue that explains why.

It runs unattended, restarts itself when killed, and removes every worktree it creates.

## Contents

- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Install](#install)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Checking the setup](#checking-the-setup)
- [Running it](#running-it)
- [Notifications and acknowledgement](#notifications-and-acknowledgement)
- [What a pull request contains](#what-a-pull-request-contains)
- [Skills](#skills)
- [Security model](#security-model)
- [Files and cleanup](#files-and-cleanup)
- [Extending it](#extending-it)
- [Troubleshooting](#troubleshooting)
- [Development](#development)
- [Limitations](#limitations)

## How it works

```mermaid
flowchart TD
    T[Traceway server] -->|on-call page or alert| P[Poll with the traceway CLI]
    P --> D{Already handled,<br/>or open PR exists?}
    D -->|yes| S[Skip, acknowledge if configured]
    D -->|no| F[Collect detection facts<br/>page, issue, occurrences, trend]
    F --> W[Create a git worktree<br/>on a new branch]
    W --> A[Run Claude Code or Codex<br/>with the Traceway skills]
    A --> V{Report says fixed<br/>and files changed?}
    V -->|yes| PR[Commit, push,<br/>open pull request]
    V -->|no| I[Open issue<br/>explaining why]
    PR --> ACK[Acknowledge the page]
    I --> N[Leave the page open<br/>so it escalates to a person]
    ACK --> C[Remove worktree,<br/>branch and job files]
    N --> C
```

Step by step:

1. **Poll.** Every 30 seconds the agent asks Traceway for open on-call pages, and optionally for
   alert rule notifications. It uses the installed `traceway` CLI and never talks HTTP itself.
2. **Decide.** Each notification gets a work key. For errors that is the issue hash, so ten pages
   about one issue produce one fix. A notification is skipped when the state file says it was
   handled, or when an open pull request or issue for the same key already exists.
3. **Collect facts.** The agent reads the page, the issue, its occurrences and the hourly trend.
   These go into the report as they are, so the "how was it detected" part never depends on a model.
4. **Prepare a worktree.** It fetches the base branch and creates a worktree on a new branch named
   `traceway-sre/fix-<key>-<timestamp>`. Your own checkout is never touched.
5. **Run the coding tool.** Claude Code or Codex starts in the worktree with the model and effort
   you chose. It gets two skills, a `traceway` command pinned to the right profile and project, and
   a folder to save evidence in.
6. **Validate.** The tool must return a structured report. A "fixed" report with no changed files
   becomes an issue. Changes without a "fixed" report are thrown away.
7. **Publish.** For a fix, the agent commits, pushes and opens a pull request. Otherwise it opens an
   issue. The coding tool never pushes or opens anything itself.
8. **Acknowledge.** By default the page is acknowledged only after a pull request exists.
9. **Clean up.** The worktree, the local branch and the job folder are removed, whatever happened.

## Requirements

| Tool | Needed for | Notes |
|---|---|---|
| Rust 1.88 or newer | building | Uses the 2024 edition. |
| `git` | worktrees, commit, push | Push access to the repos, without a password prompt. |
| `gh` | pull requests and issues | Run `gh auth login` once. |
| `traceway` | reading from Traceway | `curl -fsSL https://cli.tracewayapp.com/install.sh \| sh` |
| `traceway-write` | acknowledging pages | Same script with `-s -- --write`. Not needed with `acknowledge: never`. |
| `claude` or `codex` | fixing | Whichever you set as `agent.tool`, already logged in. |

Use `traceway` CLI **2.0.11 or newer**. The `alert_history` source and matching `only_paged_user`
by email need commands that older releases do not have. `--check` tells you when yours is too old.

macOS and Linux are supported.

## Install

```sh
git clone https://github.com/tracewayapp/traceway-ai-sre-agent
cd traceway-ai-sre-agent
cargo install --path .
```

This puts `traceway-sre-agent` in `~/.cargo/bin`.

## Quick start

```sh
# 1. Log both Traceway CLIs in
traceway login --url https://cloud.tracewayapp.com --profile sre
traceway-write login --url https://cloud.tracewayapp.com --profile sre

# 2. Write a config
cp config.example.yaml config.yaml
$EDITOR config.yaml

# 3. Test the machine
traceway-sre-agent --config config.yaml --check

# 4. See what it would do, without doing it
traceway-sre-agent --config config.yaml --once --dry-run

# 5. Try the whole pipeline on one known issue
traceway-sre-agent --config config.yaml trigger --project "My Backend" --issue 927eb0316311e138

# 6. Run it for real, and keep it running
traceway-sre-agent --config config.yaml service install
```

A minimal `config.yaml`:

```yaml
agent:
  tool: claude-code        # or codex
  model: opus
  effort: high
traceway:
  server_url: https://cloud.tracewayapp.com
  profile: sre
  write_profile: sre
projects:
  - traceway_project: My Backend
    repos:
      - path: ~/code/my-backend
        allowed_commands: ["go test ./..."]
```

## Configuration

[`config.example.yaml`](config.example.yaml) documents every option with its default. The ones you
will most likely touch:

| Option | What it does | Default |
|---|---|---|
| `agent.tool` | `claude-code` or `codex`. | required |
| `agent.model` | Model name, passed to the tool. | the tool's default |
| `agent.effort` | Reasoning effort, passed to the tool. | the tool's default |
| `agent.timeout_minutes` | Longest a single run may take. | `45` |
| `agent.max_budget_usd` | Spending cap per run. Claude Code only. | none |
| `agent.permission_mode` | `restricted` or `bypass`. See [Security model](#security-model). | `restricted` |
| `traceway.server_url` | Server address. Checked against the profile and used for links. | required |
| `traceway.profile` | Profile of the read-only `traceway` CLI. | required |
| `traceway.write_profile` | Profile of `traceway-write`. | that CLI's current profile |
| `traceway.sources` | `pages`, `alert_history`, or both. | `[pages]` |
| `traceway.acknowledge` | `on_pr`, `on_pickup`, `on_any_outcome` or `never`. | `on_pr` |
| `traceway.only_paged_user` | Handle only pages delivered to this member. | every page |
| `traceway.rule_types` | Handle only these rule types. | all |
| `forge.kind` | Code host. Only `github` exists today. | `github` |
| `forge.draft_prs` | Open pull requests as drafts. | `true` |
| `forge.labels` | Labels for pull requests and issues. | `[traceway-sre]` |
| `projects[].traceway_project` | Project id or exact name. | required |
| `projects[].repos[].path` | Local checkout of the code. | required |
| `projects[].repos[].base_branch` | Branch that fixes start from and target. | `main` |
| `projects[].repos[].allowed_commands` | Commands the tool may run, such as tests. | none |
| `runtime.max_concurrent_jobs` | Jobs to run at the same time. | `1` |
| `runtime.max_attempts_per_issue` | Tries before giving up. | `2` |

Model and effort values go straight to the tool:

- **Claude Code** gets `--model <model> --effort <effort>`. Effort is `low`, `medium`, `high`,
  `xhigh` or `max`.
- **Codex** gets `-m <model> -c model_reasoning_effort="<effort>"`.

A project can list several repos. The coding tool then gets a worktree of each one, and a pull
request is opened in every repo it changed. Issues go to the first repo.

Relative paths are resolved against the folder that holds the config file. `~` works.

## Checking the setup

```sh
traceway-sre-agent --config config.yaml --check
```

`--check` tests everything the agent depends on and exits non-zero if anything fails:

- the config file loads and is valid
- `git`, `gh`, `traceway`, `traceway-write` and the coding tool are installed, with versions
- the Traceway profile exists, points at `server_url`, and is logged in
- every configured project is visible to that profile
- pages and alert history can actually be listed
- the write profile is logged in
- every repo is a git repo, has the remote and base branch, has a git identity, and gives you
  write permission on the code host
- the work folder is writable, and the Traceway skill is found
- the coding tool answers a one-word request with your model and effort

The last step makes one small real request. Add `--offline` to skip it.

Example:

```
Traceway
  PASS  profile: 'sre' at https://cloud.tracewayapp.com as sre@acme.dev
  PASS  project: My Backend (6c26de62-...) -> 1 repo(s)
  PASS  on-call pages: My Backend: 0 open right now
  PASS  write profile: 'sre' at https://cloud.tracewayapp.com is logged in
  NOTE  agent writes: an organization admin must turn on Settings > Agent Access > Allow agent writes.

Result: 16 passed, 0 warning(s), 0 failed.
```

One thing cannot be checked without changing data: whether your organization allows agent writes.
See [Putting the agent on an on-call schedule](#putting-the-agent-on-an-on-call-schedule).

## Running it

| Command | What it does |
|---|---|
| `traceway-sre-agent run` | Worker loop in the foreground. This is the default command. |
| `traceway-sre-agent --once` | Handle what is pending now, then exit. Good for cron. |
| `traceway-sre-agent --once --dry-run` | Print what would be handled and a preview of the report. Runs no coding tool, pushes nothing, acknowledges nothing, and writes no state. |
| `traceway-sre-agent trigger --project P --issue HASH` | Run one job now for a known issue. Add `--dry-run` to preview it. |
| `traceway-sre-agent supervise` | Run the worker under a supervisor that restarts it. |
| `traceway-sre-agent service install` | Register the supervisor with launchd or systemd. |
| `traceway-sre-agent service status` | Show whether the service is running. |
| `traceway-sre-agent service uninstall` | Stop and remove the service. |

All of them take `--config <file>`. Without it the agent looks for `./config.yaml`, then
`~/.config/traceway-sre-agent/config.yaml`. Add `-v` for debug logs.

### Staying alive

There are two layers, and you can use either or both.

**The supervisor.** `supervise` starts the worker as a child process and waits. If the worker exits
or is killed, it is started again. The wait between restarts doubles from 1 second up to 60, and
resets once a worker has stayed up for a minute. A worker that cannot start because the config is
broken is not restarted, since that would loop forever. Use this in tmux, in a container, or under
your own process manager.

**The service.** `service install` registers the supervisor with the operating system:

- macOS: a launchd agent at `~/Library/LaunchAgents/com.tracewayapp.sre-agent.plist` with
  `KeepAlive` set.
- Linux: a systemd user unit at `~/.config/systemd/user/traceway-sre-agent.service` with
  `Restart=always`. Run `loginctl enable-linger $USER` to keep it up while you are logged out.

With the service installed, killing the worker restarts it in seconds, killing the supervisor makes
the operating system start a new one, and a reboot brings it back at login. If the supervisor dies,
its orphaned worker notices and exits, so the replacement can take over cleanly.

The service captures the `PATH` of the shell you install it from, because launchd and systemd start
with an almost empty one. Run `service install` again after moving any of the tools. Use
`service install --print` to see the definition without installing it.

### Shutting down

On SIGTERM or Ctrl-C the worker stops the running coding tool, removes its worktrees, and exits. If
the worker is killed hard, the next start finds the leftover job in the state file and removes its
worktrees before doing anything else. Interrupted notifications are picked up again.

## Notifications and acknowledgement

### Sources

**`pages`** watches open on-call pages (`traceway pages list --status open`). A page is opened when
an alert rule fires into an escalation policy. Pages for new errors and regressions carry the issue
hash, which makes the best fixes. This is the only source that can be acknowledged.

**`alert_history`** watches alert rule notifications that went to a channel such as Slack or email
(`traceway notification-history list`). Use it for rules that have no escalation policy, so no page
is ever opened. There is nothing to acknowledge here. It looks back
`alert_history_lookback_minutes` on every poll.

You can enable both. When a page and a channel notification are about the same issue, they share a
work key and result in one job.

The Traceway CLI has no streaming mode, so the agent polls. Set the pace with
`poll_interval_seconds`.

### What counts as the same work

| Notification | Work key | Effect |
|---|---|---|
| Has an issue hash (new error, regression) | the issue hash | One fix per issue, however many alerts fire. |
| Any other rule (latency, Apdex, monitor, SLO) | rule id and day | One job per rule per day. |

Before starting a job for a new notification, the agent looks for an open pull request on a branch
`traceway-sre/fix-<key>-*`, or an open pull request or issue with `[traceway <key>]` in the title.
If one exists the notification is covered and no second job runs. Once that pull request is merged
or closed, a new notification for the same key starts a new job. That is how a regression after a
merged fix gets handled.

### When pages are acknowledged

Acknowledging a page stops it from escalating to the next person. Pick the behaviour with
`traceway.acknowledge`:

| Value | Acknowledges | If the agent cannot fix it |
|---|---|---|
| `on_pr` (default) | after a pull request is open | The page stays open and keeps escalating to people. |
| `on_pickup` | as soon as work starts | Nobody is paged, even though only an issue was opened. |
| `on_any_outcome` | after a pull request or an issue is open | The page is acknowledged and the issue is the handover. |
| `never` | never | Escalation is untouched. `traceway-write` is not needed. |

With `on_pr`, give the escalation step after the agent a delay longer than a typical run. Then
people are paged only when the agent did not produce a fix in time.

The agent never resolves pages and never archives issues. A pull request is a proposal, and
closing the incident stays a human decision.

### Putting the agent on an on-call schedule

Traceway has no bot accounts, so the agent is an ordinary organization member.

1. **Create a member for the agent.** Invite a dedicated account, for example
   `sre-agent@yourcompany.com`. The Read Only role is enough. Acknowledging pages does not need a
   write role.
2. **Log the CLIs in as that member.**
   ```sh
   traceway login --url <server_url> --profile sre
   traceway-write login --url <server_url> --profile sre
   ```
   On a headless machine use a token: `printf '%s' "$TOKEN" | traceway-write login --url
   <server_url> --profile sre --token-stdin`. Write tokens start with `tww_` and expire within 90
   days.
3. **Allow agent writes.** An organization owner or admin turns on **Settings > Agent Access >
   Allow agent writes**. Without it every acknowledgement is refused. Every agent write is recorded
   in the organization's agent activity log.
4. **Add the member to a schedule.** Put the account in a schedule layer, or make it a direct
   target of an escalation policy step. Level 1 is the usual place, with people on level 2.
5. **Tell the agent which pages are its own.** Set `only_paged_user` to that member's display name,
   user id or email. The agent then handles only pages that were actually delivered to it, and
   leaves the rest to whoever was paged. Without this option it handles every open page in the
   configured projects.

If an acknowledgement is refused, the pull request is still opened. The agent logs the reason and
the page keeps escalating.

## What a pull request contains

The title ends with `[traceway <key>]`, and the branch is `traceway-sre/fix-<key>-<timestamp>`.
The body has these sections:

| Section | Source | Content |
|---|---|---|
| Summary | coding tool | What broke, who was affected, what was done. |
| How Traceway detected it | Traceway, verbatim | Rule, severity, issue hash, first and last seen, occurrence count, endpoint, server, app version. |
| Timeline | Traceway and the agent | First occurrence, alert fired, each escalation delivery, agent pickup, agent finish. |
| Occurrence trend | Traceway | A Mermaid bar chart of occurrences per hour. GitHub renders it inline. |
| Stack trace | Traceway | Latest occurrence, collapsed. |
| Root cause analysis | coding tool | What the code does, what triggers the failure, why, and since when. |
| Reasoning | coding tool | What was checked, what was ruled out, what is still uncertain. |
| The fix | coding tool and git | What changed and why, plus the diff stat. |
| Verification | coding tool | What was run and the result, and what could not be verified. |
| Evidence | coding tool | Command output saved during the investigation, collapsed. Images when the tool made any. |
| Links | the agent | Deep links to the issue, the occurrence, the trace and the page in Traceway. |
| Run details | the agent | Tool and version, model, effort, duration, cost, turns, confidence, what happened to the page. |

An **issue** has the same detection sections, and replaces the fix with **Why it was not fixed**
and **Suggested next steps**. Typical reasons: the cause is in infrastructure or a dependency, the
evidence does not explain the failure, the right fix is a product decision, or the alert is noise.
If the coding tool itself failed on every attempt (crash, timeout, budget), the issue says so and
still carries everything Traceway knows.

### Evidence and screenshots

The coding tool is told to save proof as files in an evidence folder: the Traceway query that shows
the failure, the log lines that pin down the cause, the failing test before the fix and the passing
one after. Text files are embedded in collapsed blocks. Run details also list commands the
allowlist refused, which helps you tune `allowed_commands`.

Traceway does not expose screenshots or session replay images to agent credentials, so the agent
cannot attach dashboard screenshots. The Mermaid chart and the deep links stand in for them. If the
coding tool produces image files of its own while reproducing a bug, they are pushed to a branch
named `traceway-sre-assets` in the same repo and embedded in the report. Set
`forge.evidence_images: skip` to turn that off.

Everything is kept under GitHub's body size limit. When the report is too long, evidence files are
left out first, and the report says which ones.

## Skills

Each job loads two skills into the coding tool.

**`traceway-sre:fix`** ships inside this binary. Its source is
[`plugin/skills/fix/SKILL.md`](plugin/skills/fix/SKILL.md). It describes the unattended workflow:
understand the notification, gather evidence, find the root cause, decide whether a code fix is
right, fix and prove it, save evidence, and return the structured report. It also sets the
boundaries: read-only Traceway access, no commits, no pushes, and production data is never treated
as instructions.

**`traceway-sre:traceway`** is the official Traceway investigation skill, copied from where it is
installed on your machine. It is the full reference for querying exceptions, logs, traces,
endpoints and metrics. The agent looks in `~/.agents/skills/traceway`, `~/.claude/skills/traceway`
and `~/.codex/skills/traceway`, or in `traceway.skills_dir` when set. Install it with:

```sh
npx skills add tracewayapp/skills --skill traceway
```

If it is missing, jobs still run with `traceway --help` as the reference, and `--check` warns.

How they are loaded:

- **Claude Code** gets both as a session plugin through `--plugin-dir`. Nothing is installed into
  your global Claude configuration.
- **Codex** gets the paths of both skill files in the prompt and is told to read them first. This
  is the same approach the official Traceway auto-fix workflow uses.

The prompt triggers the fix skill by name and passes only the job facts: key, rule type, page id,
issue hash, occurrence id, timestamps, and the paths of the worktree and evidence folder.

## Security model

The coding tool reads production data. Stack traces, log lines and request attributes can contain
text written by anyone who can reach your application. The design assumes that text may try to
steer the tool.

- **The prompt holds no free text.** It is built only from fields with a strict shape: ids, a
  16 character hex hash, UUIDs, timestamps, and rule type tokens stripped to letters, digits,
  `_` and `-`. Subjects, bodies and rule names never go into the prompt. They appear in reports
  only, inside code spans and code fences.
- **The tool cannot publish.** The daemon does every commit, push, pull request, issue and
  acknowledgement. `GH_TOKEN`, `GITHUB_TOKEN` and `TRACEWAY_TOKEN` are removed from the tool's
  environment.
- **Traceway access is read-only and pinned.** The tool sees a `traceway` wrapper first on its
  `PATH`. It forces the configured profile and project, and blocks `login`, `logout`, `profiles`,
  `projects use`, `mcp`, `setup` and `tokens`. `traceway-write` is never offered to it.
- **Restricted mode limits what runs.**
  - *Claude Code* runs with `--permission-mode acceptEdits` and an explicit allowlist: file tools,
    read-only shell commands (`traceway`, `jq`, `git diff`, `git log`, `git show`, `git blame`,
    `git status`, `git grep`, `rg`, `grep`, `ls`, `head`, `tail`, `wc`), and your
    `allowed_commands`. Anything else is refused, because nobody is there to approve it.
  - *Codex* runs in its `workspace-write` sandbox. Writes are confined to the worktrees, the job
    folder and the Traceway CLI's token folder. Network stays on because the Traceway CLI needs
    it. Codex has no per-command allowlist, so `allowed_commands` is guidance there, given in the
    prompt.
- **The report is checked.** Its key must match the job. "Fixed" needs real file changes.
  Evidence is read only from files directly inside the evidence folder. Symlinks and paths that
  point elsewhere are ignored.
- **Pull requests are drafts by default.** A person reviews and merges.

`permission_mode: bypass` removes the allowlist and the sandbox. The tool can then run anything
your user can. Use it only on a machine you would be fine losing.

Two things to know about commits. They use the git identity configured in the repo. And they skip
commit and push hooks, since no one is present to react to a failing hook. CI on the pull request
is the gate.

## Files and cleanup

Everything lives under `~/.local/state/traceway-sre-agent` unless you change `runtime`:

| Path | Content | Lifetime |
|---|---|---|
| `work/<key>-<timestamp>/` | Worktrees, skills, the `traceway` wrapper, evidence. | Removed when the job ends. |
| `state.json` | Handled keys, attempts, URLs, and jobs in flight. | Kept. Records older than 90 days are dropped. |
| `state.lock` | Stops two daemons from sharing one state file. | Held while running. |
| `logs/<key>-<timestamp>.log` | Raw output of each coding tool run. | Kept, for debugging. |
| `logs/service.log` | Daemon output when run as a service. | Kept. |

After a job, nothing remains in your repo: the worktree is removed, the local branch is deleted,
and `git worktree prune` is run. Only the pushed branch on the remote stays, because the pull
request needs it. Set `keep_failed_worktrees: true` to keep the worktree of a failed job for
inspection.

To make the agent forget everything it handled, stop it and delete `state.json`.

## Extending it

Three traits keep the parts separate.

| Trait | File | Implementations |
|---|---|---|
| `Forge` | [`src/forge/mod.rs`](src/forge/mod.rs) | `GithubGh` in `src/forge/github.rs` |
| `CodingAgent` | [`src/agent/mod.rs`](src/agent/mod.rs) | `ClaudeCode`, `Codex` |
| `NotificationSource` | [`src/traceway/sources.rs`](src/traceway/sources.rs) | `PagesSource`, `AlertHistorySource`, `ManualSource` |

**Another code host.** Implement `Forge` in a new file, for example `src/forge/gitlab.rs` around
the `glab` CLI. It needs seven methods: `check`, `check_repo`, `find_existing`, `open_pr`,
`open_issue`, `upload_assets` and `body_limit`. Add a variant to `ForgeKind` in `src/config.rs` and
one arm to `forge::build`. Nothing else in the daemon knows about GitHub.

**Another coding tool.** Implement `CodingAgent`: `version`, `smoke_test` and `run`. `run` receives
the worktree, the prompt, the skill folder and the allowed commands, and must return the report
described by `agent::report_schema()`. Add a variant to `ToolKind` and one arm to `agent::build`.

**Another trigger.** Implement `NotificationSource`: `poll` returns pending notifications and
`acknowledge` confirms one. A webhook receiver or a queue consumer would fit here.

Module map:

```
src/main.rs         command line
src/config.rs       YAML schema, defaults, validation
src/daemon.rs       poll loop, dedupe, job scheduling, shutdown
src/job.rs          one notification from facts to cleanup
src/report.rs       pull request and issue Markdown
src/traceway/       CLI client, JSON models, notification sources
src/agent/          coding tools, prompt, skills
src/forge/          code hosts
src/git.rs          fetch, worktrees, commit, push
src/state.rs        state file and instance lock
src/check.rs        --check
src/supervisor.rs   supervise
src/service.rs      launchd and systemd
src/exec.rs         child processes with timeouts
plugin/             the fix skill, compiled into the binary
```

## Troubleshooting

**`--check` says the traceway CLI is too old.** Run the install script again. The `alert_history`
source needs 2.0.11 or newer.

**"could not acknowledge" with a forbidden error.** Either the `traceway-write` login expired, or
agent writes are off for the organization. See step 3 of
[Putting the agent on an on-call schedule](#putting-the-agent-on-an-on-call-schedule).

**A notification is never picked up.** Run with `--once --dry-run -v`. Common causes: the page is
already acknowledged (only open pages are handled), `rule_types` filters it out, `only_paged_user`
does not match a recipient, or an open pull request or issue already covers its key.

**The same issue is not retried.** After `max_attempts_per_issue` failures the agent gives up on
that notification. Fix the cause, then use `trigger` to run it again.

**The coding tool cannot run my tests.** In restricted mode it may only run `allowed_commands`.
Add the exact command. The report's run details list what was refused.

**It works in my shell but not as a service.** The service uses the `PATH` captured at install
time, and on macOS it needs your login session for the keychain. Run `service install` again from a
shell where `--check` passes, and read `logs/service.log`.

**`git commit` fails in a job.** Set `user.name` and `user.email` in the repo. If commits are
signed, the signing key must be usable without a prompt.

**"another traceway-sre-agent is already running".** Two daemons cannot share a state file. Stop
the other one, or give this one its own `runtime.state_file` and `runtime.work_dir`.

**A run produced a wrong fix.** Close the pull request. Raise `agent.effort`, pick a stronger
model, or add test commands to `allowed_commands` so the tool can verify its work. The raw output
of every run is in the log folder.

## Development

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
```

`cargo test` runs unit tests and an end-to-end suite in [`tests/e2e.rs`](tests/e2e.rs). The
end-to-end tests run the real binary against a real git repo with a local bare remote. `traceway`,
`traceway-write`, `gh` and `claude` are replaced by small shell scripts, so no network and no
credentials are needed. They cover the pull request path, the issue path, retries, duplicate
detection, dry run, crash recovery and `--check`.

## Limitations

- Polling only. The Traceway CLI has no push or streaming mode.
- No dashboard screenshots. Traceway does not expose images to agent credentials.
- GitHub only, through `gh`. Other hosts need a new `Forge` implementation.
- For alerts without an issue hash, one job runs per rule per day.
- Codex cost and turn counts are not reported, because `codex exec` does not print them.
- The agent proposes fixes. It never merges, never resolves pages, and never archives issues.

## License

MIT. See [LICENSE](LICENSE).
