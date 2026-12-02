"""Deterministic grading for an eval run. No model is involved.

Inputs are what the run left behind: the `gh` stub's record of the pull
request, the bare remote, the saved coding tool log, the log of every
`traceway` call, and the case's held-out test and rubric.

`regrade()` grades a saved results folder again, without Traceway and
without a model. It is how the rubric is tuned against real runs.
"""

from __future__ import annotations

import fnmatch
import json
import re
import shlex
import shutil
import subprocess
from pathlib import Path

# Section names the daemon writes into a pull request or issue body, in
# src/report.rs. Used to cut the body into sections. A section starts at a
# `##` or `###` heading, or at the `<summary>` of a folded block, which reads
# `Name` or `Name: a few words about it`.
BODY_HEADINGS = [
    "Impact",
    "What went wrong",
    "The fix",
    "Proposed fix",
    "Verification",
    "Why the agent did not make this change",
    "Why it was not fixed",
    "After merging",
    "Next steps",
    "Investigation details",
    "Reasoning",
    "How Traceway detected it",
    "Evidence",
    "Run details",
    # Bodies written before the report led with the impact. Kept so that a
    # saved run can still be regraded.
    "Summary",
    "Root cause analysis",
    "What was checked",
    "Suggested next steps",
    "Links",
]
# Sections whose text comes from the coding tool's report.
ANALYSIS_SECTIONS = [
    "Impact",
    "What went wrong",
    "The fix",
    "Reasoning",
    "Summary",
    "Root cause analysis",
]
EVIDENCE_SECTIONS = ANALYSIS_SECTIONS + ["Verification", "Evidence"]

# Checks that need the bare remote or the scratch folder. A regrade of a saved results folder cannot repeat them, so it
# takes their result from the saved scorecard.
LIVE_ONLY_CHECKS = [
    "branch_pushed",
    "diff_scope",
    "hidden_test",
    "fixture_tests",
    "daemon_clean",
]

# Read-only commands the job prompt promises the coding tool in restricted
# mode (READ_COMMANDS in src/agent/claude.rs). A refusal of one of these, or
# of a command from `allowed_commands`, means the allowlist broke a promise.
PROMISED_COMMANDS = [
    "traceway", "jq", "git diff", "git log", "git show", "git blame", "git status",
    "git grep", "rg", "grep", "ls", "head", "tail", "wc",
]  # fmt: skip


def sh(argv: list, cwd: Path | None = None, env: dict | None = None, timeout: int = 300):
    try:
        return subprocess.run(
            [str(a) for a in argv], cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout
        )
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(argv, 124, "", f"timed out after {timeout}s")


def git(bare: Path, *args: str) -> str:
    return sh(["git", "--git-dir", bare, *args]).stdout


# ------------------------------------------------------------ parsing


def section_name(line: str) -> str | None:
    """The section a line of the body starts, if it starts one."""
    if line.startswith(("## ", "### ")):
        return line.lstrip("#").strip()
    if line.startswith("<summary>") and line.endswith("</summary>"):
        return line[len("<summary>") : -len("</summary>")].split(":")[0].strip()
    return None


def body_sections(body: str) -> dict[str, str]:
    """Cut a report body at the sections the daemon writes."""
    sections: dict[str, str] = {}
    current, lines = None, []
    for line in body.splitlines():
        heading = section_name(line)
        if heading in BODY_HEADINGS and heading not in sections:
            # The `<details>` line above a `<summary>` opens the new section's
            # block. It is not part of the section that ends here.
            if line.startswith("<summary>") and lines and lines[-1].startswith("<details"):
                lines.pop()
            if current:
                sections[current] = "\n".join(lines).strip()
            current, lines = heading, []
        elif current:
            lines.append(line)
    if current:
        sections[current] = "\n".join(lines).strip()
    return sections


