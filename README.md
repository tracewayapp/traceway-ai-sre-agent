<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="Traceway%20Logo%20White.png" />
    <source media="(prefers-color-scheme: light)" srcset="Traceway%20Logo.png" />
    <img src="Traceway Logo.png" alt="Traceway Logo" width="200" />
  </picture>
</p>

<p align="center">
  <a href="https://tracewayapp.com">Website</a> · <a href="https://docs.tracewayapp.com">Docs</a>
</p>

# Traceway AI SRE Agent

The Traceway AI SRE Agent answers production alerts with pull requests.

It watches your [Traceway](https://tracewayapp.com) server. When a new error or an error regression
is reported, whether as an on-call page or as an alert sent to email, Slack or any other channel, it
starts Claude Code, Codex or OpenCode on your machine, finds the root cause, fixes the code, proves the fix
with your tests, and opens a pull request that explains what happened. If the alert paged someone,
it then acknowledges the page, so nobody is woken up for a problem that already has a fix waiting.

It runs in the background, with nobody watching it.

## A building block for a dark factory

A dark factory is a factory that runs with the lights off, because nobody is inside. In software,
it means code that gets written, tested and shipped without a person doing each step.

Most of that conversation is about building new features. This agent covers the other half: what
happens when the code that shipped breaks in production. Traceway notices the problem, and the
agent turns it into a tested pull request, with no ticket and no handover in between.

It is one block, not the whole factory. The agent stops at the pull request and never merges it.
Pull requests open as drafts by default, so a person still decides what ships. When you trust the
results, put automated review and deploy behind it, and the loop from "it broke" to "it is fixed
in production" closes without anyone in it.

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/how-it-works-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/how-it-works-light.svg" />
    <img src="docs/how-it-works-light.svg" alt="The agent's loop: poll, investigate, fix, commit, acknowledge, and poll again" width="820" />
  </picture>
</p>

The agent repeats one loop:

1. **Poll.** Every 30 seconds it asks Traceway for new on-call pages and for alert notifications
   sent to a channel. See [What the agent reacts to](#what-the-agent-reacts-to).
2. **Group.** Alerts that fire within two minutes of each other are investigated together, by one
   run of the coding tool. An alert that belongs to an incident the agent already reported, and that
   alerted recently, is added to it with no run at all. See [Incidents](#incidents).
3. **Investigate.** The coding tool first checks the incidents the agent already reported. If the
   alert is one of them, the agent comments on that incident and opens nothing new. Otherwise it
   reads the stack traces, logs and traces in Traceway until it knows the root cause.
4. **Fix.** It changes the code in a fresh git worktree, so your own checkout is never touched, and
   runs your tests to prove the fix.
5. **Commit.** The agent commits, pushes a branch and opens a pull request. It reads top down:
   the impact (what broke, who it hit and how), a quick rundown of the cause, then the fix. The
   reasoning, what Traceway recorded and the evidence are folded below. User data is redacted
   first. See [What gets published](#what-gets-published).
6. **Acknowledge.** If the alert opened an on-call page, it acknowledges the page. Then it removes
   the worktree and goes back to polling.

Not every problem can be fixed in code. When the cause is somewhere else, such as infrastructure or
a dependency, the agent opens an issue in the same order, with the fix it proposes in place of a
change, and leaves any page open so it reaches a person.

## What the agent reacts to

The agent reads two sources, both on by default:

| Source | What it reads | What Traceway needs |
|---|---|---|
| `pages` | Open on-call pages. The only kind the agent can acknowledge. | An alert rule that sends to an **escalation** channel, with an escalation policy and an on-call schedule behind it. Without that, Traceway never opens a page. |
| `alert_history` | Notifications that alert rules already sent to an ordinary channel: email, Slack, Telegram, a webhook and so on. | Nothing beyond the alert rules you already have. Needs `traceway` CLI 2.0.11 or newer. |

Most teams start with alert rules that send email or Slack, and no on-call schedule. For them
`alert_history` is the source that matters: with only `pages`, the agent would poll forever and
never get any work.

By default it reacts to every rule type: new errors and regressions, which point at one issue with
a stack trace, and latency, Apdex, metric and every other alert, which it investigates from the
rule and its telemetry. A rule that keeps firing is added to its incident instead of starting new
work. To narrow it, list the rule types in `rule_types`, for example
`[new_error, error_regression]` for only the alerts that point at one issue. The filter applies to
both sources.

`alert_history` looks back 60 minutes on every poll (`alert_history_lookback_minutes`). An alert
sent while the agent was stopped for longer than that is not picked up. Run it by hand with
`traceway-sre-agent trigger --project <project> --issue <hash>`.

## Incidents

One problem in production often trips several alert rules at once, and keeps tripping them for days.
The agent reports each problem once. It calls that one problem, with everything it published about
it, an incident: an issue, or the pull request of a fix. An incident stays open until its issue is
closed or its pull request is merged.

- **Alerts that fire together are one job.** Alerts of a project that fire within
  `group_window_seconds` (120) of each other wait for each other and are investigated together. A
  burst that trips a latency rule, a rejection rule and a database rule in one minute becomes one
  investigation and one report, not three reports with three sets of numbers. If the coding tool
  finds that one of the alerts has a different cause, that alert is investigated again on its own.
- **A repeat is added without a run.** An alert for a rule or an error of an open incident, within
  `refire_window_hours` (24) of the incident's last alert, is added to it straight away. The agent
  lists these repeats in one comment on the incident at most every `comment_interval_hours` (6).
- **Everything else is checked against the known incidents.** Before it investigates, the coding
  tool is shown every open incident and those closed in the last 30 days, with their keys and a
  summary of their cause. When the alert is one of them, the agent comments there with what is new,
  instead of opening another issue. When it can fix one, the pull request names the incident it
  fixes, and the incident gets a comment linking to it.

How you close an issue tells the agent what to do next time:

| You close the issue as | The next alert of the same problem |
|---|---|
| **Not planned** | Is added to it silently for a day. After that, the coding tool checks it, and comments on the closed issue unless the cause is different. Use it to say "this alert is noise". |
| **Completed**, or the fix is merged | Is investigated again, as a new incident that names the old one. The fix did not hold, which is news. |

The agent keeps its incidents in its state file. It also finds the issues and pull requests it
opened by their `traceway-sre` label and the `[traceway <key>]` marker in their title, so issues from
an older release, or from before a lost state file, are still found.

## What gets published

Pull requests, issues and comments are built from production data: stack traces, alert subjects, and
what the coding tool read in Traceway. Before anything is published, the agent redacts it:

- **Always hidden:** tokens, keys, passwords and cookies; email addresses; public IP addresses; user
  agents; user ids and names in fields such as `user_id` or `enduser.id`; card numbers; and the values
  in URL query strings. Each value gets a placeholder such as `[ip-1]`, the same one everywhere in a
  body, so "the same client again" still reads. Private addresses are your own infrastructure and are
  kept, unless you set `redact.private_ips`.
- **Your additions:** `redact.extra_keys` hides more fields, `redact.extra_patterns` more patterns,
  and `redact.allow` keeps values that must stay readable.
- **Evidence stays on your machine.** The files the coding tool saved (query output, logs, test
  runs) are listed with what each one proves, and kept next to the job logs. Set
  `forge.evidence: inline` to paste them into the body instead, redacted like the rest.
- **Nothing is published with a secret in it.** If a body still holds a private key, a JWT or an
  access token after redaction, the agent publishes nothing, saves the body next to the job logs,
  and leaves the page open for a person.

The run details of every report say what was hidden, for example "6 IP addresses, 3 user agents".

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/tracewayapp/traceway-ai-sre-agent/main/scripts/install.sh | sh
```

This puts `traceway-sre-agent` in `~/.local/bin`. It works on Linux and macOS and needs no root,
because the agent runs as you.

### Requirements

The agent does its work through tools you probably already use. They must be installed and logged
in on the same machine:

| Tool | Used for | Set it up |
|---|---|---|
| `git` | Committing and pushing the fix | Push access to your repos, without a password prompt. |
| `gh` | Opening pull requests and issues | `gh auth login` |
| `traceway` | Reading from Traceway. 2.0.11 or newer for the `alert_history` source. | `curl -fsSL https://cli.tracewayapp.com/install.sh \| sh`<br>`traceway login --url https://cloud.tracewayapp.com --profile sre` |
| `traceway-write` | Acknowledging pages | `curl -fsSL https://cli.tracewayapp.com/install.sh \| sh -s -- --write`<br>`traceway-write login --url https://cloud.tracewayapp.com --profile sre` |
| `claude`, `codex` or `opencode` | Finding and fixing the problem | Whichever you prefer, already logged in. OpenCode reaches its model through a provider it has a key for (`opencode auth login`, or the provider's key in the environment, such as `OPENROUTER_API_KEY`). |

You do not have to get this right from memory. [Check](#check-that-nothing-is-missing) tells you
exactly what is missing.

## Configure

Everything is configured in one YAML file. Ask the agent where that file is:

```sh
traceway-sre-agent config
```

```
Config files, in the order they are looked for.
The first one found is used. Files are never merged.

  1. --config FILE  (not given)
  2. /home/me/config.yaml  (not found)
  3. /home/me/.config/traceway-sre-agent/config.yaml  (not found)

No config file was found. Create one at /home/me/.config/traceway-sre-agent/config.yaml, ...
```

Create it from the example, then open it in your editor:

```sh
mkdir -p ~/.config/traceway-sre-agent
curl -fsSL https://raw.githubusercontent.com/tracewayapp/traceway-ai-sre-agent/main/config.example.yaml \
  -o ~/.config/traceway-sre-agent/config.yaml
```

The example explains every option and shows its default. You only have to fill in a few of them.
This is a complete config:

```yaml
agent:
  tool: claude-code          # or codex, or opencode
  model: opus
  effort: high

traceway:
  server_url: https://cloud.tracewayapp.com
  profile: sre               # the profile you logged `traceway` in with
  write_profile: sre         # the profile you logged `traceway-write` in with
  sources: [pages, alert_history]              # the default
  rule_types: []                               # the default: every rule type

forge:
  draft_prs: false             # open PRs ready for review (default: true)

projects:
  - traceway_project: My Backend          # project name or id in Traceway
    repos:
      - path: ~/code/my-backend           # local checkout of its code
        allowed_commands: ["go test ./..."]   # what the agent may run to prove a fix
      - path: ~/code/my-frontend
        allowed_commands: ["npm test"]
```

The first entry in each project's `repos` list determines where the agent opens GitHub issues.
The coding tool also starts in that repository's worktree. In this example, issues go to
`my-backend`. A fix that changes only `my-frontend` opens a PR there. A fix that changes both
repositories opens one PR in each.

A job works for the Traceway project its alert came from: the coding tool's `traceway` command is
pinned to it. When you list more than one project, the tool may also read the others
(`traceway ... --project <id>`), so a crash in the mobile app can be followed into the backend that
caused it. It cannot reach a project you did not list.

Pull requests are drafts by default. Set `forge.draft_prs` to `false`, as above, to open every
new PR ready for review across all configured projects.

Run `traceway-sre-agent config` again whenever you are not sure which file is in use, or whether it
is valid. It ends with `It loads without errors.` when all is well.

## Check that nothing is missing

```sh
traceway-sre-agent --check
```

This tests everything the agent depends on: the config, every tool and its login, your Traceway
projects, push access to each repo, and one real request to the coding tool. Every problem comes
with the command that fixes it:

```
Tools
  PASS  git: git version 2.56.0
  PASS  Claude Code: 2.1.322
  PASS  GitHub: gh version 2.103.3, logged in
  FAIL  traceway CLI: failed to start `traceway version -o json`: No such file or directory
        Install it with: curl -fsSL https://cli.tracewayapp.com/install.sh | sh

Traceway
  FAIL  write profile: 'sre' does not exist. Run: traceway-write login --url https://cloud.tracewayapp.com --profile sre

Repositories
  FAIL  my-backend: /home/me/code/my-backend is not a git repository

Result: 8 passed, 1 warning(s), 3 failed.
Fix the FAIL lines above, then run --check again.
```

Fix what it reports and run it again until nothing fails.

One thing cannot be checked from your machine. For the agent to acknowledge pages, an organization
admin has to turn on **Settings > Agent Access > Allow agent writes** in Traceway.

## Run as a service

```sh
traceway-sre-agent service install
```

The agent now runs in the background. It starts at login and restarts by itself if it crashes or is
killed. On Linux, run `loginctl enable-linger $USER` once to keep it running while you are logged
out.

```sh
traceway-sre-agent service status      # is it running?
traceway-sre-agent service uninstall   # stop and remove it
```

Its log is at `~/.local/state/traceway-sre-agent/logs/service.log`.

After you edit or move the config file, let active jobs finish, then run
`traceway-sre-agent service install` again to load it.

### Updates

The service keeps itself up to date. Three times a day it asks GitHub for the latest release. A
newer one is downloaded, checked against the sha256 published with it, and installed over the
running binary. The service then restarts onto it as soon as no job is running, so an update never
interrupts a fix. The service log says when it happened.

To turn it off:

```yaml
runtime:
  auto_update: false
```

To update by hand, rerun the [install command](#install), then rerun
`traceway-sre-agent service install`. A worker started by hand with `run` never updates itself.

## Give it a task of your own

The agent normally starts from an alert. `task` starts it from a task you write, with everything a
fix job gets: a fresh worktree of the project's repos, the `traceway` command pinned to the project,
the Traceway skill, and the coding tool, model and permission mode from your config.

```sh
cat > task.md <<'EOF'
GET /api/orders got slow over the last weeks. Find the cause and tell me how to fix it.
EOF
traceway-sre-agent task --project "My Backend" --prompt-file task.md --out ./task-result
```

A task publishes nothing: no commit, no push, no pull request, no issue and no acknowledgement. It
writes what happened to the folder you name with `--out`:

| File | Content |
|---|---|
| `answer.json` | The coding tool's final answer. |
| `transcript.jsonl` | What the tool did, step by step. See below. |
| `changes/<repo>.patch` | The uncommitted changes it left in a worktree, as one patch `git apply` accepts. Kept even when the run failed. |
| `evidence/` | The files it saved in the job's evidence folder. |
| `coding-tool.log` | The tool's raw output. |
| `result.json` | How the run ended (`answered` or `failed`, with the reason), the tool, its version, the model and the effort. |

The exit code is 0 when the tool answered and 1 when it did not.

By default the answer is `{"answer": "<Markdown>"}`. To get it in a shape a program can check, pass
a JSON Schema with `--answer-schema schema.json`. Codex only accepts a strict schema: every property
listed in `required`, `additionalProperties: false`, and `null` in the type of a field that may be
empty. OpenCode has no output schema: it gets the schema in its prompt, and the agent reads the JSON
object out of its last message (the one that holds the most of the schema's required fields, so prose
or a fence around it does not matter).

| Option | |
|---|---|
| `--prompt-file -` | Read the task from standard input. |
| `--answer-schema FILE` | The shape of the answer, as above. |
| `--write` | Let the task change Traceway. The tool also gets `traceway-write`, pinned like `traceway`. Needs the `traceway-write` login and **Settings > Agent Access**. |
| `--skill DIR` | One more skill folder (with a `SKILL.md`) for the tool, next to the Traceway skill. Repeatable. |
| `--allow-cli COMMAND` | Let the tool run a `traceway` command a job normally refuses, such as `setup`. It then runs as typed, without the pinned profile and project. Repeatable. |
| `--dry-run` | Print the prompt the tool would get, and stop. |

Like `trigger`, a task cannot run while the service is running on the same config: stop the service,
or give the task a config with its own `runtime` folders.

### The transcript

`transcript.jsonl` is the record to read when you need to know what the model actually did: which
commands it ran, what they printed, what it said and how many tokens it used. It has one JSON object
per line, in the same format for Claude Code, Codex and OpenCode:

| `type` | Fields |
|---|---|
| `start` | `version`, `tool`, `model`, `effort`, `prompt` |
| `session` | `id`: the tool's own id for the conversation |
| `message` | `text` the model wrote |
| `reasoning` | `text` the model thought, when the tool shows it |
| `tool_call` | `id`, `name`, `tool_name`, `input`, `output`, `failed`, `started_at`, `ended_at`, and when they apply `exit_code`, `files`, `parent` (the call that started a sub-agent) and `truncated` |
| `traceway_call` | One `traceway` or `traceway-write` command the tool ran: `binary`, `argv` as the tool typed it, `project`, `exit_code`, `output` (what the CLI printed, before any pipe), `stderr`, `started_at`, `ended_at` |
| `question` | `text` the tool asked with `ask-operator`, and the `answer` it got |
| `error` | `message` the tool reported about itself |
| `end` | `failure` (`kind` and `message`, or `null`) and `usage`: `input_tokens` (cached ones included), `cached_input_tokens`, `cache_write_tokens`, `output_tokens`, `reasoning_tokens`, `cost_usd` and `model_calls` |

A shell command is `name: "shell"` with the command line in `input.command`, whichever tool ran it.
Every other tool keeps its own name. `files` lists what a file tool touched. Codex reports no cost
and no count of model calls, so those two are `null` for it. OpenCode reports a tool call only when it
ends, so its `started_at` is when the call ended, and its `cost_usd` is the sum of what OpenCode
priced each model request at.

A `tool_call` is written when the call ends. A `traceway_call` or a `question` made inside a shell
command is written before that command returns, so it always comes before the `tool_call` it
belongs to.

## Hooks

A hook is a command of yours that the agent runs when something happens in a job: the coding tool
ran a command, queried Traceway, asked a question, finished. Use hooks to watch what a model does, to
enforce a rule of your own, or to answer the tool's questions from somewhere else.

```yaml
hooks:
  # Stop any job that runs more than 40 Traceway commands.
  - on: [traceway_call]
    run: ["/usr/local/bin/sre-budget", "--max", "40"]
  # Send the tool's questions to the on-call channel and wait for the reply.
  - on: [question]
    run: ["/usr/local/bin/ask-in-slack"]
    timeout_seconds: 300
```

| Event | When |
|---|---|
| `start`, `end` | The coding tool starts, and ends. `end` carries the failure, if any, and the token totals. |
| `message`, `reasoning` | The model wrote or thought something. |
| `tool_call` | A tool call ended: a shell command, a file edit, a search. |
| `traceway_call` | The tool ran `traceway` or `traceway-write`. |
| `question` | The tool asked with `ask-operator`. |
| `error` | The tool reported an error of its own. |

The hook gets the event as one JSON object on standard input, in the format of
[the transcript](#the-transcript), and the job in `TRACEWAY_SRE_JOB_ID`, `TRACEWAY_SRE_JOB_KEY` and
`TRACEWAY_SRE_PROJECT_ID`. What it prints can steer the job:

- `{"action": "stop", "reason": "..."}` ends the coding tool at once. A fix job then counts as a
  failed attempt, and a task ends as failed with `CodingToolStoppedByHook` and your reason.
- For a `question`, `{"answer": "..."}` or plain text is what the tool is told.

Anything else is ignored. Hooks run one at a time, in the order things happened. A hook for
`traceway_call` or `question` has finished before the tool sees its command return, so it can act
between two of the tool's commands. The other hooks run while the tool goes on. A hook that fails or
runs longer than `timeout_seconds` (30 by default) is logged and skipped: a broken hook never breaks
a job.

Hooks apply to fix jobs and to tasks. `ask-operator` exists in a job only when a hook listens for
`question`. Without one the tool is told, as before, that nobody can answer.

The Traceway agent benchmark runs its cases this way: one task per case against a seeded Traceway
instance, with a hook that counts the tool's Traceway commands and answers its questions, graded on
`answer.json`, the transcript and the patch. See
[`cli/test/evals`](https://github.com/tracewayapp/traceway/tree/main/cli/test/evals) in the Traceway
repository.

`traceway-sre-agent help` lists every command.

## License

MIT. See [LICENSE](LICENSE).

## Extending the agent

The `traceway_sre_agent` library exposes the coding-agent and forge interfaces used by the local daemon. For a Unix one-assignment runner, enable the `assignment-runner` Cargo feature and implement `assignment::JobBroker` to supply a versioned assignment (contract version 2), an immutable repository archive, model responses, and a result sink. Invoke `assignment::run` once for investigation and again in a fresh task for verification. The investigation reads the files the evidence's stack frames name, asks the model which other files to read and what to search for, and applies the diagnosis's find-and-replace edits itself, with one repair round. The verifier runs the repository's tests as `nobody`, without network (a seccomp filter leaves them Unix sockets only, so verification needs Linux on x86_64 or aarch64), and stops at its time limit even when a process the tests started keeps their output open, then kills every process they left. It picks the test runner from the changed files (one language: Go from the nearest `go.mod`, JavaScript with `node --test` from the nearest `package.json`, Python unittest from the nearest project file), counts only real tests as they stream, and reports whether the tests ran the changed lines (`coverage` in the result: `ran`, `not_ran` with the untested files, or `unknown`), or `untestable` when no runner fits the change. The `unprivileged-verify` feature, for local tests without root only, keeps the current user, kills only the tests' process group, and reads the tests' PATH from `TRACEWAY_SANDBOX_PATH` when set. The hosting application controls credentials, admission, and publication.
