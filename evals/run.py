#!/usr/bin/env python3
"""End-to-end eval for traceway-sre-agent.

One run does the whole thing for one case:

  1. start a Traceway instance (Docker image, a backend binary, or one that
     is already running) and bootstrap it: owner, organization, projects,
     a read token and a `traceway` CLI profile
  2. copy the case's fixture into a fresh git repo with a local bare remote
  3. run the fixture service with real OpenTelemetry export and drive
     traffic that hits its bug, then wait for the issue to show up
  4. run the real traceway-sre-agent binary with a real coding tool on that
     issue (`trigger --project ... --issue <hash>`), with `gh` replaced by a
     stub that records the pull request or issue it would have opened
  5. read back what the agent exported about itself (its own OpenTelemetry
     goes to a second project of the same instance)
  6. grade the result deterministically and print a scorecard

`--validate` stops after checking the case, `--dry-run` does everything
except starting the coding tool, and `--regrade DIR` grades a saved results
folder again. All three are free.

Only the Python standard library is used. See evals/README.md.

Exit codes: 0 every graded check passed, 1 a graded check failed,
2 the environment could not be set up (nothing was graded).
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

EVALS_DIR = Path(__file__).resolve().parent
REPO_ROOT = EVALS_DIR.parent
sys.path.insert(0, str(EVALS_DIR / "lib"))
sys.dont_write_bytecode = True  # keep __pycache__ out of the repo

import grade  # noqa: E402  (needs the path above)

DEFAULT_IMAGE = "ghcr.io/tracewayapp/traceway:sqlite"
DEFAULT_MODEL = "claude-sonnet-5-5"
DEFAULT_EFFORT = "medium"
SKILLS_REPO = "https://github.com/tracewayapp/skills"
CLI_PROFILE = "eval"
# Name of the second Traceway project, for the agent's own telemetry.
AGENT_TELEMETRY_PROJECT = "sre-agent"

EXIT_PASS, EXIT_FAIL, EXIT_SETUP = 0, 1, 2


class SetupError(Exception):
    """The environment is not usable. Nothing about the agent was measured."""


# ---------------------------------------------------------------- output

START = time.monotonic()


def step(title: str) -> None:
    print(f"\n[{time.monotonic() - START:6.1f}s] {title}", flush=True)


def note(text: str) -> None:
    print(f"         {text}", flush=True)


# ------------------------------------------------------------- processes


def run(
    argv: list[str],
    *,
    cwd: Path | None = None,
    env: dict | None = None,
    stdin: str | None = None,
    timeout: int = 300,
    check: bool = True,
) -> subprocess.CompletedProcess:
    """Run a command and capture its output. Raises SetupError on failure."""
    try:
        done = subprocess.run(
            [str(a) for a in argv],
            cwd=cwd,
            env=env,
            input=stdin,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except FileNotFoundError as error:
        raise SetupError(f"`{argv[0]}` is not installed: {error}") from None
    except subprocess.TimeoutExpired:
        raise SetupError(f"`{' '.join(map(str, argv[:4]))} ...` did not finish in {timeout}s") from None
    if check and done.returncode != 0:
        detail = (done.stderr.strip() or done.stdout.strip())[-1500:]
        raise SetupError(
            f"`{' '.join(map(str, argv[:6]))}` failed with exit {done.returncode}:\n{detail}"
        )
    return done


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def port_in_use(port: int) -> bool:
    with socket.socket() as sock:
        sock.settimeout(1)
        return sock.connect_ex(("127.0.0.1", port)) == 0


# ---------------------------------------------------------------- Traceway


def http_json(method: str, url: str, token: str | None = None, body: dict | None = None):
    """Small JSON client for the Traceway dashboard API. Returns (status, json)."""
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    if token:
        request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            raw, status = response.read(), response.status
    except urllib.error.HTTPError as error:
        raw, status = error.read(), error.code
    try:
        return status, json.loads(raw or b"null")
    except json.JSONDecodeError:
        return status, {"raw": raw.decode(errors="replace")[:400]}


class Traceway:
    """A Traceway instance for one run, and how it was started."""

    def __init__(self, url: str, mode: str):
        self.url = url.rstrip("/")
        self.mode = mode  # external | binary | docker
        self.process: subprocess.Popen | None = None
        self.container: str | None = None
        self.log_path: Path | None = None

    @classmethod
    def external(cls, url: str) -> "Traceway":
        return cls(url, "external")

    @classmethod
    def from_binary(cls, binary: str, port: int, data_dir: Path, log_path: Path) -> "Traceway":
        """The backend binary in SQLite mode, the way the published image runs it."""
        if not Path(binary).is_file():
            raise SetupError(f"Traceway binary not found: {binary}")
        data_dir.mkdir(parents=True, exist_ok=True)
        self = cls(f"http://127.0.0.1:{port}", "binary")
        self.log_path = log_path
        env = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(data_dir),
            "TZ": "UTC",
            "GIN_MODE": "release",
            "JWT_SECRET": secrets.token_hex(24),
            "DB_TYPE": "sqlite",
            "SQLITE_PATH": str(data_dir / "traceway.db"),
            "SQLITE_CACHE_SIZE_MB": "64",
            "STORAGE_TYPE": "local",
            "STORAGE_PATH": str(data_dir / "storage"),
            "PORTS": str(port),
            "APP_BASE_URL": self.url,
        }
        self.process = subprocess.Popen(
            [binary],
            cwd=data_dir,
            env=env,
            stdout=open(log_path, "w"),
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        return self

    @classmethod
    def from_docker(cls, image: str, port: int, log_path: Path) -> "Traceway":
        """The published image. Data stays inside the container and goes with it."""
        if not shutil.which("docker"):
            raise SetupError(
                "docker is not installed. Pass --traceway-url or --traceway-bin instead"
            )
        self = cls(f"http://127.0.0.1:{port}", "docker")
        self.log_path = log_path
        name = f"traceway-eval-{secrets.token_hex(4)}"
        run(["docker", "pull", "--quiet", image], timeout=600)
        run(
            [
                "docker", "run", "--detach", "--rm", "--name", name,
                "--publish", f"127.0.0.1:{port}:80",
                "--env", f"JWT_SECRET={secrets.token_hex(24)}",
                "--env", f"APP_BASE_URL={self.url}",
                "--env", "SQLITE_CACHE_SIZE_MB=64",
                image,
            ],
            timeout=120,
        )  # fmt: skip
        self.container = name
        return self

    def wait_healthy(self, seconds: int = 180) -> None:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if self.process and self.process.poll() is not None:
                raise SetupError(
                    f"the Traceway backend exited with {self.process.returncode}. "
                    f"Its log: {self.log_path}"
                )
            try:
                with urllib.request.urlopen(f"{self.url}/health", timeout=3) as response:
                    if response.status == 200:
                        return
            except (urllib.error.URLError, OSError):
                pass
            time.sleep(1)
        raise SetupError(f"Traceway at {self.url} did not answer /health within {seconds}s")

    def stop(self) -> None:
        if self.container:
            logs = subprocess.run(
                ["docker", "logs", self.container], capture_output=True, text=True
            )
            if self.log_path:
                self.log_path.write_text(logs.stdout + logs.stderr)
            subprocess.run(["docker", "stop", "--time", "10", self.container], capture_output=True)
            self.container = None
        if self.process and self.process.poll() is None:
            try:
                os.killpg(self.process.pid, signal.SIGTERM)
                self.process.wait(timeout=15)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        self.process = None


def bootstrap_traceway(tw: Traceway, project_names: list[str], secrets_seen: list[str]) -> dict:
    """Create the owner, organization, projects and a read token.

    A self-hosted instance accepts one registration. On an instance that is
    already registered (--traceway-url), log in with EVAL_TRACEWAY_EMAIL and
    EVAL_TRACEWAY_PASSWORD instead.
    """
    email = os.environ.get("EVAL_TRACEWAY_EMAIL", "eval-owner@example.com")
    password = os.environ.get("EVAL_TRACEWAY_PASSWORD") or f"eval-{secrets.token_hex(12)}"
    secrets_seen.append(password)

    status, body = http_json(
        "POST",
        f"{tw.url}/api/register",
        body={
            "email": email,
            "name": "Eval Owner",
            "password": password,
            "organizationName": "SRE Agent Eval",
            "timezone": "UTC",
        },
    )
    if status == 409:
        if not os.environ.get("EVAL_TRACEWAY_PASSWORD"):
            raise SetupError(
                f"{tw.url} already has an owner. Set EVAL_TRACEWAY_EMAIL and "
                "EVAL_TRACEWAY_PASSWORD to an owner or admin of it, or point the eval at a "
                "fresh instance"
            )
        status, body = http_json(
            "POST", f"{tw.url}/api/login", body={"email": email, "password": password}
        )
    if status >= 300 or not body.get("token"):
        raise SetupError(f"cannot register or log in at {tw.url}: HTTP {status} {body}")
    jwt = body["token"]
    secrets_seen.append(jwt)
    organizations = body.get("organizations") or []
    if not organizations:
        raise SetupError(f"the account at {tw.url} has no organization: {body}")
    org_id = organizations[0]["id"]

    status, body = http_json(
        "POST",
        f"{tw.url}/api/projects/batch",
        token=jwt,
        body={
            "organizationId": org_id,
            "projects": [{"name": name, "framework": "opentelemetry"} for name in project_names],
        },
    )
    created = (body or {}).get("projects") or []
    if status >= 300 or len(created) != len(project_names):
        raise SetupError(f"cannot create projects at {tw.url}: HTTP {status} {body}")
    projects = {}
    for project in created:
        if not project.get("token"):
            raise SetupError(
                f"project '{project.get('name')}' came back without a token "
                f"({project.get('status')}). Use a fresh instance"
            )
        secrets_seen.append(project["token"])
        projects[project["name"]] = {"id": project["id"], "token": project["token"]}

    status, body = http_json(
        "POST",
        f"{tw.url}/api/personal-access-tokens",
        token=jwt,
        body={"name": f"sre-agent-eval-{secrets.token_hex(3)}", "scope": "read"},
    )
    if status >= 300 or not body.get("token"):
        raise SetupError(f"cannot create a read token at {tw.url}: HTTP {status} {body}")
    secrets_seen.append(body["token"])
    return {"jwt": jwt, "org_id": org_id, "projects": projects, "read_token": body["token"]}


# ------------------------------------------------------------------- tools


def find_traceway_cli(arg: str | None) -> str:
    wanted = arg or os.environ.get("EVAL_TRACEWAY_CLI") or "traceway"
    found = shutil.which(wanted)
    if not found:
        raise SetupError(
            f"the read-only Traceway CLI (`{wanted}`) was not found. Install it with\n"
            "  curl -fsSL https://cli.tracewayapp.com/install.sh | sh\n"
            "or pass --traceway-cli /path/to/traceway"
        )
    return str(Path(found).resolve())


def find_traceway_skill(arg: str | None, work: Path) -> Path:
    """The official Traceway investigation skill (the folder with SKILL.md)."""
    wanted = arg or os.environ.get("EVAL_TRACEWAY_SKILL")
    if wanted:
        if not (Path(wanted) / "SKILL.md").is_file():
            raise SetupError(f"no SKILL.md in --traceway-skill {wanted}")
        return Path(wanted).resolve()
    home = Path.home()
    for candidate in (".agents/skills/traceway", ".claude/skills/traceway", ".codex/skills/traceway"):
        if (home / candidate / "SKILL.md").is_file():
            return home / candidate
    # Same source as `npx skills add tracewayapp/skills --skill traceway`.
    checkout = work / "traceway-skills"
    run(["git", "clone", "--quiet", "--depth", "1", SKILLS_REPO, checkout], timeout=180)
    skill = checkout / "skills" / "traceway"
    if not (skill / "SKILL.md").is_file():
        raise SetupError(f"{SKILLS_REPO} has no skills/traceway/SKILL.md")
    return skill


def find_agent_binary(arg: str | None) -> str:
    wanted = arg or os.environ.get("EVAL_AGENT_BIN")
    if wanted:
        if not Path(wanted).is_file():
            raise SetupError(f"agent binary not found: {wanted}")
        return str(Path(wanted).resolve())
    step("Build traceway-sre-agent")
    env = dict(os.environ)
    env["PATH"] = f"{Path.home() / '.cargo/bin'}{os.pathsep}{env.get('PATH', '')}"
    done = subprocess.run(["cargo", "build", "--locked"], cwd=REPO_ROOT, env=env)
    if done.returncode != 0:
        raise SetupError("cargo build failed")
    target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    return str(target / "debug" / "traceway-sre-agent")


GH_STUB = r"""#!/bin/sh
# Stand-in for `gh` during an eval run. Nothing reaches a code host. It
# records every call, and keeps the body and arguments of the pull request
# or issue the agent wanted to open.
dir='{dir}'
printf '%s\n' "$*" >> "$dir/gh.log"
case "$1 $2" in
  "--version "*) echo "gh version 0.0.0 (eval stub)" ;;
  "auth status") exit 0 ;;
  "repo view") echo '{{"nameWithOwner":"eval/{repo}","url":"https://github.invalid/eval/{repo}","viewerPermission":"WRITE"}}' ;;
  "label create") exit 0 ;;
  "pr list"|"issue list") echo '[]' ;;
  "pr create")
    cat > "$dir/pr-body.md"
    printf '%s\n' "$@" > "$dir/pr-args.txt"
    echo "https://github.invalid/eval/{repo}/pull/1" ;;
  "issue create")
    cat > "$dir/issue-body.md"
    printf '%s\n' "$@" > "$dir/issue-args.txt"
    echo "https://github.invalid/eval/{repo}/issues/1" ;;
  *) echo "gh eval stub: unsupported call: $*" >&2; exit 1 ;;