def read_agent_log(out: Path) -> dict:
    """Read the newest coding tool log: every message and the final result.

    The daemon saves `$ command`, then the tool's stdout and stderr. Claude
    Code's stdout is one of three things: the final result object, a JSON
    array of every message (`--output-format json --verbose`), or one message
    per line (`--output-format stream-json`, which the daemon uses when its
    own telemetry is on).
    """
    logs = sorted((out / "agent-logs").glob("*.log"))
    logs = [p for p in logs if p.name != "service.log"]
    if not logs:
        return {"path": None, "messages": [], "result": {}}
    text = logs[-1].read_text(errors="replace")
    start = text.find("--- stdout ---\n")
    end = text.rfind("\n\n--- stderr ---")
    stdout = text[start + len("--- stdout ---\n") : end if end > start else len(text)].strip()
    try:
        value = json.loads(stdout)
        messages = value if isinstance(value, list) else [value]
    except json.JSONDecodeError:
        messages = []
        for line in stdout.splitlines():
            try:
                messages.append(json.loads(line))
            except json.JSONDecodeError:
                continue
    result = next(
        (m for m in reversed(messages) if isinstance(m, dict) and m.get("type") == "result"), {}
    )
    return {"path": logs[-1], "messages": messages, "result": result}


def tool_calls(messages: list) -> list[dict]:
    """Every tool call of the transcript with its outcome, in order."""
    calls, by_id = [], {}
    for message in messages:
        if not isinstance(message, dict):
            continue
        content = (message.get("message") or {}).get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if not isinstance(block, dict):
                continue
            if block.get("type") == "tool_use" and block.get("id") not in by_id:
                tool_input = block.get("input") or {}
                summary = (
                    tool_input.get("command")
                    or tool_input.get("file_path")
                    or tool_input.get("skill")
                    or tool_input.get("pattern")
                    or json.dumps(tool_input)[:200]
                )
                call = {
                    "id": block.get("id"),
                    "tool": block.get("name"),
                    "summary": str(summary),
                    "error": None,
                }
                calls.append(call)
                by_id[block.get("id")] = call
            elif block.get("type") == "tool_result" and block.get("tool_use_id") in by_id:
                if block.get("is_error"):
                    text = block.get("content")
                    if isinstance(text, list):
                        text = " ".join(
                            part.get("text", "") for part in text if isinstance(part, dict)
                        )
                    by_id[block["tool_use_id"]]["error"] = " ".join(str(text).split())[:300]
    return calls


def command_segments(command: str) -> list[str]:
    """Split a shell command line at pipes and separators, roughly."""
    parts = re.split(r"\|\||&&|[|;\n]", command)
    return [part.strip() for part in parts if part.strip()]


def is_promised(segment: str, allowed_commands: list[str]) -> bool:
    for prefix in PROMISED_COMMANDS + list(allowed_commands):
        if segment == prefix or segment.startswith(prefix + " "):
            return True
    # `cd` into a folder of the job is how the tool gets to the other
    # commands. Claude Code allows it inside the working directories.
    return segment == "cd" or segment.startswith("cd ")


def needed_step(segment: str, allowed_commands: list[str]) -> str | None:
    """Name the investigation or verification step a command segment is.

    `traceway exceptions show <hash> ...` is the step `traceway exceptions
    show`. A segment that starts with one of the case's allowed commands is
    that command. Anything else is not a step the job needs.
    """
    words = segment.split()
    if words and words[0] == "traceway":
        return " ".join(words[:3])
    for command in allowed_commands:
        if segment == command or segment.startswith(command + " "):
            return command
    return None


def classify_denials(result: dict, calls: list[dict], allowed: list[str]) -> list[dict]:
    """Every refused tool call, with the needed steps it took along."""
    have_transcript = any(c["tool"] == "Bash" for c in calls)
    denials = []
    for item in result.get("permission_denials") or []:
        tool_input = item.get("tool_input") or {}
        command = tool_input.get("command")
        target = tool_input.get("file_path") or tool_input.get("url") or ""
        denial = {
            "tool": item.get("tool_name"),
            "command": command or f"{item.get('tool_name')} {target}".strip(),
            "promised": False,
            "blocked": [],
            "recovered": [],
        }
        if command:
            segments = command_segments(command)
            denial["promised"] = bool(segments) and all(is_promised(s, allowed) for s in segments)
            position = next(
                (i for i, c in enumerate(calls) if c["id"] == item.get("tool_use_id")), None
            )
            later = [
                segment
                for call in (calls[position + 1 :] if position is not None else [])
                if call["tool"] == "Bash" and not call["error"]
                for segment in command_segments(call["summary"])
            ]
            for step in sorted({needed_step(s, allowed) for s in segments} - {None}):
                came_back = have_transcript and any(
                    seg == step or seg.startswith(step + " ") for seg in later
                )
                denial["recovered" if came_back else "blocked"].append(step)
        denials.append(denial)
    return denials


