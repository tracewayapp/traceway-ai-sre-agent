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

It watches your [Traceway](https://tracewayapp.com) server. When an on-call page or an alert comes
in, it starts Claude Code or Codex on your machine, finds the root cause, fixes the code, proves the
fix with your tests, and opens a pull request that explains what happened. Then it acknowledges the
page, so nobody is woken up for a problem that already has a fix waiting.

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

1. **Poll.** Every 30 seconds it asks Traceway for new on-call pages and alerts.
2. **Investigate.** Claude Code or Codex reads the stack traces, logs and traces in Traceway until
   it knows the root cause.
3. **Fix.** It changes the code in a fresh git worktree, so your own checkout is never touched, and
   runs your tests to prove the fix.
4. **Commit.** The agent commits, pushes a branch and opens a pull request with the root cause
   analysis, the evidence and the fix.
5. **Acknowledge.** It acknowledges the page, removes the worktree, and goes back to polling.

Not every problem can be fixed in code. When the cause is somewhere else, such as infrastructure or
a dependency, the agent opens an issue that explains why, and leaves the page open so it reaches a
person.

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
| `traceway` | Reading from Traceway | `curl -fsSL https://cli.tracewayapp.com/install.sh \| sh`<br>`traceway login --url https://cloud.tracewayapp.com --profile sre` |
| `traceway-write` | Acknowledging pages | `curl -fsSL https://cli.tracewayapp.com/install.sh \| sh -s -- --write`<br>`traceway-write login --url https://cloud.tracewayapp.com --profile sre` |
| `claude` or `codex` | Finding and fixing the problem | Whichever you prefer, already logged in. |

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
  tool: claude-code          # or codex
  model: opus
  effort: high

traceway:
  server_url: https://cloud.tracewayapp.com
  profile: sre               # the profile you logged `traceway` in with
  write_profile: sre         # the profile you logged `traceway-write` in with

projects:
  - traceway_project: My Backend          # project name or id in Traceway
    repos:
      - path: ~/code/my-backend           # local checkout of its code
        allowed_commands: ["go test ./..."]   # what the agent may run to prove a fix
```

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

Run `service install` again after you update the agent or move the config file. To update, run the
[install](#install) command again.

`traceway-sre-agent help` lists every command.

## License

MIT. See [LICENSE](LICENSE).