esac
"""

# Wraps the real read-only CLI and logs every call. `traceway.binary` points
# here, so the daemon's own lookups and the coding tool's queries (through
# the per-job shim the daemon writes) both pass through it. A call is the
# coding tool's when the job folder is on PATH, which is how the daemon
# starts the tool. (Not CLAUDECODE: that is also set when a developer starts
# the eval from inside Claude Code.)
TRACEWAY_RECORDER = r"""#!/bin/sh
origin=daemon
case ":$PATH" in *':{agent_work}/'*) origin=agent ;; esac
'{real}' "$@"
code=$?
printf '%s\t%s\t%s\t%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$origin" "$code" "$*" >> '{log}'
exit $code
"""


def write_executable(path: Path, text: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o755)
    return path


# -------------------------------------------------------------------- case


def load_case(name: str) -> dict:
    case_dir = EVALS_DIR / "cases" / name
    spec = case_dir / "case.json"
    if not spec.is_file():
        known = sorted(p.parent.name for p in (EVALS_DIR / "cases").glob("*/case.json"))
        raise SetupError(f"unknown case '{name}'. Known cases: {', '.join(known) or 'none'}")
    case = json.loads(spec.read_text())
    case["dir"] = case_dir
    for required in ("fixture", "hidden"):
        if not (case_dir / required).is_dir():
            raise SetupError(f"case '{name}' has no {required}/ directory")
    return case


def prepare_case_env(case: dict, work: Path) -> dict:
    """Run the case's setup hook and return the environment its commands use."""
    case_env = work / "case-env"
    env = dict(os.environ)
    env.update({"EVAL_CASE_DIR": str(case["dir"]), "EVAL_CASE_ENV": str(case_env)})
    if case.get("setup"):
        case_env.mkdir(parents=True, exist_ok=True)
        run(case["setup"], cwd=case["dir"], env=env, timeout=900)
    env["PATH"] = f"{case_env / 'bin'}{os.pathsep}{env.get('PATH', '')}"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def validate_case(case: dict, env: dict, work: Path) -> list[str]:
    """Check the case itself, without Traceway and without a model.

    The fixture's tests must pass, the held-out test must fail on the fixture
    as shipped, pass with the reference fix, and the bug must be where the
    rubric says it is.
    """
    problems = []
    scratch = work / "validate"
    original = scratch / "original"
    shutil.copytree(case["dir"] / "fixture", original)
    hidden = scratch / "hidden"
    shutil.copytree(case["dir"] / "hidden", hidden)
    hidden_cmd = [part.replace("{hidden}", str(hidden)) for part in case["tests"]["hidden"]]

    bug = case.get("bug")
    if bug:
        lines = (original / bug["file"]).read_text().splitlines()
        actual = lines[bug["line"] - 1].strip() if len(lines) >= bug["line"] else ""
        if actual != bug["text"]:
            problems.append(
                f"{bug['file']}:{bug['line']} is `{actual}`, but case.json expects `{bug['text']}`"
            )

    if run(case["tests"]["fixture"], cwd=original, env=env, check=False).returncode != 0:
        problems.append("the fixture's own tests fail on the fixture as shipped")
    if run(hidden_cmd, cwd=original, env=env, check=False).returncode == 0:
        problems.append("the held-out test passes on the fixture as shipped, so it proves nothing")

    patch = case["dir"] / "reference.patch"
    if patch.is_file():
        fixed = scratch / "fixed"
        shutil.copytree(case["dir"] / "fixture", fixed)
        applied = run(["git", "apply", "--verbose", patch], cwd=fixed, check=False)
        if applied.returncode != 0:
            problems.append(f"reference.patch does not apply: {applied.stderr.strip()[-300:]}")
        else:
            if run(hidden_cmd, cwd=fixed, env=env, check=False).returncode != 0:
                problems.append("the held-out test fails even with reference.patch applied")
            if run(case["tests"]["fixture"], cwd=fixed, env=env, check=False).returncode != 0:
                problems.append("the fixture's tests fail with reference.patch applied")
    else:
        problems.append("the case has no reference.patch, so the held-out test is unproven")
    shutil.rmtree(scratch, ignore_errors=True)
    return problems + validate_rubric(case)