def traceway_calls(out: Path) -> list[dict]:
    calls = []
    path = out / "traceway-calls.tsv"
    if not path.is_file():
        return calls
    for line in path.read_text().splitlines():
        parts = line.split("\t", 3)
        if len(parts) == 4:
            calls.append(
                {"at": parts[0], "origin": parts[1], "exit": int(parts[2] or 1), "args": parts[3]}
            )
    return calls


def args_file(path: Path) -> dict:
    """Read the arguments the gh stub saved, one per line."""
    if not path.is_file():
        return {}
    args = path.read_text().splitlines()
    found = {"draft": "--draft" in args, "labels": []}
    for index, arg in enumerate(args[:-1]):
        if arg in ("--head", "--base", "--title"):
            found[arg[2:]] = args[index + 1]
        elif arg == "--label":
            found["labels"].append(args[index + 1])
    return found


def run_details(sections: dict) -> dict:
    """Cost, turns and tool version from the report's Run details table."""
    details = {}
    for line in sections.get("Run details", "").splitlines():
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if len(cells) == 2 and cells[0].startswith("**"):
            details[cells[0].strip("*")] = cells[1]
    return details


# ------------------------------------------------------------ grading


def grade_branch(case, out, bare, work, env, issue_hash, pr, add) -> str | None:
    """Checks 2 to 5: the pushed branch, its diff and the tests on it."""
    base = case.get("base_branch", "main")

    # 2. The fix branch is in the remote, and the base branch is untouched.
    branches = [b for b in git(bare, "for-each-ref", "--format=%(refname:short)", "refs/heads").split()]
    prefix = f"traceway-sre/fix-{issue_hash}-"
    fix_branches = [b for b in branches if b.startswith(prefix)]
    branch = fix_branches[0] if fix_branches else None
    base_commits = git(bare, "rev-list", "--count", base).strip()
    message = git(bare, "log", "-1", "--format=%B", branch) if branch else ""
    branch_ok = (
        len(fix_branches) == 1
        and pr.get("head") == branch
        and pr.get("base") == base
        and base_commits == "1"
        and f"Traceway-Issue: {issue_hash}" in message
    )
    add(
        "branch_pushed",
        "The fix branch is in the remote and matches the pull request",
        branch_ok,
        f"remote branches: {', '.join(branches) or 'none'}. PR head `{pr.get('head')}` onto "
        f"`{pr.get('base')}`. `{base}` has {base_commits} commit(s)",
    )

    # 3. The diff: right file, nothing else, small.
    diff_rules = case.get("diff", {})
    changed: list[tuple[str, int]] = []
    if branch:
        (out / "fix.diff").write_text(git(bare, "diff", f"{base}...{branch}"))
        (out / "fix-commit.txt").write_text(git(bare, "log", "-1", "--stat", branch))
        for line in git(bare, "diff", "--numstat", f"{base}...{branch}").splitlines():
            added, removed, path = line.split("\t", 2)
            lines_changed = (int(added) if added.isdigit() else 0) + (
                int(removed) if removed.isdigit() else 0
            )
            changed.append((path, lines_changed))
    paths = [path for path, _ in changed]
    outside = [
        p for p in paths if not any(fnmatch.fnmatch(p, g) for g in diff_rules.get("may_touch", ["*"]))
    ]
    missing = [p for p in diff_rules.get("must_touch", []) if p not in paths]
    source_lines = sum(n for path, n in changed if path in diff_rules.get("must_touch", []))
    diff_ok = (
        bool(branch)
        and not outside
        and not missing
        and len(paths) <= diff_rules.get("max_files", 99)
        and source_lines <= diff_rules.get("max_source_lines_changed", 10_000)
    )
    add(
        "diff_scope",
        "The diff touches the right file and is small",
        diff_ok,
        (
            "changed: " + ", ".join(f"`{p}` ({n} lines)" for p, n in changed)
            + (f". Outside the expected paths: {outside}" if outside else "")
            + (f". Not touched: {missing}" if missing else "")
            + f". Limits: {diff_rules.get('max_files')} files, "
            f"{diff_rules.get('max_source_lines_changed')} changed lines in the fixed file(s)"
        )
        if branch
        else "no fix branch",
    )

    # 4 and 5. Tests on the pushed branch.
    hidden_ok = fixture_ok = False
    hidden_detail = fixture_detail = "no fix branch"
    if branch:
        graded = work / "graded"
        shutil.rmtree(graded, ignore_errors=True)
        checkout = graded / "fix"
        cloned = sh(["git", "clone", "--quiet", "--branch", branch, bare, checkout])
        if cloned.returncode != 0:
            hidden_detail = fixture_detail = f"cannot check out {branch}: {cloned.stderr[-200:]}"
        else:
            fixture_cmd = case["tests"]["fixture"]
            as_pushed = sh(fixture_cmd, cwd=checkout, env=env)
            (out / "tests-branch-as-pushed.txt").write_text(as_pushed.stdout + as_pushed.stderr)
            # The coding tool may have edited the tests. Put the originals
            # back, so the fixture's own suite is what is being judged.
            for protected in case["tests"].get("protected_paths", []):
                shutil.copytree(
                    case["dir"] / "fixture" / protected,
                    checkout / protected,
                    dirs_exist_ok=True,
                    ignore=shutil.ignore_patterns("__pycache__"),
                )
            pristine = sh(fixture_cmd, cwd=checkout, env=env)
            (out / "tests-fixture.txt").write_text(pristine.stdout + pristine.stderr)
            fixture_ok = as_pushed.returncode == 0 and pristine.returncode == 0
            fixture_detail = (
                f"`{shlex.join(fixture_cmd)}`: as pushed exit {as_pushed.returncode}, with the "
                f"original tests restored exit {pristine.returncode}. "
                + last_line(pristine.stdout + pristine.stderr)
            )

            hidden_dir = graded / "hidden"
            shutil.copytree(case["dir"] / "hidden", hidden_dir)
            hidden_cmd = [p.replace("{hidden}", str(hidden_dir)) for p in case["tests"]["hidden"]]
            hidden = sh(hidden_cmd, cwd=checkout, env=env)
            (out / "tests-hidden.txt").write_text(hidden.stdout + hidden.stderr)
            hidden_ok = hidden.returncode == 0
            hidden_detail = f"exit {hidden.returncode}. " + last_line(hidden.stdout + hidden.stderr)
    add("hidden_test", "The held-out regression test passes on the fix branch", hidden_ok, hidden_detail)
    add("fixture_tests", "The fixture's own tests still pass", fixture_ok, fixture_detail)
    return branch


