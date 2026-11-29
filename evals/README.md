# Evals

End-to-end evals for the SRE agent. One run takes a small service with a known bug, sends its real
telemetry to a real Traceway instance, lets the real `traceway-sre-agent` binary and a real coding
tool work on the issue Traceway recorded, and grades what came out with no model involved.

`cargo test` already covers the daemon with shell stubs in place of every tool. The evals answer the
question the stubs cannot: given a real alert, does a real model find the cause and fix it, and does
the agent give it the access it needs to do that?

## What a run does

```mermaid
flowchart TD
    T[Start Traceway<br/>Docker image, binary, or a running URL] --> B[Bootstrap<br/>owner, org, 2 projects, read token, CLI profile]
    B --> R[Copy the fixture into a fresh git repo<br/>with a local bare remote]
    R --> S[Run the fixture service with OTLP export<br/>and drive healthy and failing traffic]
    S --> W[Wait for the issue, its logs and its endpoint in Traceway]
    W --> C[traceway-sre-agent --check]
    C --> A[traceway-sre-agent trigger --project P --issue HASH<br/>real coding tool, restricted mode]
    A --> M[Read the agent's own telemetry back<br/>from the second project]
    M --> G[Grade: PR, branch, held-out test, diff, root cause,<br/>evidence, denials, the agent's own telemetry]
    G --> O[Scorecard and artifacts]
```

What is real: the Traceway server, the OTLP export, the `traceway` CLI and its login, the Traceway
investigation skill, the agent binary, the coding tool and the model, git, the commit and the push.

What is replaced: `gh`. A stub records the pull request or issue the agent would have opened, and
pushes go to a local bare remote, so nothing reaches a code host. The job is started with `trigger`
for the recorded issue. The on-call page flow is not part of this eval.

## Run it

```sh
# Free: check the cases themselves. No Traceway, no model.
python3 evals/run.py --validate

# Free: everything except the coding tool.
python3 evals/run.py --dry-run

# The real thing. Costs model usage, capped by --max-budget-usd.
python3 evals/run.py

# Free: grade saved results again after changing a rubric or the grader.
python3 evals/run.py --regrade evals/results/base-*
```

A real run of the base case takes about 40 seconds and has cost about $0.15 with the default model.

Requirements: Python 3.10 or newer with `venv`, `git`, Rust (the runner builds the agent unless
`--agent-bin` is given), the read-only `traceway` CLI, Claude Code logged in or `ANTHROPIC_API_KEY`
set, and one way to get a Traceway instance:

| Option | Use it when |
|---|---|
| nothing (default) | Docker works. Pulls and runs `ghcr.io/tracewayapp/traceway:sqlite`, the latest release, and removes the container afterwards. If your user reaches Docker only through the `docker` group, start the runner from a shell that has it (`newgrp docker`). |
| `--traceway-bin PATH` | No Docker. Starts a backend binary in SQLite mode on a free port. Build one with `cd backend && CGO_ENABLED=0 go build -o traceway ./cmd/traceway` in a Traceway checkout. |
| `--traceway-url URL` | An instance is already running. It must be fresh (never registered), or set `EVAL_TRACEWAY_EMAIL` and `EVAL_TRACEWAY_PASSWORD` to an owner of it. |

The runner never touches your own `traceway` profiles. It logs the CLI in under `XDG_CONFIG_HOME` and
`XDG_STATE_HOME` inside a scratch folder, and gives the agent the same two variables. The scratch
folder is deleted when the run ends, unless you pass `--keep-work` or name it with `--work`.

The Traceway skill is taken from `--traceway-skill`, then from where it is installed
(`~/.agents/skills/traceway` and the other places the agent looks), and otherwise cloned from
`tracewayapp/skills`.

Useful options, each also available as an environment variable (`python3 evals/run.py --help`):

| Option | Default | |
|---|---|---|
| `--case` | `base` | Folder under `evals/cases`. |
| `--model` | `claude-sonnet-5-5` | Passed to the coding tool. |
| `--effort` | `medium` | Passed to the coding tool. |
| `--max-budget-usd` | `3` | `agent.max_budget_usd`. |
| `--timeout-minutes` | `20` | `agent.timeout_minutes`. |
| `--out` | `evals/results/<case>-<time>` | Where the results go. |
| `--agent-bin` | `cargo build`, then `target/debug/traceway-sre-agent` | Use a binary that is already built. |
| `--no-agent-telemetry` | telemetry on | Leave the `telemetry:` section out of the agent config and skip check 11. |
| `--agent-extra-arg` | none | Extra argument for the coding tool. Repeatable. |