def validate_rubric(case: dict) -> list[str]:
    """The rubric must accept the case's good analyses and reject its bad ones."""
    problems = []
    examples = case.get("rubric_examples") or {}
    for index, text in enumerate(examples.get("pass", []), 1):
        missed = [r["id"] for r in grade.score_rubric(case, text) if not r["passed"]]
        if missed:
            problems.append(
                f"the rubric rejects rubric_examples.pass[{index}] (missing: {', '.join(missed)})"
            )
    for index, text in enumerate(examples.get("fail", []), 1):
        if all(r["passed"] for r in grade.score_rubric(case, text)):
            problems.append(f"the rubric accepts rubric_examples.fail[{index}], which it must reject")
    return problems


def make_fixture_repo(case: dict, work: Path) -> tuple[Path, Path]:
    """Copy the fixture into a fresh repo and push it to a local bare remote."""
    repo = work / "repos" / case["repo_name"]
    bare = work / "remotes" / f"{case['repo_name']}.git"
    branch = case.get("base_branch", "main")
    shutil.copytree(case["dir"] / "fixture", repo, ignore=shutil.ignore_patterns("__pycache__"))
    bare.parent.mkdir(parents=True, exist_ok=True)
    run(["git", "init", "--bare", "--quiet", "-b", branch, bare])
    for argv in (
        ["init", "--quiet", "-b", branch],
        ["config", "user.name", "Eval Fixture"],
        ["config", "user.email", "eval-fixture@example.com"],
        ["config", "commit.gpgsign", "false"],
        ["add", "-A"],
        ["commit", "--quiet", "-m", f"Import {case['repo_name']}"],
        ["remote", "add", "origin", str(bare)],
        ["push", "--quiet", "origin", branch],
    ):
        run(["git", *argv], cwd=repo)
    return repo, bare