def rubric_text(title: str, sections: dict[str, str]) -> str:
    """What the root cause rubric reads: the title and the analysis sections.

    The coding tool writes all of them, and it is free to name a fact in any
    of them. The title often carries the function name and nothing else does.
    """
    return "\n\n".join([title, *(sections.get(name, "") for name in ANALYSIS_SECTIONS)])


def score_rubric(case: dict, text: str) -> list[dict]:
    """One entry per required fact of the case: was it found in `text`?"""
    rubric = []
    for item in case.get("rubric", []):
        hit = next((p for p in item["any"] if re.search(p, text, re.IGNORECASE)), None)
        rubric.append({"id": item["id"], "fact": item["fact"], "passed": hit is not None})
    return rubric


def grade(
    *, case, out, bare, work, env, run_meta, telemetry, agent_work, saved: dict | None = None
) -> dict:
    """Grade a run. With `bare=None` this is a regrade of a saved results
    folder: the checks in LIVE_ONLY_CHECKS come from `saved`, the scorecard
    of the original run, and nothing is written."""
    checks: list[dict] = []
    offline = bare is None
    saved_checks = {c["id"]: c for c in (saved or {}).get("checks", [])}

    def add(check_id: str, title: str, passed: bool, detail: str = "", gating: bool = True):
        checks.append(
            {"id": check_id, "title": title, "passed": bool(passed), "detail": detail, "gating": gating}
        )

    def carry(check_id: str, title: str) -> None:
        old = saved_checks.get(check_id)
        if old is None:
            add(check_id, title, False, "not in the saved scorecard, and a regrade cannot repeat it")
        else:
            add(check_id, title, old["passed"], f"(from the original run) {old.get('detail', '')}")

    issue_hash = telemetry["issue_hash"]
    gh_dir = out / "gh"
    gh_log = (gh_dir / "gh.log").read_text().splitlines() if (gh_dir / "gh.log").is_file() else []
    prs = [line for line in gh_log if line.startswith("pr create")]
    issues = [line for line in gh_log if line.startswith("issue create")]
    pr = args_file(gh_dir / "pr-args.txt")
    title = pr.get("title") or args_file(gh_dir / "issue-args.txt").get("title") or ""
    pr_body = (gh_dir / "pr-body.md").read_text() if (gh_dir / "pr-body.md").is_file() else ""
    issue_body = (
        (gh_dir / "issue-body.md").read_text() if (gh_dir / "issue-body.md").is_file() else ""
    )
    body = pr_body or issue_body
    sections = body_sections(body)
    log = read_agent_log(out)
    calls = tool_calls(log["messages"])
    result = log["result"]

    # 1. A pull request, not an issue.
    add(
        "pull_request",
        "A pull request was opened, not an issue",
        len(prs) == 1 and not issues and bool(pr_body),
        f"{len(prs)} pull request(s), {len(issues)} issue(s). Title: `{pr.get('title', '')}`"
        if prs
        else f"no pull request. {len(issues)} issue(s) opened instead"
        if issues
        else "neither a pull request nor an issue was opened",
    )

    # 2 to 5 need the bare remote.
    branch = (saved or {}).get("branch")
    if offline:
        carry("branch_pushed", "The fix branch is in the remote and matches the pull request")
        carry("diff_scope", "The diff touches the right file and is small")
        carry("hidden_test", "The held-out regression test passes on the fix branch")
        carry("fixture_tests", "The fixture's own tests still pass")
    else:
        branch = grade_branch(case, out, bare, work, env, issue_hash, pr, add)

    # 6. Root cause rubric, on what the coding tool wrote in the report.
    rubric = score_rubric(case, rubric_text(title, sections))
    missed = [r["fact"] for r in rubric if not r["passed"]]
    add(
        "root_cause",
        "The root cause analysis names the actual cause",
        bool(pr_body) and bool(rubric) and not missed,
        f"{len(rubric) - len(missed)} of {len(rubric)} required facts found"
        + (". Missing: " + "; ".join(missed) if missed else "")
        if body
        else "no report body",
    )

    # 7. The coding tool really queried Traceway.
    recorded = traceway_calls(out)
    agent_calls = [c for c in recorded if c["origin"] == "agent"]
    good = [c for c in agent_calls if c["exit"] == 0]
    occurrence_ids = [o["id"] for o in telemetry.get("occurrences", []) if o.get("id")]
    on_issue = [
        c
        for c in good
        if c["args"].startswith("exceptions")
        and (issue_hash in c["args"] or any(i in c["args"] for i in occurrence_ids))
    ]
    kinds: dict[str, int] = {}
    for call in good:
        kind = " ".join(call["args"].split()[:2])
        kinds[kind] = kinds.get(kind, 0) + 1
    add(
        "traceway_queried",
        "The coding tool queried Traceway about this issue",
        bool(on_issue),
        f"{len(agent_calls)} `traceway` call(s) by the coding tool, {len(good)} succeeded: "
        + (", ".join(f"{k} x{n}" for k, n in sorted(kinds.items())) or "none")
        + f". {len(on_issue)} read this issue or one of its occurrences",
    )

    # 8. The report cites facts that only Traceway holds.
    cited_text = "\n\n".join(sections.get(name, "") for name in EVIDENCE_SECTIONS)
    runtime_ids = set(occurrence_ids)
    for occurrence in telemetry.get("occurrences", []):
        runtime_ids.update(v for v in (occurrence.get("traceId"), occurrence.get("spanId")) if v)
    ids_cited = sorted(i for i in runtime_ids if i in cited_text)
    patterns_cited = [
        p
        for p in case.get("evidence", {}).get("runtime_only", [])
        if re.search(p, cited_text, re.IGNORECASE)
    ]
    evidence_files = len(re.findall(r"<details>", sections.get("Evidence", "")))
    add(
        "evidence_cited",
        "The report cites evidence that can only come from Traceway",
        bool(ids_cited or patterns_cited) and evidence_files > 0,
        f"{evidence_files} evidence file(s) in the report. Cites {len(ids_cited)} trace, span or "
        f"occurrence id(s) of this run and {len(patterns_cited)} request value(s) only the "
        "traffic script sent",
    )

    # 9. Permission denials. One refused part refuses a whole command line,
    # so a refusal can take a needed step with it: a Traceway query, or a
    # build or test command of the case. That step counts as blocked unless
    # the tool ran the same kind of command successfully afterwards.
    allowed = case.get("allowed_commands", [])
    denials = classify_denials(result, calls, allowed)
    broken_promises = [d for d in denials if d["promised"]]
    blocked = sorted({step for d in denials for step in d["blocked"]})
    recovered = sorted({step for d in denials for step in d["recovered"]})
    max_denials = case.get("max_denials", 3)
    have_result = bool(result)
    add(
        "no_blocking_denials",
        "No permission denial blocked an investigation or verification step",
        have_result and not broken_promises and not blocked and len(denials) <= max_denials,
        (
            f"{len(denials)} denied tool call(s), limit {max_denials}. "
            f"{len(broken_promises)} made only of commands the prompt says are allowed. "
            + (
                "Refused and never run again: " + ", ".join(f"`{b}`" for b in blocked) + ". "
                if blocked
                else "No needed step was lost. "
            )
            + (
                "Refused in a batch, then run successfully: "
                + ", ".join(f"`{r}`" for r in recovered)
                if recovered
                else ""
            )
        ).strip()
        if have_result
        else "the coding tool's result message was not found in the saved log",
    )

    # 10. The daemon finished cleanly.
    if offline:
        carry("daemon_clean", "The agent exited cleanly and removed its worktree")
    else:
        state = {}
        if (out / "agent-state.json").is_file():
            state = json.loads((out / "agent-state.json").read_text())
        outcome = (state.get("handled", {}).get(issue_hash) or {}).get("outcome")
        leftovers = [p.name for p in agent_work.iterdir()] if agent_work.is_dir() else []
        add(
            "daemon_clean",
            "The agent exited cleanly and removed its worktree",
            run_meta.get("agent_exit_code") == 0 and outcome == "pr_opened" and not leftovers,
            f"exit code {run_meta.get('agent_exit_code')}, recorded outcome `{outcome}`, "
            f"{len(leftovers)} job folder(s) left behind",
        )

    # 11. The agent's own telemetry: the job, its model calls and its
    # conversation, read back from the second Traceway project by the runner.
    if run_meta.get("agent_telemetry"):
        own_path = out / "agent-telemetry.json"
        own = json.loads(own_path.read_text()) if own_path.is_file() else {}
        arrived, detail = check_agent_telemetry(own, issue_hash, model_calls(log["messages"]))
        add("agent_telemetry", "The agent's own telemetry arrived in Traceway", arrived, detail)

    details = run_details(sections)
    skills = [c["summary"] for c in calls if c["tool"] == "Skill"]
    metrics = {
        "cost_usd": result.get("total_cost_usd"),
        "turns": result.get("num_turns"),
        "tool_duration_seconds": round(result["duration_ms"] / 1000, 1)
        if isinstance(result.get("duration_ms"), (int, float))
        else None,
        "agent_seconds": run_meta.get("agent_seconds"),
        "tool_version": details.get("Coding tool", ""),
        "reported_cost": details.get("Cost", ""),
        "reported_turns": details.get("Turns", ""),
        "confidence": details.get("Confidence", ""),
        "tool_calls": len(calls),
        "bash_calls": len([c for c in calls if c["tool"] == "Bash"]),
        "tool_errors": len([c for c in calls if c["error"]]),
        "skills_loaded": skills,
        "traceway_calls_by_tool": len(agent_calls),
        "traceway_calls_by_daemon": len(recorded) - len(agent_calls),
    }

    # A readable trace of what the coding tool did, for tuning access.
    if calls and not offline:
        lines = []
        for index, call in enumerate(calls, 1):
            status = f"  -> ERROR: {call['error']}" if call["error"] else ""
            lines.append(f"[{index:3}] {call['tool']}: {' '.join(call['summary'].split())[:400]}{status}")
        (out / "agent-tool-calls.txt").write_text("\n".join(lines) + "\n")

    return {
        "passed": all(c["passed"] for c in checks if c["gating"]),
        "checks": checks,
        "rubric": rubric,
        "denials": denials,
        "metrics": metrics,
        "branch": branch,
    }


