# harness — user guide

Terminal-first agentic coding harness for remote Ollama endpoints (Planner / Manager / Coder), Debian 12 and Debian 13, single static-ish binary.

- [Install](#install)
- [Quick start](#quick-start)
- [Setup and `~/.harness` layout](#setup-and-harness-layout)
- [Configuration and `.env`](#configuration-and-env)
- [Endpoint profiles and model clients](#endpoint-profiles-and-model-clients)
- [Roles and instructions](#roles-and-instructions)
- [Permissions](#permissions)
- [Sessions](#sessions)
- [Skills](#skills)
- [MCP servers](#mcp-servers)
- [Task workspaces, promotion, recovery](#task-workspaces-promotion-recovery)
- [Interactive commands and modes](#interactive-commands-and-modes) (including the [full-screen TUI](#full-screen-tui))
- [Verification checks (`harness.toml`)](#verification-checks-harness-toml)
- [Activity view and `--json` events](#activity-view-and---json-events)
- [Known limitations](#known-limitations)
- [Troubleshooting](#troubleshooting)

## Install

### One-step build from source (recommended)

```sh
curl -fsSL https://raw.githubusercontent.com/iPwntUNetwork/harness/main/scripts/install-from-source.sh | bash
# pin a release tag or a branch:
curl -fsSL https://raw.githubusercontent.com/iPwntUNetwork/harness/main/scripts/install-from-source.sh \
  | bash -s -- --version v0.1.1
```

`scripts/install-from-source.sh` checks prerequisites (`git`, `curl`, `python3`, a C compiler) and installs any missing ones with `apt-get` (`--skip-deps` to disable), installs Rust via rustup when `cargo` is absent (needs ≥ 1.63), clones the repository into a temp dir, runs `cargo build --release` and installs the binary to `~/.local/bin`. Options: `--version TAG` (default: latest GitHub release), `--branch NAME`, `--bindir DIR`, `--repo URL`, `--src-dir DIR`, `--keep-src`. Always run it from a trusted checkout/URL; it never touches `~/.harness`.

### From a release artifact

```sh
# Download + verify checksum + install to ~/.local/bin (needs curl):
HARNESS_RELEASE=v0.1.1 scripts/install.sh
# or from a tarball you already have:
scripts/install.sh --from-tarball dist/harness-v0.1.1-x86_64-unknown-linux-gnu.tar.gz
# or from a local build:
scripts/install.sh --binary target/release/harness
```

`--bindir DIR` (or `HARNESS_BINDIR`) overrides the install directory. The installer never touches `~/.harness`; `harness init` creates it.

### Build from source

```sh
cargo build --release          # -> target/release/harness (zero external crates, std only)
cargo test                     # 261 tests; needs python3 + curl + git
scripts/build-release.sh       # -> dist/harness-v<ver>-x86_64-unknown-linux-gnu.tar.gz (+ .sha256)
```

Requirements: Linux x86_64, **glibc ≥ 2.34** (Debian 12 ships 2.36, Debian 13 ships 2.41), and the system **`curl`** binary (all model requests shell out to curl; API keys pass through a `0600` temp config file, never argv). `python3` is optional (only for MCP stdio servers written in Python). The build is reproducible offline: `cargo` only needs `rustc`.

**Debian compatibility:** the release artifact is built on Debian 12 (glibc 2.36); the binary's highest referenced symbol is `GLIBC_2.34`, so it runs unmodified on Debian 12 and Debian 13. CI (`.github/workflows/release.yml`) builds, tests, checks `objdump -T … | grep GLIBC_` and runs an installed smoke test on Ubuntu 24.04 (glibc 2.39); `scripts/build-release.sh` prints the required glibc versions.

> Development sandbox note: `scripts/bootstrap-rust.sh` installs a Rust toolchain from the npm registry when `static.rust-lang.org` is unreachable (see the README). On a normal Debian machine use `rustup` or the distro `rustc`/`cargo` (MSRV 1.63).

## Quick start

```sh
cd ~/my-project
harness init                  # create ~/.harness (config.toml, .env, profiles, sessions…)
$EDITOR ~/.harness/config.toml   # set base_url + model for planner/manager/coder
harness                       # open the session (TTY) — full-screen TUI
```

On an interactive terminal `harness` opens a **full-screen chat TUI**: a header (version, session, mode, project root), a scrollable transcript of the activity stream (streamed assistant text, tool calls/results, delegations, checks, promotions), an input line with editing and history, a status line, and an approval modal. `--tui` forces it; `--repl` keeps the plain line-oriented loop (and is what piped/scripted input uses).

In the TUI (or `--repl` line mode) the same commands apply:

```text
/status
/goal add a greeting.txt file and a test that checks it
/grind 30m
/plan break this refactor into steps
/quit
```

Non-interactive equivalents:

```sh
harness run manager "add a greeting.txt file" --task greet --yes
harness run coder "fix the failing test" --task fix --yes --json
harness run planner "plan the refactor" --yes
harness chat coder "say pong"          # raw model call (diagnostics)
```

## Setup and `~/.harness` layout

```
~/.harness/
  config.toml              global configuration (TOML; ${VAR} expansion)
  .env                     secrets, must be 0600 (owner-only)
  profiles/AGENTS.md       shared rules (every role)
  profiles/PLANNER.md      Planner role profile
  profiles/MANAGER.md      Manager role profile
  profiles/CODER.md        Coder role profile
  Skills/<name>/SKILL.md   markdown instruction packs
  mcp/servers.json         MCP server definitions
  sessions/<n>/meta.json   session metadata + resume context
  sessions/<n>/events.jsonl  append-only activity/audit log
  sessions/<n>/approvals.json  session-local `A` approvals
  workspaces/<session>/<task>/  isolated task workspaces (repo/ or copy, baseline.json, backup/)
  locks/<hash>.lock        project lock files
  logs/                    optional log output
```

Override the root with `HARNESS_HOME=/some/dir`. `harness init` is idempotent; files are created `0600`, directories `0700`.

## Configuration and `.env`

`config.toml` written by `harness init` (the defaults only — no agent or check entries are seeded):

```toml
[general]
protocol = "native"            # default for agents that omit it: native | openai
default_mode = "ask"           # ask | auto | non-destructive (new sessions)
request_timeout_seconds = 600  # fallback per-request timeout

[permissions]
allow_workspace_writes = true  # non-destructive: auto-allow task-workspace edits (false → ask)
allow_configured_checks = true # non-destructive: auto-allow harness.toml checks (false → ask)
allow_readonly_shell = true    # non-destructive: auto-allow read-only shell (false → ask)
auto_promote = true            # Auto approval mode applies verified changes automatically
destructive_git_policy = "deny"  # deny (default) | ask

[limits]
max_repair_cycles = 3          # Manager → Coder repair attempts after the first
max_goal_minutes = 120         # /goal soft cap; 0 = unlimited
max_grind_seconds = 86400      # /grind ceiling (24 h)
non_git_max_bytes = 2147483648 # 2 GB non-Git copy cap
non_git_max_files = 50000
```

Add one `[agents.<role>]` block per role you want to enable (`planner`, `manager`, `coder`). Every key is optional except `base_url` and `model` for an enabled agent:

```toml
[agents.planner]
base_url = "http://localhost:11434"
protocol = "native"
model = "qwen3:30b"
temperature = 0.4
context_limit = 16384
max_output_tokens = 4096       # optional
request_timeout_seconds = 600  # optional
api_key = "${HARNESS_API_KEY}" # optional; expanded from env / .env
tool_allowlist = ["read", "grep", "glob", "write_plan"]
enabled = true                 # default: true when base_url + model are set

[agents.manager]
base_url = "http://localhost:11434"
protocol = "native"
model = "qwen3:30b"
temperature = 0.3
context_limit = 16384

[agents.coder]
base_url = "http://localhost:11434"
protocol = "native"
model = "qwen3-coder:30b"
temperature = 0.2
context_limit = 32768
```

`harness config check` validates the file and prints a redacted summary. Unknown keys produce warnings (not errors). `${VAR}` / `${VAR:-default}` in any string value expands from the process environment and `~/.harness/.env`.

`.env` (must be mode `0600`; a group/other-readable `.env` is refused with a `chmod 600` hint):

```
HARNESS_API_KEY=...
```

Values whose names look secret (`*_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, …) and every configured `api_key` are registered in the redactor: they are replaced with `[REDACTED]` in stdout/stderr, logs, session `meta.json`, `events.jsonl` and `approvals.json`. `Bearer <token>` strings are scrubbed even if unregistered. `.env` is git-ignored; never commit it.

## Endpoint profiles and model clients

Each role has its own `base_url`, `protocol`, `model`, `temperature`, `context_limit`, `max_output_tokens`, `request_timeout_seconds`, `api_key`, `tool_allowlist`, `enabled` — roles can point at different endpoints or models.

| | native `/api/chat` | openai `/v1/chat/completions` |
|---|---|---|
| Streaming | NDJSON lines, terminal `done:true` | SSE `data: …`, `data: [DONE]` (`stream_options.include_usage` handled) |
| Tool-call arguments | JSON object | JSON string (re-assembled and parsed to an object) |
| Tool result message | `tool_name` | `tool_call_id` |
| Private reasoning | `message.thinking` | `delta/message.reasoning` |
| Context window | `options.num_ctx` honoured | ignored (warning at config load; advisory) |
| Output cap | `options.num_predict` | `max_tokens` |

- **Thinking is stripped.** Private reasoning text never reaches the UI, logs or session files; only `[role thinking…]` and `thought_chars` counts appear.
- **Error mapping:** 404 → `ModelNotFound` (fail fast); 400 “does not support tools” → `ToolsUnsupported`; 401/403 → `Auth`; 429/5xx → `Server` (retryable); connect/DNS/TLS/dropped stream → `Network` (retryable); timeout → `Timeout` (retryable); cancellation → `Cancelled`.
- **Retries:** default 2 retries with exponential backoff (1s → 2s → … capped 15 s), only for retryable errors and only before any output was streamed.
- **Discovery:** `ModelClient::list_models` uses `/api/tags` + `/api/show` (native) or `/v1/models` (OpenAI). `harness chat … --demo-tool` sends a sample tool definition to check tool calling.
- **Timeouts:** per-request `--max-time` = agent `request_timeout_seconds` (default 600 s); connect timeout ≤ 15 s; `/grind` clamps it to the remaining deadline.

## Roles and instructions

Three roles; the **hard capability matrix** is enforced in every permission mode (config allowlists and profiles can only *narrow* it):

| Role | Tools | Write scope | Shell | Delegation |
|---|---|---|---|---|
| **Planner** | `read`, `grep`, `glob`, `write_plan` | `<project>/Plans/**` only | none (no bash, no checks) | none |
| **Manager** | `read`, `grep`, `glob`, `verify_diff`, `run_check`, `list_checks`, `delegate_coder` | none (never edits files) | configured checks only | `delegate_coder` → Coder only |
| **Coder** | `read`, `grep`, `glob`, `write`, `edit`, `bash`, `run_check`, `list_checks`, `verify_diff` | task workspace only | full shell **inside the task workspace** | none (cannot spawn) |

**Instruction precedence** (lowest → highest; later sections override earlier ones in the assembled system prompt):

1. `~/.harness/profiles/AGENTS.md` — shared harness rules;
2. `<project>/AGENTS.md` — project instructions (optional);
3. `~/.harness/profiles/<ROLE>.md` — the role profile (`PLANNER.md` / `MANAGER.md` / `CODER.md`);
4. `~/.harness/Skills` catalog — available skills (name + one-line description);
5. **Hard boundaries** — a *generated* block restating the runtime-enforced capability set. It is not a file, so a profile edit can never widen or remove it.

Inspect: `harness roles` (capabilities, configured vs effective tools, instruction sources), `harness roles show planner --project .` (the full assembled prompt), `harness roles show coder`.

## Permissions

Three modes. Modes only control **whether a confirmation prompt is shown** — role capabilities and hard boundaries apply in every mode.

| Mode | Behaviour |
|---|---|
| **Auto** (`auto`) | Proceed without asking within role capabilities. Deploy/publish (row 10) and remote git writes (row 9) still ask. With `[permissions] auto_promote = true` (confirmed Option A), verified changes are applied to the project automatically unless a file conflicts with the baseline. |
| **Ask first** (`ask`) | Prompt before every tool action: `y` (once), `n` (deny), `a` (always — session-local `(tool, target)` approval). |
| **Non-destructive** (`non-destructive`) | Auto-allow the classification table’s safe rows; ask for shell commands, network, deletes inside the workspace, remote git, MCP writes/undeclared, promotion; deny hard boundaries. Rows 2, 4 and 5 follow `allow_workspace_writes`, `allow_configured_checks` and `allow_readonly_shell`: set one to `false` and that row asks instead of auto-allowing. |

**Action classification** (Non-destructive mode; §6 table):

| # | Action | Class | Non-destructive |
|---|---|---|---|
| 1 | read/list/search files, `git status/diff/log/show` | read-only | auto |
| 2 | create/edit files inside the task workspace | workspace-write | auto (promotion is the gate) |
| 3 | delete/rename/move inside the task workspace | workspace-write-destructive | ask |
| 4 | configured check (`run_check`, `harness.toml`) | check-run | auto |
| 5 | read-only shell (`ls`, `cat`, `grep`, `wc`, `find -name`, …) inside workspace | shell-readonly | auto |
| 6 | any other shell command | shell | ask |
| 7 | git write inside the workspace (`add`, `commit`, `branch`, `tag`) | workspace-write | auto |
| 8 | network (`curl`, `wget`, package installs, `cargo add`) | external | ask |
| 9 | `git push`, force-push, tag push | external-destructive | ask |
| 10 | deploy/publish/release | deploy | ask, **never `A`** |
| 11 | MCP tool call | mcp | `read_only` declared → auto; else ask |
| 12 | promote changes to the project | promotion | ask (per file `y/N/a`) |
| 13 | write outside the task workspace | out-of-bounds | **deny** |
| 14 | destructive system ops (`rm -rf /`, `sudo`, `chmod/chown`, `systemctl`, `kill`, `dd`/`mkfs`) | destructive | **deny** (every mode) |
| 15 | `git reset --hard`, `git clean -[fdx]`, `git checkout -- .`, `git restore .`, `git stash`, `git branch -D`, history rewrites | forbidden-git | **deny** (every mode; `destructive_git_policy = "ask"` can downgrade row 15 to a per-call prompt) |

Chained shell lines (`a && b; c | d`) are classified by their **worst** segment.

**Hard denials (all modes):** writes outside the task workspace and `~/.harness`; forbidden git operations against the project and inside the task workspace; destructive system operations; role capability violations (Manager writes, Coder spawning, Planner writing outside `Plans/`); reading/printing secret values.

**`A` (always) scope — session-local only:**
- file edit → the exact project-relative path;
- shell → the whitespace-normalized command string;
- configured check → the check name;
- network (`fetch`) → the host (with non-default port);
- MCP → `server/tool`;
- promotion → the exact file path.

`A` is stored in `sessions/<n>/approvals.json`, never in global config, never shared with other sessions; a new session starts without approvals. `A` is **never offered** for rows 10, 13, 14, 15.

## Sessions

- Numbered from 1 under `~/.harness/sessions/<n>/` (`meta.json`, `events.jsonl`, `approvals.json`).
- The **launch directory** is recorded as the session’s canonical project root and never silently changes.
- `harness --session N` (or `/session N` inside the REPL) resumes a session. From a **different directory** the harness prints both paths and requires an explicit `y` (`--yes` for scripts); refusal exits non-zero, creates no session, and keeps the recorded project root. Cross-directory opens are logged as `session_opened_from_other_dir`; the current directory is kept as `last_cwd`.
- Opening a session prints a summary: session id, project root, mode, status (`active` / `complete` / `partial` / `blocked` / `awaiting-input`), enabled agents + models, workspace refs, pending approvals, last activity.
- Session-local overrides (`--mode`, `/mode`, `A` approvals, goal) are stored in that session only.
- Project lock: `~/.harness/locks/<sha256(canonical-root)[..16]>.lock`; a second live session on the same project warns and requires confirmation; stale locks (dead pid) are taken over; released on exit.

## Skills

`~/.harness/Skills/<name>/SKILL.md` (skills.sh-compatible). A skill is **markdown instructions** — never executed by the harness:

```markdown
---
description: Release checklist for this repo
---
# Release

1. Run `cargo test`.
2. Tag with `git tag vX.Y.Z`.
```

`harness skills` lists installed skills; `harness skills show <name>` prints one. Available skills (name + description) are injected into every role’s system prompt after the role profile. A skill directory with extra files (e.g. scripts) is flagged `[contains extra files/scripts: ask before running them]`; running those scripts goes through the normal policy gate (ask-first in Non-destructive mode).

## MCP servers

`~/.harness/mcp/servers.json`:

```json
{
  "mcpServers": {
    "docs": {
      "command": "python3",
      "args": ["/path/to/mcp_server.py"],
      "env": {"TOKEN": "${DOCS_TOKEN}"},
      "timeout_seconds": 60,
      "tools": {"search": "read_only", "publish": "external", "edit": "write"}
    },
    "remote": {"url": "https://mcp.example/sse"}
  }
}
```

- `mcpServers` (or `servers`) maps name → server. Stdio transport (`command`, `args`, `env`) is implemented (newline-delimited JSON-RPC 2.0: `initialize`, `notifications/initialized`, `tools/list`, `tools/call`). `url`-only servers are reported as **not supported in V1** (no external HTTP/SSE client).
- **Classification:** an explicit `tools` map entry wins; otherwise the tool’s `annotations.readOnlyHint == true` marks it `read_only`; otherwise it is undeclared and **defaults to ask in every mode**. `read_only` tools are auto-allowed in Auto and Non-destructive (still asked in Ask first). `write`/`external` always ask. Planner may only call `read_only` MCP tools.
- MCP calls pass through the same policy gate; `A` is keyed `mcp:<server>/<tool>` + `server/tool`. Wire names for the model are `mcp__<server>__<tool>`.
- `env` values support `${VAR}` expansion from env / `.env`; they are redacted in diagnostics. Timeouts and cancellation (`/cancel`, `/grind` deadline) apply per request.
- Inspect: `harness mcp list` / `harness mcp list --discover` (starts each server, handshakes and lists tools with their resolved classification).

## Task workspaces, promotion, recovery

Each Coder task runs in an isolated workspace `~/.harness/workspaces/<session>/<task>/`:

- **Git projects:** `git worktree add --detach <workspace>/repo HEAD`, then the user’s current on-disk state (staged index + modified/untracked files, deletions) is overlaid and verified against `git status --porcelain -z -uall`. The original project is never stashed, cleaned, reset or checked out.
- **Non-Git projects:** full symlink-preserving copy. Over the cap (`[limits] non_git_max_bytes` 2 GB / `non_git_max_files` 50 000) the copy is refused with nothing written; choose `--in-place` (session-scoped edits in the project root; promotion is a no-op; refused for Git projects) or abort. In-place mode is never the default.
- **Baseline:** `baseline.json` records SHA-256 hashes at creation; task changes are computed against the baseline, so pre-existing dirty/untracked project files are never mistaken for agent work or overwritten by promotion.
- **Promotion:** computed from the task diff. Auto approval + `auto_promote = true` applies conflict-free changes automatically; Ask first and Non-destructive prompt **per file** `y/N/a`. A file whose original changed since the baseline is a **conflict** — it is listed and **never overwritten** (even an explicit `y` on a conflict is refused; resolve it manually). Overwritten originals are backed up under `<task>/backup/<n>/`; after success the baseline advances for applied files (promotion is idempotent).
- **Retention:** workspaces survive success, failure, timeout and cancellation so `/session n` can inspect or resume them. `harness clean [--session N] [--yes]` lists and prunes workspaces after confirmation (removes only `~/.harness/workspaces/...`, unregisters git worktrees, never touches project files).
- **Recovery after interruption / `/grind` deadline:** in-flight model requests are dropped, check/bash subprocess groups are killed, the workspace and attempt log are kept. Inspect with:

```sh
harness workspace list
harness workspace show --session 1 --task greet
harness workspace changes --session 1 --task greet     # diff vs baseline + checks
harness workspace promote --session 1 --task greet --all        # or --file PATH, or interactive
harness --session 1                                     # reopen the session, /status
```

If the worktree is missing or broken, `harness workspace create` for the same task name re-creates it from the project; nothing in the project was modified by the failed run. Manual recovery: the task tree is a normal directory at `~/.harness/workspaces/<session>/<task>/repo` — copy files out if you prefer.

## Interactive commands and modes

`harness` on a TTY opens the full-screen TUI; `harness --repl` (or piped input) uses the same engine with the plain line-oriented prompt `harness[n] >`. Either way it opens a numbered session:

| Command | Effect |
|---|---|
| `<text>` | Run the Manager toward `<text>`: delegate to the Coder (workspace), verify, promote per mode. |
| `/goal <text>` | Set the session goal and pursue it; one soft cap `limits.max_goal_minutes` (default 120, 0 = unlimited). `/goal` alone shows the current goal. |
| `/grind <duration>` | Keep systematically trying until verified success, a blocker needing input, or the deadline. Accepts `300s`, `5m`, `1h`, `1h30m`, `90m`, `2m30s`; rejects zero/negative/bad units and anything above `limits.max_grind_seconds` (24 h default). |
| `/plan [text]` | Run the Planner (writes only `Plans/…` via `write_plan`). |
| `/session <n>` | Switch to session `n` in the same project root (different root → shows both paths and refuses; never silently redirects). |
| `/sessions` | List sessions (`*` marks the current one). |
| `/status` | Session, project root, mode, goal, agents + models, deadline remaining, status, workspace count. |
| `/mode <m>` | `auto` \| `ask` \| `non-destructive` — session-local (persisted to that session’s meta). |
| `/cancel` | Stop the running work: drop the stream, kill running check/bash subprocesses, keep the workspace and attempt log. |
| `/help`, `/quit` | Help / leave the harness. |

### Full-screen TUI

`harness` on an interactive terminal (or `harness --tui`) opens an opencode-style chat window instead of the line prompt:

- **Header:** `harness <version> · session <n> · mode <mode>` plus the project root; session and mode update live on `/session` and `/mode`.
- **Transcript:** the activity stream below the header, word-wrapped to the terminal. Streamed assistant text joins into one block per role; `[tool]`/`ok`/`denied`/`[check]`/`[promotion]`/`[delegate]` lines are style-coloured. **PgUp/PgDn** scroll, **Esc** jumps back to the live tail.
- **Input line:** `›` prompt with editing — Left/Right/Home/End, Backspace/Delete, Ctrl-U/Ctrl-K/Ctrl-W/Ctrl-A/Ctrl-E, Up/Down history, Tab ignored. Enter sends.
- **Status line:** spinner + elapsed time + active role while work runs; approval reminders; scroll position.
- **Approval modal:** when a tool needs a decision the bottom of the transcript shows a reverse-video band `APPROVAL REQUIRED — <role> wants to call <tool> (<class>)` with the target. Press **y** allow once, **n** (or Esc) deny, **a** always (only when offered), **Ctrl-C** to cancel the run (answers deny). The answer is the same `y`/`n`/`a` line the line-mode prompt accepts, so `/cancel`, deadlines and the session-local `A` list behave identically.
- **Ctrl-C:** while a run is in flight it cancels it (drops the stream, kills subprocesses, keeps the workspace); on an idle prompt it clears the input, and twice within 2 s quits. **Ctrl-D** on an empty prompt also quits. `/quit` exits.
- **Rendering:** the frame is redrawn on every change with per-row cursor addressing; the terminal is restored (alternate screen left, cursor shown, raw mode reverted) on exit, SIGTERM and SIGHUP. `NO_COLOR=1` disables colour SGR codes (reverse-video bands stay). `TERM` is not consulted; ANSI/VT100 is assumed. While the TUI is active, JSON log records go to `~/.harness/logs/harness.log` instead of stderr so they never corrupt the frame.
- **Not a terminal:** `--tui` without a tty on stdin and stdout fails with a message pointing at `--repl`; bare `harness` with piped stdin/stdout still prints the help.

`/grind` and `/goal` deadlines are **monotonic** (`Instant::now() + duration`, set once at acceptance): model waits, retries, tool execution and checks all draw from the same budget. At expiry the harness stops scheduling, cancels the in-flight request, kills subprocesses, preserves state, and reports the partial result — it never makes another model call just to write a summary. Permission and safety rules remain hard limits; the timer does not override them. **Stuck conditions** for `/goal`: `max_repair_cycles` consecutive Coder attempts on the same task with no new diff and the same failing check; the verifier reports `blocked`/`unverified` with no configured check able to advance it; or a required credential/input is missing.

The Manager–Coder loop: Manager delegates with `delegate_coder` (brief + acceptance criteria passed verbatim into the Coder’s prompt); the Coder works in the task workspace; the harness collects verifier evidence (diff summary + every configured check with exit codes, durations and output tails) and hands it to the Manager as the tool result; the Manager accepts, asks for a focused repair, or reports `blocked`. Repair delegations are capped at `limits.max_repair_cycles` (default 3) after the first attempt; each attempt is numbered (`[delegate #n]`). All evidence is written to the session event log (`check_start`, `check_result`, `coder_done` with the diff summary, `delegation`, `promotion_plan`, `promotion`, `solve_done`, …).

## Verification checks (`harness.toml`)

Project-local checks at `<project>/harness.toml`:

```toml
[[checks]]
name = "build"
command = ["cargo", "build"]
timeout_seconds = 600

[[checks]]
name = "test"
command = ["cargo", "test", "--quiet"]
timeout_seconds = 900
```

Only checks defined here (or in the harness-level `[[checks]]` config; project-local wins on name clash) are runnable by anyone — the Manager/Coder cannot invent arbitrary verification commands. Commands run as argv (no shell interpolation) **inside the task workspace**; on timeout or `/cancel`/`/grind` expiry the whole process group is killed. With no checks configured, verification is diff-inspection only and the Manager must report the task `unverified` when criteria need execution evidence.

## Activity view and `--json` events

The activity view is a line-based stream: delegation briefs + acceptance criteria, concise rationale (assistant text), `[tool] role: name args`, `ok/denied/failed tool: summary`, `[check] name: ok|exit N|TIMEOUT|CANCELLED (1.2s)`, `[promotion] N change(s), M conflict(s)`, capped diff previews, `[retry]`, `[workspace]`, `[status]`, `[grind]`, `[goal]`, `[stopped]`. Raw private reasoning is never shown — only `[role thinking…]`.

`--json` (on `harness run` and `harness --repl --json`) prints one JSON object per event with an `event` field plus the event’s fields; `run_done` / `run_error` carry the final summary (`status`, `applied`, `conflicts`, `delegations`, `stopped`, …). Approval prompts in JSON mode never block on stdin: they are auto-answered `y` with `--yes`, otherwise `n` (and printed as an `approval_prompt` event).

`--yes` auto-approves approvals and promotions (use in scripts/tests; conflicts are still never overwritten). `HARNESS_LOG=error|warn|info|debug|trace` writes JSON log lines to stderr.

## Known limitations

- **MCP over HTTP/SSE (`url` servers)** is not implemented in V1 (stdio only); such servers are listed and reported as unsupported.
- **`fetch` tool** is policy-gated (network class, host-scoped `A`) but returns "not implemented in V1".
- **Skills are instructions only** — no script execution runner.
- **TUI** targets Linux/glibc terminals (ANSI/VT100); there is no Windows build and the TUI assumes 8-bit clean UTF-8 output (wide/combining characters are counted as one cell). Non-TTY `harness` without `--repl` prints the help; non-TTY `harness` with `--repl` runs the line loop.
- **One Coder task at a time per session**; concurrent sessions on the same project require confirmation.
- **`context_limit` is only enforced with `protocol = "native"`** (`options.num_ctx`); OpenAI protocol ignores it (warning at config load).
- **No HTTP client library** — all network I/O shells out to `curl`; outbound access requires curl.
- **`/goal` soft cap** stops the run like `/cancel` rather than prompting interactively to continue (resume by re-issuing `/goal` or `/grind`).
- **Diff evidence** for a modified file that was already dirty before the task includes the user’s pre-existing line edits inside that file (the file list itself only names files the task changed).
- **Secret redaction** covers registered secrets and `Bearer` patterns; it cannot detect arbitrary secret-looking text the model invents.
- **Promotion of binary files** in non-Git workspaces copies the file as-is (line stats show binary).

## Troubleshooting

- **`agent 'manager' is not configured or disabled`** — set `agents.manager.base_url` and `model` in `~/.harness/config.toml`; `harness config check` shows which agents are ready.
- **`.env is readable by group/others`** — `chmod 600 ~/.harness/.env`.
- **`refusing to auto-copy this non-Git project`** — the tree exceeds the cap; use `harness workspace create --session N --task NAME --in-place` or raise `[limits] non_git_max_bytes` / `non_git_max_files`.
- **`session N belongs to a different project root`** — run the harness from the recorded directory, or start a new session where you are.
- **`another session is open on this project`** — close the other session or confirm; a stale lock (dead pid) is cleared automatically.
- **Model errors** — `ModelNotFound` (404): check the model name against `/api/tags`; `ToolsUnsupported` (400): the model does not support tool calling — pick one that does (e.g. `qwen3-coder:30b`) or use the Planner-less `chat` path; `Auth`: check `api_key`/`.env`; `Network`/`Timeout`: endpoint reachability.
- **Curl missing** — install `curl`; set `HARNESS_CURL=/path/to/curl` to override.
- **`/grind` stops early** — check `/status` for the deadline; expired runs print `(stopped: deadline)` and the workspace is kept for inspection.