# ---------------------------------------------------------------- telemetry


def cli_json(ctx: dict, *args: str, project: str | None = None, check: bool = True):
    """Call the real read-only CLI with the eval profile and return its JSON."""
    argv = [ctx["traceway_cli"], *args, "--profile", CLI_PROFILE, "-o", "json"]
    if project:
        argv += ["--project", project]
    done = run(argv, env=ctx["cli_env"], timeout=120, check=check)
    if done.returncode != 0:
        return None
    return json.loads(done.stdout or "null")


def drive_traffic(case: dict, ctx: dict, repo: Path) -> dict:
    """Start the fixture with OTLP export pointed at this run's project."""
    project = ctx["projects"][ctx["case_project"]]
    env = dict(ctx["case_env"])
    env.update(
        {
            "EVAL_REPO": str(repo),
            "OTEL_SERVICE_NAME": case.get("service_name", case["repo_name"]),
            "OTEL_EXPORTER_OTLP_ENDPOINT": f"{ctx['traceway_url']}/api/otel",
            "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_HEADERS": f"Authorization=Bearer {project['token']}",
            "OTEL_TRACES_EXPORTER": "otlp",
            "OTEL_LOGS_EXPORTER": "otlp",
            "OTEL_METRICS_EXPORTER": "none",
        }
    )
    done = subprocess.run(
        case["traffic"], cwd=case["dir"], env=env, capture_output=True, text=True, timeout=600
    )
    (ctx["out"] / "traffic.log").write_text(done.stderr)
    if done.returncode != 0:
        raise SetupError(f"the traffic script failed:\n{(done.stderr or done.stdout)[-1500:]}")
    try:
        return json.loads(done.stdout.strip().splitlines()[-1])
    except (json.JSONDecodeError, IndexError):
        return {}


def wait_for_issue(case: dict, ctx: dict, seconds: int = 90) -> dict:
    """Poll Traceway until the fixture's exception is there in full."""
    project_id = ctx["projects"][ctx["case_project"]]["id"]
    wanted = case["issue"]
    deadline = time.monotonic() + seconds
    seen = "no issue yet"
    while time.monotonic() < deadline:
        listing = cli_json(
            ctx, "exceptions", "list", "--since", "1h", "--page-size", "50", project=project_id
        )
        groups = [
            g
            for g in (listing or {}).get("data", [])
            if all(text in g.get("stackTrace", "") for text in wanted["stack_contains"])
        ]
        if groups:
            group = groups[0]
            seen = f"issue {group['exceptionHash']} with {group.get('count')} occurrence(s)"
            if group.get("count", 0) >= wanted.get("min_occurrences", 1):
                break
        time.sleep(2)
    else:
        raise SetupError(
            f"Traceway never showed the expected issue ({wanted['stack_contains']}, at least "
            f"{wanted.get('min_occurrences', 1)} occurrences). Last state: {seen}"
        )

    issue_hash = group["exceptionHash"]
    detail = cli_json(ctx, "exceptions", "show", issue_hash, "--page-size", "100", project=project_id)
    occurrences = [
        {
            "id": o.get("id"),
            "traceId": o.get("traceId"),
            "spanId": o.get("spanId"),
            "recordedAt": o.get("recordedAt"),
            "attributes": o.get("attributes") or {},
        }
        for o in detail.get("occurrences", [])
    ]
    telemetry = {
        "issue_hash": issue_hash,
        "occurrences_total": detail.get("group", {}).get("count"),
        "first_seen": detail.get("group", {}).get("firstSeen"),
        "last_seen": detail.get("group", {}).get("lastSeen"),
        "stack_trace": detail.get("group", {}).get("stackTrace", ""),
        "related_entity": detail.get("relatedEntity"),
        "occurrences": occurrences,
    }

    # The issue alone is not enough for a real investigation: the request's
    # logs and the endpoint must be queryable too.
    endpoints = cli_json(ctx, "endpoints", "list", "--since", "1h", project=project_id)
    telemetry["endpoints"] = [e.get("endpoint") for e in (endpoints or {}).get("data", [])]
    if wanted.get("endpoint") and wanted["endpoint"] not in telemetry["endpoints"]:
        raise SetupError(
            f"endpoint `{wanted['endpoint']}` is missing in Traceway. Found: {telemetry['endpoints']}"
        )
    trace_id = occurrences[0]["traceId"] if occurrences else ""
    logs = cli_json(ctx, "logs", "query", "--since", "1h", "--trace-id", trace_id, project=project_id)
    telemetry["logs_for_first_trace"] = len((logs or {}).get("data", []))
    if not trace_id or telemetry["logs_for_first_trace"] == 0:
        raise SetupError("the failing request has no trace-linked logs in Traceway")
    return telemetry