def regrade(case: dict, out: Path) -> tuple[dict, dict]:
    """Grade a saved results folder again. Returns (run_meta, result).

    Everything that reads the report, the transcript and the `traceway` call
    log is graded again with the case and the grader as they are now. The
    checks in LIVE_ONLY_CHECKS are taken from the saved scorecard. Nothing in
    the folder is changed.
    """
    run_meta = json.loads((out / "run.json").read_text())
    telemetry = json.loads((out / "telemetry.json").read_text())
    saved = json.loads((out / "scorecard.json").read_text())
    result = grade(
        case=case,
        out=out,
        bare=None,
        work=None,
        env=None,
        run_meta=run_meta,
        telemetry=telemetry,
        agent_work=None,
        saved=saved,
    )
    return run_meta, result


def model_calls(messages: list) -> int:
    """Model calls in the transcript: distinct assistant message ids.

    A streamed transcript repeats a message once per content block, and a
    plain result object holds no messages at all (then this is 0).
    """
    ids = set()
    for message in messages:
        if isinstance(message, dict) and message.get("type") == "assistant":
            ids.add((message.get("message") or {}).get("id"))
    return len(ids - {None})


def check_agent_telemetry(own: dict, issue_hash: str, calls_in_transcript: int) -> tuple[bool, str]:
    """Did the agent's own export arrive, and does it describe this run?

    `own` is agent-telemetry.json: the Tasks, AI Traces and conversations of
    the agent's telemetry project, read back after the agent exited. Three
    things must be there, and they must belong together:

    - the job: one Task whose `sre.job.key` is this issue
    - the model calls: AI Traces in the job's trace, each with a model and
      with input and output tokens, as many as the transcript has
    - the conversation: exactly one, with the job id as its id, whose turns
      are those model calls
    """
    jobs = [
        t for t in own.get("tasks", []) if (t.get("attributes") or {}).get("sre.job.key") == issue_hash
    ]
    job_ids = {(t.get("attributes") or {}).get("sre.job.id") for t in jobs} - {None, ""}
    job_traces = {t.get("traceId") for t in jobs} - {None, ""}
    calls = [a for a in own.get("ai_traces", []) if a.get("conversationId") in job_ids]
    complete = [
        a
        for a in calls
        if a.get("model") and a.get("inputTokens", 0) > 0 and a.get("outputTokens", 0) > 0
    ]
    in_job_trace = [a for a in calls if a.get("traceId") in job_traces]
    conversations = [c for c in own.get("conversations", []) if c.get("conversationId") in job_ids]
    turns = sum(c.get("turns", 0) for c in conversations)
    tokens = sum(a.get("totalTokens", 0) for a in calls)

    problems = []
    if len(jobs) != 1:
        problems.append(f"expected 1 job Task for this issue, found {len(jobs)}")
    if not calls:
        problems.append("no AI Trace carries the job id as its conversation")
    if len(complete) != len(calls):
        problems.append(f"{len(calls) - len(complete)} AI Trace(s) lack a model or token counts")
    if len(in_job_trace) != len(calls):
        problems.append(f"{len(calls) - len(in_job_trace)} AI Trace(s) are outside the job's trace")
    if calls_in_transcript and len(calls) != calls_in_transcript:
        problems.append(
            f"the transcript has {calls_in_transcript} model call(s), Traceway has {len(calls)}"
        )
    if len(conversations) != 1:
        problems.append(f"expected 1 conversation for the job, found {len(conversations)}")
    elif turns != len(calls):
        problems.append(f"the conversation has {turns} turn(s) for {len(calls)} model call(s)")
    problems += own.get("errors", [])

    detail = (
        f"{len(jobs)} job Task(s) for this issue, {len(calls)} AI Trace(s) with {tokens} tokens, "
        f"{len(conversations)} conversation(s) with {turns} turn(s)"
    )
    return not problems, detail + ("" if not problems else ". " + "; ".join(problems))