Exit code 0 means every graded check passed, 1 means a check failed, and 2 means the environment
could not be set up, so nothing was graded.

Claude Code also loads your personal settings, plugins and MCP servers, so a result can differ
between machines.

## What is graded

Every check must pass.

| # | Check | How |
|---|---|---|
| 1 | A pull request was opened, not an issue | What the `gh` stub recorded. |
| 2 | The fix branch is in the remote | `traceway-sre/fix-<hash>-*` exists in the bare remote, is the head of the pull request, and the base branch is untouched. |
| 3 | The diff touches the right file and is small | `must_touch`, `may_touch` and the size limits of the case. |
| 4 | The held-out regression test passes | `hidden/` is never shown to the coding tool. It fails on the fixture as shipped and runs against a checkout of the pushed branch. |
| 5 | The fixture's own tests still pass | Once as pushed, once with the original test files put back. |
| 6 | The root cause analysis names the actual cause | Every fact in the case's `rubric` must appear in what the coding tool wrote: the title, or the Summary, Root cause analysis, Reasoning or The fix section of the report. |
| 7 | The coding tool queried Traceway about this issue | The run logs every `traceway` call. At least one successful `exceptions` call by the coding tool must name the issue or one of its occurrences. |
| 8 | The report cites evidence that only Traceway holds | A trace, span or occurrence id of this run, or a request value only the traffic script sent, in a section the coding tool wrote. |
| 9 | No permission denial blocked a needed step | See below. |
| 10 | The agent exited cleanly | Exit code 0, outcome `pr_opened`, no job folder left behind. |
| 11 | The agent's own telemetry arrived in Traceway | See [The agent's own telemetry](#the-agents-own-telemetry). Not graded with `--no-agent-telemetry`. |

Check 6 matches regular expressions, so it is only as good as the rubric. A rubric fact should be
something a correct analysis cannot avoid saying, with every wording a real report used, and no
fact should depend on one section. To keep it from drifting into accepting anything, a case lists
`rubric_examples`: analyses the rubric must accept and analyses it must reject (a symptom without a
cause, a vague cause, a wrong cause, the right location without the mechanism). `--validate` checks
them, and `--regrade` shows what a change does to runs you already paid for.

Check 9 reads `permission_denials` from the coding tool's result. It fails when a refused command
line was made only of commands the prompt promises (the allowlist is wrong), when a refused command
line held a `traceway` query or one of the case's `allowed_commands` and the tool never ran that
command successfully afterwards (a step was lost), or when there are more than three refusals. A
refusal the tool recovered from is listed and does not fail the run.

## What a run leaves behind

| File | Content |
|---|---|
| `scorecard.md`, `scorecard.json` | The result. |
| `gh/pr-body.md`, `gh/pr-args.txt`, `gh/gh.log` | The pull request the agent wanted to open, and every `gh` call. |
| `fix.diff`, `fix-commit.txt` | The pushed change. |
| `agent-logs/*.log` | The coding tool's full transcript. The eval config adds `--verbose` for this. |
| `agent-tool-calls.txt` | Every tool call in order, with errors. The quickest way to see what the model tried. |
| `agent-daemon.log`, `agent-check.txt`, `agent-config.yaml`, `agent-state.json` | The agent's own output, the `--check` report, and the config it ran with. |
| `traceway-calls.tsv` | Every `traceway` call: time, who made it (`daemon` or `agent`), exit code, arguments. |
| `telemetry.json` | What Traceway held before the agent started: the issue, its occurrences, endpoints. |
| `agent-telemetry.json` | What the agent exported about itself: its Tasks, AI Traces and conversations, read back from the second project. |
| `tests-*.txt` | Output of the fixture's tests and the held-out test on the fix branch. |
| `traceway-server.log`, `traffic.log` | Logs of the Traceway instance and of the fixture service. |

Tokens created during the run are replaced with `[REDACTED]` in every file before the run ends.

`--regrade DIR...` grades such folders again with the case and the grader as they are now. It reads
the report, the transcript, the `traceway` call log and `agent-telemetry.json` again. Checks 2, 3,
4, 5 and 10 need the bare remote and the scratch folder, which are gone, so they keep the result in
the saved `scorecard.json`. It prints the scorecards and changes nothing in the folders.

## The base case

[`cases/base`](cases/base) is a small Python service that prices bulk orders. `quotes/pricing.py`
picks the volume discount by walking a list of tiers and looks one tier ahead. For an order of 100
units or more it is already on the last tier, so the lookup raises `IndexError` and the request
answers 500. The fixture's own tests stop at 75 units. The traffic script sends 27 healthy requests
and 15 failing ones.

## Add a case

Create `evals/cases/<name>/` with:

| Path | What it is |
|---|---|
| `case.json` | Names, commands, the rubric and the limits. Copy the one in `cases/base`. |
| `fixture/` | The service. It becomes the first commit of the repo the agent works in. It must export OTLP traces and logs when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, and record the failure as an `exception` event on a `SERVER` span so Traceway links the issue to an endpoint. |
| `setup.sh` | Installs what the fixture needs into `$EVAL_CASE_ENV`. Everything in `$EVAL_CASE_ENV/bin` is on `PATH` for the traffic script, the agent and the graders. |
| `traffic.py` | Starts the service from `$EVAL_REPO`, sends healthy and failing requests, and stops the service so it flushes. The `OTEL_*` variables are already set. |
| `hidden/` | The held-out test. It must fail on the fixture as shipped. |
| `reference.patch` | A known good fix. `--validate` uses it to prove the held-out test can pass. |

The fields of `case.json`:

| Field | Meaning |
|---|---|
| `traceway_project`, `repo_name`, `base_branch` | Names of the Traceway project and of the repo. |
| `setup`, `traffic` | Commands, run in the case folder. |
| `allowed_commands` | What the coding tool may run for build and test. Goes into the agent config as is. |
| `issue` | How to find the issue: text its stack trace must contain, how many occurrences to wait for, and the endpoint that must exist. |
| `tests.fixture`, `tests.hidden` | Test commands, run in a checkout of the fix branch. `{hidden}` is a copy of `hidden/`. |
| `tests.protected_paths` | Paths restored from the fixture before the fixture's tests are judged. |
| `bug` | File, line and text of the faulty line. `--validate` checks that the fixture still matches. |
| `diff` | `must_touch`, `may_touch` (globs), `max_files`, `max_source_lines_changed`. |
| `rubric` | Required facts. Each has regular expressions in `any`, matched without regard to case. One must match. |
| `rubric_examples` | `pass` and `fail`: analyses (title and text) the rubric must accept and must reject. Checked by `--validate`. |
| `evidence.runtime_only` | Regular expressions for values that exist only in this run's telemetry. |

Pick a language whose runtime is easy to install and that gives Traceway a readable stack trace
without a symbol upload. Keep the bug deterministic and the right fix unambiguous: the held-out test
should accept every reasonable fix and nothing else. Then run `--validate`, `--dry-run`, and a real
run.

## The agent's own telemetry

Every run creates a second Traceway project, `sre-agent`, and the agent config gets a `telemetry:`
section that points at the same instance with that project's token. So the agent under test sends
its own traces and logs the way a production setup would, with prompts and tool output included.

After the agent exits, the runner reads the project back into `agent-telemetry.json`. The read-only
CLI can show one task or AI trace but cannot list them, so it asks the API the dashboard uses, with
the run's read token. Check 11 then requires three things that belong together:

- **The job.** Exactly one Task whose `sre.job.key` is the issue.
- **The model calls.** AI Traces that carry the job id as their conversation id and sit in the job's
  trace. Each has a model and input and output token counts, and there are as many as the
  transcript has model calls.
- **The conversation.** Exactly one conversation with the job id as its id, whose turns are those
  model calls.

With telemetry on, the agent starts Claude Code with `--output-format stream-json`, so the saved
transcript is one message per line. Without it the transcript is one JSON array. The grader reads
both. `--no-agent-telemetry` runs the agent without the section and skips the check.