# ------------------------------------------------------------------- agent


def agent_config(case: dict, ctx: dict, args: argparse.Namespace, repo: Path) -> str:
    allowed = json.dumps(case.get("allowed_commands", []))
    extra_args = json.dumps(["--verbose", *args.agent_extra_arg])
    config = f"""# Written by evals/run.py for one eval run.
agent:
  tool: {args.tool}
  model: {json.dumps(args.model)}
  effort: {json.dumps(args.effort)}
  timeout_minutes: {args.timeout_minutes}
  max_budget_usd: {args.max_budget_usd}
  # The product default. The eval measures what restricted mode lets the tool do.
  permission_mode: restricted
  # --verbose makes Claude Code print every message, so the saved log is the
  # full transcript. It changes nothing about how the tool works.
  extra_args: {extra_args}
traceway:
  server_url: {json.dumps(ctx["traceway_url"])}
  profile: {CLI_PROFILE}
  # A manual trigger has no page, and traceway-write is not installed.
  acknowledge: never
  skills_dir: {json.dumps(str(ctx["traceway_skill"]))}
  binary: {json.dumps(str(ctx["traceway_recorder"]))}
forge:
  binary: {json.dumps(str(ctx["gh_stub"]))}
  # Paste the evidence into the body, so the grader can check what it cites.
  # Nothing is published: `gh` is the stub.
  evidence: inline
projects:
  - traceway_project: {json.dumps(ctx["case_project"])}
    repos:
      - path: {json.dumps(str(repo))}
        base_branch: {json.dumps(case.get("base_branch", "main"))}
        allowed_commands: {allowed}
runtime:
  work_dir: {json.dumps(str(ctx["agent_work"]))}
  state_file: {json.dumps(str(ctx["agent_state"]))}
  log_dir: {json.dumps(str(ctx["out"] / "agent-logs"))}
  max_attempts_per_issue: 1
"""
    return config + agent_telemetry_config(ctx, args)


def agent_telemetry_config(ctx: dict, args: argparse.Namespace) -> str:
    """The agent's own OpenTelemetry export: the same Traceway instance, the
    second project. `capture_content` stays at its default (on), which is
    what a production setup gets."""
    if not args.agent_telemetry:
        return ""
    return f"""telemetry:
  url: {json.dumps(ctx["traceway_url"])}
  token: {json.dumps(ctx["agent_telemetry_token"])}
  environment: eval
"""


def collect_agent_telemetry(ctx: dict, issue_hash: str, seconds: int = 45) -> dict:
    """Read back what the agent exported about itself: its jobs (Traceway
    Tasks), its model calls (AI Traces) and its conversations.

    The read CLI can show one task or AI trace but cannot list them, so this
    asks the same API the dashboard uses, with this run's read token. The
    agent flushes before it exits, so the data is normally there at once.
    The loop only covers a slow ingest: it ends when the job and its model
    calls are there and two reads in a row agree.
    """
    project_id = ctx["agent_telemetry_project_id"]

    def read() -> dict:
        now = dt.datetime.now(dt.timezone.utc)
        window = {
            "fromDate": (now - dt.timedelta(hours=2)).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "toDate": (now + dt.timedelta(minutes=5)).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "pagination": {"page": 1, "pageSize": 100},
        }
        errors: list[str] = []

        def rows(path: str, **query: str) -> list:
            query = urllib.parse.urlencode({"projectId": project_id, **query})
            status, body = http_json(
                "POST", f"{ctx['traceway_url']}/api/{path}?{query}", ctx["read_token"], window
            )
            if status != 200 or not isinstance(body, dict):
                errors.append(f"POST /api/{path}: HTTP {status} {str(body)[:200]}")
                return []
            return body.get("data") or []

        groups = rows("ai-traces/grouped")
        return {
            "project_id": project_id,
            "issue_hash": issue_hash,
            "tasks": rows("tasks"),
            "ai_trace_groups": groups,
            "ai_traces": [
                trace
                for group in groups
                for trace in rows("ai-traces/trace", traceName=group.get("traceName", ""))
            ],
            "conversations": rows("ai-conversations/grouped"),
            "errors": errors,
        }

    def size(snapshot: dict) -> tuple:
        return tuple(len(snapshot[k]) for k in ("tasks", "ai_traces", "conversations"))

    deadline = time.monotonic() + seconds
    before = read()
    while time.monotonic() < deadline:
        time.sleep(2)
        after = read()
        settled = all(size(after)) and size(after) == size(before)
        before = after
        if settled:
            break
    return before