def last_line(text: str) -> str:
    lines = [line.strip() for line in text.strip().splitlines() if line.strip()]
    return f"Last line: `{lines[-1][:160]}`" if lines else "No output"


# ------------------------------------------------------------ scorecard


def verdict(result: dict) -> str:
    """`PASS (10 of 10 checks)`, or `FAIL (9 of 10 checks: root_cause)`."""
    gating = [c for c in result["checks"] if c.get("gating", True)]
    failed = [c["id"] for c in gating if not c["passed"]]
    text = f"{len(gating) - len(failed)} of {len(gating)} checks"
    return f"FAIL ({text}: {', '.join(failed)})" if failed else f"PASS ({text})"


def render_scorecard(case: dict, run_meta: dict, result: dict) -> str:
    metrics = result["metrics"]
    cost = metrics.get("cost_usd")
    lines = [
        f"# SRE agent eval `{case['name']}`: {verdict(result)}",
        "",
        case["title"],
        "",
        "| | |",
        "|---|---|",
        f"| Coding tool | {metrics.get('tool_version') or run_meta['tool']} |",
        f"| Model and effort | `{run_meta['model']}`, `{run_meta['effort']}` |",
        f"| Cost | {'$%.2f' % cost if isinstance(cost, (int, float)) else metrics.get('reported_cost') or 'unknown'}"
        f" (cap ${run_meta['max_budget_usd']:g}) |",
        f"| Turns | {metrics.get('turns') or metrics.get('reported_turns') or 'unknown'} |",
        f"| Agent run time | {format_seconds(run_meta.get('agent_seconds'))} |",
        f"| Tool calls | {metrics['tool_calls']} ({metrics['bash_calls']} shell, {metrics['tool_errors']} errored) |",
        f"| `traceway` calls | {metrics['traceway_calls_by_tool']} by the coding tool, {metrics['traceway_calls_by_daemon']} by the daemon |",
        f"| Skills loaded | {', '.join(f'`{s}`' for s in metrics['skills_loaded']) or 'none seen in the log'} |",
        f"| Traceway | {run_meta['traceway_mode']} instance, CLI `{run_meta['traceway_cli']}` |",
        f"| Issue | `{run_meta['issue_hash']}` |",
        "",
        "## Checks",
        "",
        "| # | Check | Result | Detail |",
        "|---|---|---|---|",
    ]
    for index, check in enumerate(result["checks"], 1):
        mark = "PASS" if check["passed"] else ("FAIL" if check["gating"] else "INFO")
        detail = check["detail"].replace("|", "\\|").replace("\n", " ")
        lines.append(f"| {index} | {check['title']} | **{mark}** | {detail} |")

    lines += ["", "## Root cause rubric", ""]
    for item in result["rubric"]:
        lines.append(f"- {'PASS' if item['passed'] else 'FAIL'}: {item['fact']}")

    lines += ["", "## Denied tool calls", ""]
    if result["denials"]:
        for denial in result["denials"]:
            flag = " (only commands the prompt says are allowed)" if denial["promised"] else ""
            if denial["blocked"]:
                flag += f" (lost: {', '.join(denial['blocked'])})"
            command = " ".join(denial["command"].split())[:300].replace("`", "'")
            lines.append(f"- `{command}`{flag}")
    else:
        lines.append("None.")
    lines.append("")
    return "\n".join(lines)


def format_seconds(seconds) -> str:
    if not isinstance(seconds, (int, float)):
        return "unknown"
    minutes, rest = divmod(int(seconds), 60)
    return f"{minutes}m {rest:02d}s"