def run_agent(ctx: dict, argv: list[str], log_name: str, timeout: int) -> int:
    """Run the agent binary, show its log live and keep a copy."""
    log_path = ctx["out"] / log_name
    with open(log_path, "w") as log:
        process = subprocess.Popen(
            [ctx["agent_bin"], "--config", str(ctx["agent_config"]), *argv],
            cwd=ctx["work"],
            env=ctx["agent_env"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        ctx["children"].append(process)
        timed_out = threading.Event()

        def stop() -> None:
            timed_out.set()
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass

        watchdog = threading.Timer(timeout, stop)
        watchdog.start()
        try:
            for line in process.stdout:
                log.write(line)
                print(f"         | {line.rstrip()}", flush=True)
            code = process.wait()
        finally:
            watchdog.cancel()
        if timed_out.is_set():
            log.write(f"\n[eval] stopped after {timeout}s\n")
            return 124
        return code


# ----------------------------------------------------------------- regrade


def regrade(folders: list[str]) -> int:
    """Grade saved results folders again with the case and grader as they are now."""
    lines, all_passed = [], True
    for folder in folders:
        out = Path(folder).resolve()
        missing = [n for n in ("run.json", "telemetry.json", "scorecard.json") if not (out / n).is_file()]
        if missing:
            raise SetupError(f"{out} is not the results folder of a graded run: no {', '.join(missing)}")
        before = json.loads((out / "scorecard.json").read_text())
        case = load_case(json.loads((out / "run.json").read_text())["case"])
        run_meta, result = grade.regrade(case, out)
        print(grade.render_scorecard(case, run_meta, result))
        all_passed = all_passed and result["passed"]
        lines.append(f"{out.name}: {grade.verdict(result)}, was {grade.verdict(before)}")
    print("Regraded with the current case and grader. Checks that need the live run "
          f"({', '.join(grade.LIVE_ONLY_CHECKS)}) keep their saved result.")
    print("\n".join(lines))
    return EXIT_PASS if all_passed else EXIT_FAIL


# -------------------------------------------------------------------- main


def redact(out: Path, secrets_seen: list[str]) -> None:
    """Remove this run's tokens from everything that may be uploaded."""
    needles = sorted({s for s in secrets_seen if s and len(s) >= 8}, key=len, reverse=True)
    for path in out.rglob("*"):
        if not path.is_file() or path.stat().st_size > 50_000_000:
            continue
        try:
            text = path.read_text()
        except (UnicodeDecodeError, OSError):
            continue
        cleaned = text
        for needle in needles:
            cleaned = cleaned.replace(needle, "[REDACTED]")
        if cleaned != text:
            path.write_text(cleaned)


def parse_args() -> argparse.Namespace:
    env = os.environ.get
    parser = argparse.ArgumentParser(
        description="Run one end-to-end eval of traceway-sre-agent.",
        epilog="Every option can also be set with the environment variable in brackets.",
    )
    parser.add_argument("--case", default=env("EVAL_CASE", "base"), help="case under evals/cases [EVAL_CASE]")
    parser.add_argument("--out", default=env("EVAL_OUT"), help="results folder, default evals/results/<case>-<time> [EVAL_OUT]")
    parser.add_argument("--work", default=env("EVAL_WORK"), help="scratch folder, default a temp dir [EVAL_WORK]")
    parser.add_argument("--keep-work", action="store_true", help="do not delete the scratch folder")

    tw = parser.add_argument_group("Traceway instance (default: the published Docker image)")
    tw.add_argument("--traceway-url", default=env("EVAL_TRACEWAY_URL"), help="use an instance that is already running [EVAL_TRACEWAY_URL]")
    tw.add_argument("--traceway-bin", default=env("EVAL_TRACEWAY_BIN"), help="start this backend binary in SQLite mode [EVAL_TRACEWAY_BIN]")
    tw.add_argument("--traceway-image", default=env("EVAL_TRACEWAY_IMAGE", DEFAULT_IMAGE), help=f"Docker image, default {DEFAULT_IMAGE} [EVAL_TRACEWAY_IMAGE]")
    tw.add_argument("--traceway-port", type=int, default=int(env("EVAL_TRACEWAY_PORT", "0")), help="port for a started instance, default a free one [EVAL_TRACEWAY_PORT]")
    tw.add_argument("--traceway-cli", default=None, help="read-only traceway CLI, default `traceway` on PATH [EVAL_TRACEWAY_CLI]")
    tw.add_argument("--traceway-skill", default=None, help="folder of the Traceway skill, default installed or cloned [EVAL_TRACEWAY_SKILL]")

    agent = parser.add_argument_group("Agent")
    agent.add_argument("--agent-bin", default=None, help="traceway-sre-agent binary, default `cargo build` [EVAL_AGENT_BIN]")
    agent.add_argument("--tool", default=env("EVAL_TOOL", "claude-code"), choices=["claude-code", "codex"], help="[EVAL_TOOL]")
    agent.add_argument("--model", default=env("EVAL_MODEL") or DEFAULT_MODEL, help=f"default {DEFAULT_MODEL} [EVAL_MODEL]")
    agent.add_argument("--effort", default=env("EVAL_EFFORT") or DEFAULT_EFFORT, help=f"default {DEFAULT_EFFORT} [EVAL_EFFORT]")
    agent.add_argument("--max-budget-usd", type=float, default=float(env("EVAL_MAX_BUDGET_USD") or 3), help="agent.max_budget_usd, default 3 [EVAL_MAX_BUDGET_USD]")
    agent.add_argument("--timeout-minutes", type=int, default=int(env("EVAL_TIMEOUT_MINUTES") or 20), help="agent.timeout_minutes, default 20 [EVAL_TIMEOUT_MINUTES]")
    agent.add_argument("--agent-extra-arg", action="append", default=[], help="extra argument for the coding tool, repeatable")
    agent.add_argument("--agent-telemetry", action=argparse.BooleanOptionalAction, default=env("EVAL_AGENT_TELEMETRY", "1") != "0", help="point the agent's own telemetry at the run's Traceway instance and grade that it arrives, default on [EVAL_AGENT_TELEMETRY=0 turns it off]")

    mode = parser.add_argument_group("Mode")
    mode.add_argument("--validate", action="store_true", help="only check the case itself: no Traceway, no model, free")
    mode.add_argument("--regrade", nargs="+", metavar="DIR", help="grade saved results folders again with the current case and grader: no Traceway, no model, free. Prints the scorecards and changes nothing")
    mode.add_argument("--dry-run", action="store_true", help="everything except the coding tool: Traceway, telemetry, agent --check --offline and trigger --dry-run. Free")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.regrade:
        try:
            return regrade(args.regrade)
        except SetupError as error:
            print(f"\nSETUP ERROR (nothing was graded): {error}", file=sys.stderr, flush=True)
            return EXIT_SETUP
    try:
        case = load_case(args.case)
    except SetupError as error:
        print(f"\nSETUP ERROR (nothing was graded): {error}", file=sys.stderr, flush=True)
        return EXIT_SETUP
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%d-%H%M%S")
    out = Path(args.out).resolve() if args.out else EVALS_DIR / "results" / f"{case['name']}-{stamp}"
    out.mkdir(parents=True, exist_ok=True)
    # A scratch folder the caller named is theirs: it is never deleted.
    own_work = not args.work
    work = (Path(args.work) if args.work else Path(tempfile.mkdtemp(prefix="sre-eval-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(EXIT_SETUP))

    secrets_seen: list[str] = []
    ctx: dict = {"out": out, "work": work, "children": []}
    traceway: Traceway | None = None
    started = time.monotonic()
    print(f"case: {case['name']} ({case['title']})\nresults: {out}\nscratch: {work}", flush=True)

    try:
        step("Prepare the case runtime and validate the case")
        case_env = prepare_case_env(case, work)
        problems = validate_case(case, case_env, work)
        if problems:
            raise SetupError("the case is broken:\n- " + "\n- ".join(problems))
        note(
            "fixture tests pass, the held-out test fails as shipped and passes with "
            "reference.patch, the rubric accepts and rejects its examples"
        )
        if args.validate:
            print(f"\ncase '{case['name']}' is valid.")
            return EXIT_PASS

        step("Locate tools")
        ctx["traceway_cli"] = find_traceway_cli(args.traceway_cli)
        ctx["traceway_skill"] = find_traceway_skill(args.traceway_skill, work)
        ctx["agent_bin"] = find_agent_binary(args.agent_bin)
        cli_version = run([ctx["traceway_cli"], "version", "-o", "json"]).stdout.strip()
        try:
            cli_version = json.loads(cli_version).get("version", cli_version)
        except (json.JSONDecodeError, AttributeError):
            pass
        note(f"traceway CLI: {ctx['traceway_cli']} {cli_version}")
        note(f"Traceway skill: {ctx['traceway_skill']}")
        note(f"agent: {ctx['agent_bin']}")

        step("Start Traceway")
        if args.traceway_url:
            traceway = Traceway.external(args.traceway_url)
        else:
            port = args.traceway_port or free_port()
            if port_in_use(port):
                raise SetupError(f"port {port} is already in use. Pick another --traceway-port")
            log_path = out / "traceway-server.log"
            if args.traceway_bin:
                traceway = Traceway.from_binary(args.traceway_bin, port, work / "traceway", log_path)
            else:
                traceway = Traceway.from_docker(args.traceway_image, port, log_path)
        traceway.wait_healthy()
        note(f"{traceway.mode} instance at {traceway.url}")

        step("Bootstrap Traceway: owner, organization, projects, read token, CLI profile")
        # An instance that was already there may hold projects of earlier
        # runs, so give this run's projects their own names.
        suffix = f"-{stamp}" if traceway.mode == "external" else ""
        case_project = case["traceway_project"] + suffix
        telemetry_project = AGENT_TELEMETRY_PROJECT + suffix
        boot = bootstrap_traceway(traceway, [case_project, telemetry_project], secrets_seen)
        ctx.update(
            traceway_url=traceway.url,
            projects=boot["projects"],
            case_project=case_project,
            case_env=case_env,
            # The second project, for the agent's own telemetry.
            agent_telemetry_token=boot["projects"][telemetry_project]["token"],
            agent_telemetry_project_id=boot["projects"][telemetry_project]["id"],
            read_token=boot["read_token"],
        )
        # The CLI keeps its profile and token under XDG dirs. Point them into
        # the scratch folder so the developer's own profiles are never touched.
        xdg = {
            "XDG_CONFIG_HOME": str(work / "xdg" / "config"),
            "XDG_STATE_HOME": str(work / "xdg" / "state"),
        }
        for folder in xdg.values():
            Path(folder).mkdir(parents=True, exist_ok=True)
        ctx["cli_env"] = {**os.environ, **xdg}
        run(
            [ctx["traceway_cli"], "login", "--url", traceway.url, "--profile", CLI_PROFILE, "--token-stdin"],
            env=ctx["cli_env"],
            stdin=boot["read_token"] + "\n",
        )
        visible = cli_json(ctx, "projects", "list")
        note(f"profile '{CLI_PROFILE}' sees: {', '.join(p['name'] for p in visible)}")

        step("Create the fixture repo with a local bare remote")
        repo, bare = make_fixture_repo(case, work)
        note(f"{repo} -> {bare}")

        step("Run the fixture service and drive traffic")
        traffic = drive_traffic(case, ctx, repo)
        note(f"sent: {json.dumps(traffic.get('requests', {}))}")

        step("Wait for the issue, its logs and its endpoint in Traceway")
        telemetry = wait_for_issue(case, ctx)
        (out / "telemetry.json").write_text(json.dumps(telemetry, indent=2))
        issue_hash = telemetry["issue_hash"]
        note(
            f"issue {issue_hash}: {telemetry['occurrences_total']} occurrences, "
            f"{telemetry['logs_for_first_trace']} log lines on the first trace, "
            f"endpoints {telemetry['endpoints']}"
        )

        step("Configure the agent")
        gh_dir = out / "gh"
        gh_dir.mkdir(exist_ok=True)
        ctx["agent_work"] = work / "agent" / "work"
        ctx["agent_state"] = work / "agent" / "state.json"
        ctx["gh_stub"] = write_executable(
            work / "stubs" / "gh", GH_STUB.format(dir=gh_dir, repo=case["repo_name"])
        )
        calls_log = out / "traceway-calls.tsv"
        calls_log.touch()
        ctx["traceway_recorder"] = write_executable(
            work / "stubs" / "traceway",
            TRACEWAY_RECORDER.format(
                real=ctx["traceway_cli"], log=calls_log, agent_work=ctx["agent_work"]
            ),
        )
        ctx["agent_config"] = work / "agent" / "config.yaml"
        ctx["agent_config"].parent.mkdir(parents=True, exist_ok=True)
        # It holds the telemetry token, and `--check` warns when others can read it.
        ctx["agent_config"].touch(mode=0o600)
        ctx["agent_config"].write_text(agent_config(case, ctx, args, repo))
        (out / "agent-config.yaml").write_text(ctx["agent_config"].read_text())
        # The agent gets the case runtime on PATH (so the coding tool can run
        # the fixture's tests) and the isolated CLI profile.
        ctx["agent_env"] = {**case_env, **xdg}

        step("agent --check" + (" --offline" if args.dry_run else ""))
        check_args = ["--check"] + (["--offline"] if args.dry_run else [])
        if run_agent(ctx, check_args, "agent-check.txt", timeout=300) != 0:
            raise SetupError(f"`traceway-sre-agent --check` failed. See {out / 'agent-check.txt'}")

        run_meta = {
            "case": case["name"],
            "tool": args.tool,
            "model": args.model,
            "effort": args.effort,
            "max_budget_usd": args.max_budget_usd,
            "timeout_minutes": args.timeout_minutes,
            "traceway_mode": traceway.mode,
            "traceway_cli": cli_version,
            "issue_hash": issue_hash,
            "dry_run": args.dry_run,
            "agent_telemetry": args.agent_telemetry,
            "started_at": stamp,
        }

        if args.dry_run:
            step("agent trigger --dry-run (no coding tool, nothing published)")
            code = run_agent(
                ctx,
                ["trigger", "--project", case_project, "--issue", issue_hash, "--dry-run"],
                "agent-dry-run.txt",
                timeout=300,
            )
            preview = (out / "agent-dry-run.txt").read_text()
            if code != 0 or issue_hash not in preview or "How Traceway detected it" not in preview:
                raise SetupError(f"the dry run failed. See {out / 'agent-dry-run.txt'}")
            if args.agent_telemetry:
                # No coding tool ran, so there are no model calls to find.
                # This only proves that the read-back works on this Traceway.
                own = collect_agent_telemetry(ctx, issue_hash, seconds=0)
                (out / "agent-telemetry.json").write_text(json.dumps(own, indent=2))
                if own["errors"]:
                    raise SetupError(
                        "cannot read the agent's own telemetry back:\n" + "\n".join(own["errors"])
                    )
            (out / "run.json").write_text(json.dumps(run_meta, indent=2))
            print(
                "\nDry run passed: Traceway, telemetry, the CLI profile, the skill and the agent "
                "setup all work. The coding tool was not started, so nothing was graded."
            )
            return EXIT_PASS

        step(f"Run the agent: trigger --project {case_project} --issue {issue_hash}")
        agent_started = time.monotonic()
        exit_code = run_agent(
            ctx,
            ["trigger", "--project", case_project, "--issue", issue_hash],
            "agent-daemon.log",
            timeout=args.timeout_minutes * 60 + 300,
        )
        run_meta["agent_exit_code"] = exit_code
        run_meta["agent_seconds"] = round(time.monotonic() - agent_started, 1)
        if ctx["agent_state"].is_file():
            shutil.copy(ctx["agent_state"], out / "agent-state.json")

        if args.agent_telemetry:
            step("Read the agent's own telemetry back from Traceway")
            own = collect_agent_telemetry(ctx, issue_hash)
            (out / "agent-telemetry.json").write_text(json.dumps(own, indent=2))
            note(
                f"{len(own['tasks'])} task(s), {len(own['ai_traces'])} AI trace(s), "
                f"{len(own['conversations'])} conversation(s) in project '{telemetry_project}'"
            )
            for error in own["errors"]:
                note(error)

        step("Grade")
        result = grade.grade(
            case=case,
            out=out,
            bare=bare,
            work=work,
            env=case_env,
            run_meta=run_meta,
            telemetry=telemetry,
            agent_work=ctx["agent_work"],
        )
        run_meta["total_seconds"] = round(time.monotonic() - started, 1)
        (out / "run.json").write_text(json.dumps(run_meta, indent=2))
        scorecard = grade.render_scorecard(case, run_meta, result)
        (out / "scorecard.md").write_text(scorecard)
        (out / "scorecard.json").write_text(json.dumps(result, indent=2))
        print("\n" + scorecard)
        return EXIT_PASS if result["passed"] else EXIT_FAIL

    except SetupError as error:
        print(f"\nSETUP ERROR (nothing was graded): {error}", file=sys.stderr, flush=True)
        (out / "setup-error.txt").write_text(str(error) + "\n")
        return EXIT_SETUP
    finally:
        for child in ctx["children"]:
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
        if traceway:
            traceway.stop()
        redact(out, secrets_seen)
        if own_work and not args.keep_work:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"scratch folder kept (it holds this run's Traceway tokens): {work}")
        print(f"results: {out}")


if __name__ == "__main__":
    sys.exit(main())
