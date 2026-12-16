# Agentic Coding Harness — Build Plan

> **Status:** Living plan — Phase 0 complete (all decisions confirmed 2026-12-15); **Phases 1–8 implemented — V1 complete** (Rust foundation, config, sessions; Ollama native + OpenAI clients; session resume context, task workspaces, promotion, clean, project locks; role policies and instruction loading; permission policy gate and MCP client; orchestrator with Planner, Manager → Coder delegation, verification evidence and promotion; interactive terminal UX with slash commands and the monotonic `/grind` deadline; release artifact, install script, skills loader and user guide).
> **Last updated:** 2026-12-15
> **Current phase:** Phase 8 done — V1 complete (all phases 0–8 implemented). Detailed evidence and rationale: `Plans/phase-0-decisions.md`; raw endpoint probes: `probes/results/`; phase summaries in §10.
> **Purpose:** Evolve this plan as decisions are made. Items labelled **Proposed** are recommendations, not confirmed requirements.

## 1. Project goal

Build a terminal-first Rust agentic coding harness for Debian 12 and Debian 13. It should run in the directory from which the user launches it, support multiple independently configured agents and remote Ollama endpoints, and keep harness configuration and agent assets under `~/.harness`.

The runtime must enforce role boundaries and permission choices. `AGENTS.md` and profile prompts are important instructions, but are not a security boundary by themselves.

## 2. Confirmed requirements and decisions

### Platform, distribution, and workspace

- Implementation language: **Rust**.
- Target platforms: **Debian 12 and Debian 13**.
- Terminal UX: line-oriented interactive CLI with streamed event lines and inline `[Y/N/A]` approval prompts, an `--json` event stream option for tests, and a zero-dependency full-screen TUI (`--tui`, default on a TTY): scrollable transcript, input line with history, approval modal, Ctrl-C cancel.
- Deliver a binary: `cargo build --release` for `x86_64-unknown-linux-gnu`, built against Debian 12 (glibc ≥ 2.36) and verified on Debian 13; GitHub Releases artifact plus install script; `--version` / update check later.
- Agent settings, profiles, skills, MCP configuration/assets, and session data live under `~/.harness`. Configuration format: **TOML** (`~/.harness/config.toml`) with `${VAR}` environment expansion and a `.env` loader (owner-only permissions); redaction filter on all logs/UI/session output.
- Each new harness session uses the directory from which the harness is launched as its project/workspace root.
- Sessions are saved and numbered (global IDs starting at `1`). `/session <number>` reopens a saved session.
- Concurrency: one Coder task at a time per session; project lock file `~/.harness/locks/<hash-of-project-root>.lock`; a second session against the same project warns and requires confirmation.

### Model endpoints

- V1 uses remote Ollama endpoints. Protocol is selected **per agent**: `protocol = "native"` (default; `/api/chat`, `/api/show`, `/api/ps`, …) or `protocol = "openai"` (`/v1/chat/completions`, `/v1/models`).
- Verified against a remote Ollama endpoint (Ollama 0.40.10) — see `Plans/phase-0-decisions.md` §A and `probes/results/`:
  - Both surfaces live on the same base URL; base URL = scheme+host(+port).
  - **No auth is enforced** (a bogus bearer token returns HTTP 200). API keys are optional; when configured the client sends `Authorization: Bearer <key>`. Keys are never logged, displayed, or stored in session metadata.
  - Tool calls work on both surfaces (OpenAI: `arguments` is a JSON string; native: `arguments` is a JSON object). Streaming works on both (OpenAI: SSE `data:` lines ending with `[DONE]`; native: NDJSON, no sentinel, terminal line has `done: true` + stats).
  - Thinking models return private reasoning in `reasoning` (OpenAI surface) or `thinking` (native surface). These fields are never displayed; the client keeps at most a length/count signal. `think` is a formatting switch only (it does not stop the model reasoning).
  - **`options.num_ctx` is honored only by the native surface**; `/v1/chat/completions` ignores context-size settings and loads the model at its maximum context. Therefore native is the default protocol, and when `context_limit` is set with `protocol = "openai"` the harness logs a startup warning that the limit is advisory.
- Each agent has independent `base_url`, `protocol`, `model`, `temperature`, `context_limit`, output limit, tool allowlist, and per-request timeout (default 600 s).
- Streaming is the primary client path; non-streaming is retained for checks/tests. The UI shows elapsed time while waiting.
- Error mapping: 404 unknown model → fail fast (`ModelNotFound`); 400 "does not support tools" → config error (`ToolsUnsupported`); network/timeout/5xx → retry with backoff. `finish_reason`/`done_reason` of `length` is surfaced as a truncation warning.
  - Cancellation: dropping the streaming connection cancels generation server-side.
- Proposed (confirmed) role→model defaults:
  - **Coder**: `qwen3-coder:30b`, `protocol = "native"`, temperature 0.2, `context_limit = 32768`.
  - **Manager**: `qwen3:30b` (thinking model), `protocol = "native"`, temperature 0.3, `context_limit = 16384`.
  - **Planner**: `qwen3:30b`, `protocol = "native"`, temperature 0.4, `context_limit = 16384`.
  - Alternates: `devstral:24b` (no thinking, faster) for Manager/Planner, `krave-coder:latest` or `proteus-devstral:latest` for Coder, `mistral:7b` for fast tests, `whiterabbitneo-v3-7b` / `qwen3-abliterated:14b` as smaller options.
  - Completion-only models (`llama2-uncensored`, `dolphin-mistral`, `neuraldaredevil-8b-*`) cannot be used for tool roles.

### Agent roles

- **Planner**
  - Plans a build or workflow and writes the plan beneath `Plans/` to a filename agreed with the user.
  - Never builds, edits project code, or spawns sub-agents.
  - Has its own strict `PLANNER.md` profile.
- **Manager**
  - Does not author or edit project code.
  - Delegates implementation to a Coder with a detailed task.
  - Checks whether the work is complete and reissues a focused task if verification finds a fixable problem.
  - Uses a capable reasoning model (`qwen3:30b` by default).
- **Coder**
  - Performs the implementation work for its assigned task.
  - Does not spawn sub-agents and follows strict task and project instructions.
  - Has its own strict `CODER.md` profile.
- Shared project instructions live in `AGENTS.md`; the Manager also has a strict `MANAGER.md` profile.

### Permission modes

- **Auto approval:** the agent does not ask before edits or tool use (within role capabilities and hard boundaries).
- **Ask first:** before a file edit or tool use, ask the user; the user can answer **Y** (allow), **N** (deny), or **A** (always).
- **Non-destructive:** proceed without asking for actions classified as non-destructive; ask first if an action may be destructive or externally side-effecting (classification table in §6).
- Runtime role limits and hard safety boundaries still apply in every mode. “Auto approval” means no per-action confirmation within the configured capabilities; it does not grant a role tools it does not have.
- **Confirmed session scope:** `A (always)` applies only within the current session. It never changes global defaults or carries to another session. `A` is stored with the numbered session record (so resumption keeps it); new sessions start without it.
- **Confirmed `A` target scope:** `A` applies to `(tool + normalized target)`:
  - file edit → the exact path;
  - shell → the exact command string (whitespace-normalized);
  - configured check → the check name;
  - network → the host (not the full URL);
  - MCP → `server/tool`;
  - workspace git write → the git subcommand scoped to the task workspace;
  - promotion → the exact file path.
- `A` is **never offered** for deploy/publish commands, out-of-bounds writes, destructive system ops, or forbidden git operations (§6).

### Modes

- **`/goal`**: pursue the stated goal autonomously within policy; ask for help when genuinely stuck or when a permission/decision is required. **Confirmed stuck criteria:** (1) `max_repair_cycles` (default 3) consecutive Coder attempts on the same task produce no new diff and the same failing check; (2) the verifier reports `blocked`/`unverified` and no configured check can advance it; (3) a required credential/input is missing. **Soft resource cap:** `max_goal_minutes = 120` (configurable; 0 = unlimited) checked at the same monotonic points as `/grind`; on hitting the cap, preserve state and ask the user whether to continue.
- **`/grind <duration>`**: keep systematically trying plausible approaches until success, a blocker requiring user input, or the duration expires.
  - Parser: `N` + unit `s|m|h` (`300s`, `5m`, `1h`), plus compound forms (`1h30m`, `90m`); max 24 h; zero, negative, non-numeric, or over-max durations are rejected with a clear error.
  - Normalize the requested duration to seconds and use a monotonic deadline starting when the command is accepted.
  - Model/API waits, tool execution, verification, and retries count toward the wall-clock duration.
  - At the deadline, stop scheduling work, cancel in-flight requests (drop the stream) and kill running check subprocesses, preserve the workspace and attempt log, and report the partial result. Do not start another model call just to write a timeout summary.
  - Permission and safety rules remain hard limits; the timer does not override them.
  - Verified success or a blocker may end the run before the deadline.

### Skills, MCPs, and activity view

- `Skills/` directory under `~/.harness` using skills.sh-compatible layout: `~/.harness/Skills/<skill-name>/SKILL.md`. A skill is markdown instructions; skills containing scripts require ask-first in Non-destructive mode.
- MCP servers/configuration: `~/.harness/mcp/servers.json` (standard MCP server config: command/args/env or URL). MCP tools must be controlled by the same per-role tool allowlists and permission gates as built-in tools; an MCP tool that does not declare its classification defaults to **ask**; a declared `read_only` MCP tool may be auto-allowed in Non-destructive mode.
- Activity view: line-based event stream showing delegation briefs, concise rationale, tool/MCP calls, files/diffs, verification results, retries, and status; elapsed time while a model call is pending; `--json` event stream for tests. The UI never displays raw private reasoning (`reasoning`/`thinking` fields).

## 3. Configuration and storage layout

```text
~/.harness/
  config.toml                 # global defaults, agent profiles, tools, permissions (TOML, ${VAR} expansion)
  .env                        # local endpoint keys/placeholders; owner-only permissions; never committed
  profiles/
    MANAGER.md
    CODER.md
    PLANNER.md
    AGENTS.md                 # harness-wide rules, if useful
  Skills/
    <skill-name>/SKILL.md
  mcp/
    servers.json              # MCP server definitions
  sessions/
    1/
      meta.json               # project root, modes, model/profile names, session-local overrides, approvals, workspace refs
      events.jsonl            # event history / attempt ledger / verification evidence
      approvals.json
    2/
      ...
  workspaces/
    <session>/<task>/         # isolated task worktree/snapshot (+ repo/ and backup/)
  locks/
    <hash-of-project-root>.lock
```

- Project `AGENTS.md`, `Plans/`, and project-local `harness.toml` remain in the user's project directory; they are distinct from the harness-wide assets in `~/.harness`.
- **Secret handling (confirmed):** `~/.harness/.env` with owner-only permissions for runtime values; `.env` is in the harness source repository's `.gitignore` with only a redacted `.env.example`; `config.toml` supports `${VAR}` references; values are redacted from errors, UI, logs, and session metadata.
- Binary installation location: GitHub Releases artifact + install script (exact install path decided in Phase 8).

## 4. Workspace protection (CONFIRMED)

1. Treat the launch directory as the session's project root and record its canonical path in session metadata. Do not silently switch the project root to `~/.harness`.
2. Run coding tasks in a per-task isolated workspace beneath `~/.harness/workspaces/<session>/<task>/`.
3. **Git projects:** create an isolated checkout with `git -C <root> worktree add --detach <workspace>/repo HEAD`, then overlay the user's current on-disk state: enumerate modified/untracked files with `git -C <root> status --porcelain -z` and copy those files (including recorded deletions) into the task workspace. Result: the task workspace starts as an exact copy of what the user sees, including dirty and untracked files, without touching the original. Verify the overlay by comparing `git status --porcelain -z` of the task workspace to the original; mismatch → abort with a clear error.
4. Never run stash/clean/reset/checkout/restore against the user's directory. Destructive git operations are denied in all modes by default (§6).
5. **Non-Git projects:** copy the directory tree into the task workspace. If the tree exceeds the cap (2 GB or 50 000 files), refuse to auto-copy and offer: (a) explicit user opt-in to **in-place mode** for that session (Coder edits the project directly; still no destructive ops; promotion is a no-op), or (b) abort. In-place mode is never the silent default.
6. Run Coder edits and verification in the isolated task workspace. Keep the workspace after success, failure, timeout, or cancellation so `/session <number>` can resume or inspect it. `harness clean` prunes old workspace dirs with confirmation.
7. **Promotion (harness-owned; Manager never triggers file writes):**
   - Compute the task diff vs the baseline snapshot.
   - In **Ask first** and **Non-destructive**: show the diff summary and per-file list, then ask `Y/N/A` per file (`A` = exact path, session-scoped).
   - In **Auto approval**: apply the verified diff automatically after verification passes (no prompt). Conflicts always prompt instead of overwriting. A pre-write backup of any overwritten file is kept under `~/.harness/workspaces/<session>/<task>/backup/`.
   - Conflict detection: if the user's original changed since the baseline for any affected file/hunk, do **not** clobber — report the conflict and ask the user in every mode.
   - Non-Git / new files: copy with a pre-write backup of any overwritten file under `~/.harness/workspaces/<session>/<task>/backup/`.
8. **Baseline record:** store `{project_root, head_commit (if git), file list + hashes of changed/untracked files, timestamp}` with the session so conflict detection is possible later.

**Confirmed promotion summary:** Auto approval → auto-apply after verification (conflict → prompt, never clobber; backup kept). Ask first / Non-destructive → show diff and ask per file (`Y/N/A`; `A` = exact path, session-scoped). The Manager never triggers promotion itself.

## 5. Manager verification contract (CONFIRMED)

- The task brief created by the Manager contains acceptance criteria and relevant project instructions; the harness passes them verbatim to the Coder and to the verifier report.
- **Configured checks only:** project-local `harness.toml` at the project root defines `[[checks]]` entries (`name`, `command` as argv, `timeout_seconds`). Only checks defined there are runnable; the Manager (or Coder) cannot invent arbitrary verification commands. If no checks are configured, verification is diff-inspection only and the Manager reports `unverified` when criteria need execution evidence.
- **Verifier tools exposed to the Manager (read-only, run in the task workspace):**
  - `verify_diff` → structured summary: files added/modified/deleted, `+n/-m` per file, unified diff capped at N lines.
  - `run_check(<name>)` → runs one configured check in the workspace; returns `{exit_code, duration_s, stdout_tail, stderr_tail, truncated}` (argv only, no shell interpolation).
  - `list_checks` → names + commands.
  - The Manager has no write tool and cannot modify the workspace or the original project.
- **Loop:** Manager → `delegate_coder(brief)` → Coder works in the isolated workspace → harness collects verifier evidence → Manager judges against criteria → accept, or reissue a focused follow-up task quoting the failing check output; cap `max_repair_cycles = 3` (configurable). At cap or blocked → report `blocked` with evidence.
- Evidence (diff summary, check exit codes/output tails, durations) is recorded in the session event log.

## 6. Permission and tool policy (CONFIRMED)

Permission prompts are separate from capability boundaries. Role capabilities and workspace boundaries are hard limits in every mode; modes only control whether a confirmation prompt is shown.

### Destructive-action classification (Non-destructive mode)

| # | Action | Class | Non-destructive behavior |
|---|---|---|---|
| 1 | Read/list/search files, `git status/diff/log/show` (read-only) | read-only | auto |
| 2 | Create/edit files inside the isolated task workspace | workspace-write | auto (promotion is the gate) |
| 3 | Delete/rename/move files inside the task workspace | workspace-write-destructive | **ask** |
| 4 | Run a configured check (`run_check`) or test/build command from the project's check list | check-run | auto |
| 5 | Non-configured shell command classified read-only (`ls`, `cat`, `grep`, `wc`, `find -name`, …) inside workspace | shell-readonly | auto |
| 6 | Any other shell command | shell | **ask** |
| 7 | Git write ops inside the task workspace (`add`, `commit`, `branch`, `tag` locally) | workspace-write | auto |
| 8 | Network access: `curl`/`wget`, package installs (`apt`, `pip`, `npm install`, `cargo add`), anything fetching from the network | external | **ask** |
| 9 | Remote git writes: `git push`, force-push, tag push | external-destructive | **ask** (force-push denied unless explicitly approved per call) |
| 10 | Deploy/publish/release commands | external-destructive | **ask** (never auto) |
| 11 | MCP tool call | per MCP tool declaration (`read_only`, `write`, `external`); undeclared defaults to **ask** | ask auto only if declared `read_only` |
| 12 | Promote/apply changes to the user's project | promotion | **ask** per file in Ask first / Non-destructive; auto after verification passes in Auto approval (conflicts always prompt — §4) |
| 13 | Write outside the task workspace (home dir, `/etc`, other projects) | out-of-bounds | **deny** (hard boundary, not a prompt) |
| 14 | Destructive system ops (`rm -rf /`-style, `chmod`/`chown` outside workspace, `systemctl`, killing foreign processes) | destructive | **deny** by default; never auto in any mode |
| 15 | `git reset --hard`, `git clean -[fdx]`, `git checkout -- .`, `git restore .`, `git stash`, `git branch -D`, history rewrites | forbidden-git | **deny** in all modes by default (policy override requires explicit config) |

### Hard denials (all modes, including Auto approval)

- Any write outside the task workspace and `~/.harness`.
- The forbidden-git list (#15) against the original project; in the task workspace, `reset`/`clean`/`stash` are also denied in V1.
- Reading/printing secret values; `.env` contents are redacted wherever logged/displayed and tools may not exfiltrate them over the network.
- Role capability violations (Manager writes, Coder spawning, Planner writing outside `Plans/`).

### `A` (always) scope

- `A` applies to `(tool + normalized target)` for the current session only (target keys in §2). Stored in the session record, never in global config.
- `A` is never offered for rows #10, #13, #14, #15 (external-destructive/deploy, out-of-bounds, destructive, forbidden-git) — those stay per-call or denied.

## 7. Sessions and commands (CONFIRMED)

- Allocate persistent numbered session IDs starting at `1` and increasing globally under `~/.harness/sessions/<n>/` (`meta.json`, `events.jsonl`, `approvals.json`).
- Store the project root, mode/task state, model/profile names, session-local setting overrides, event history, approvals, attempt ledger, baseline record, and isolated workspace paths. Store secret references, never secret values.
- Runtime setting changes and standing approvals belong only to that session record; they do not modify global configuration or leak into another session. A new session starts from global defaults.
- `/session <number>` restores the recorded session and project root, including that session's local overrides. If invoked from a different directory than the recorded project root, print both paths and require explicit `y` before opening; never silently redirect. On open, show a summary (status: complete/partial/blocked/awaiting input; last activity; pending approvals) before continuing.
- On interruption or `/grind` timeout, retain the worktree and session state. Report whether the task is complete, partial, blocked, or awaiting user input.
- Commands: `harness [--mode <auto|ask|non-destructive>] [--session <n>]`; in-session `/goal`, `/grind <duration>`, `/session <n>`, `/plan`, `/status`, `/cancel`, `/help`, `/sessions`; plus `harness clean` for workspace pruning.

## 8. Suggested V1 architecture

1. **Rust CLI front end (line-oriented interactive)** — commands, session selection, status/activity stream, approvals, cancellation, and diff display.
2. **Orchestrator** — controls role lifecycles and state transitions. Manager may delegate only to Coder; Planner cannot spawn; Coder cannot spawn.
3. **Per-agent model clients** — separate config and client per role; adapters for Ollama native `/api` and OpenAI-compatible `/v1` behavior, sharing one internal `ChatRequest/ChatResponse/ToolCall/Done` model; streaming primary.
4. **Policy-enforced tool executor** — checks role, mode, allowed tool, workspace path, approval, and timeout before every built-in or MCP action.
5. **Workspace manager** — creates/retains isolated worktrees or snapshots with dirty/untracked overlay and safely promotes verified changes.
6. **Verification runner** — runs configured checks from project `harness.toml` and returns evidence without giving the Manager edit access.
7. **Session store/event log** — supports numbered sessions, resume, auditability, and credential redaction.

One active Coder per session at a time (confirmed V1 simplification).

## 9. Open decisions

**None.** All Phase 0 decisions are confirmed and recorded in §2–§7 of this plan (and in `Plans/phase-0-decisions.md` §A–§H). The last open item — promotion under Auto approval — was confirmed as **Option A: auto-promote the verified diff after verification passes; conflicts always prompt and never overwrite** (§4).

## 10. Implementation phases

### Phase 0 — finish product and safety contract — DONE

- Confirm the open workspace, verification, and permission designs. ✅
- Write a role/tool capability matrix and destructive-action table. ✅ (§6)
- Define session lifecycle, endpoint protocol selection (✅ verified, §2), and acceptance tests. ✅

### Phase 1 — Rust foundation and persistent config — DONE

- ✅ Cargo project (`harness` lib + bin, std-only, MSRV 1.63), CLI skeleton (`init`, `config check`, `session new|list|show`, `--mode/--session/--goal`, `version`).
- ✅ TOML parser (subset, line-numbered errors) + `${VAR}`/`${VAR:-default}` expansion + `.env` loader (0600 enforced) + redactor (`[REDACTED]`, `Bearer` scrubbing) + JSON logging (redacted, JSONL).
- ✅ `~/.harness` layout with 0700 dirs / 0600 files, seeded `config.toml`, `.env`, profiles (`AGENTS.md`, `PLANNER.md`, `MANAGER.md`, `CODER.md`).
- ✅ Numbered sessions (`sessions/<n>/{meta.json,events.jsonl,approvals.json}`), session-local overrides/approvals, resume refusal from a different project root.
- ✅ 73 tests (unit + CLI integration). Built/tested on Debian 12 in the dev sandbox with Rust 1.99 (toolchain bootstrapped via `scripts/bootstrap-rust.sh`); Debian 13 build verification still to do in Phase 8.
- Note: no external crates are used (dev sandbox cannot reach crates.io); Phase 2 HTTP will shell out to `curl` or use a minimal std TCP/TLS approach — decided at Phase 2 start.

### Phase 2 — Ollama clients — DONE

- ✅ HTTP transport (`src/http.rs`): `curl` subprocess (std-only crate), headers via `0600` temp config file (API key never in argv), body on stdin, `--dump-header` for status, line streaming, `--max-time`/`--connect-timeout`, cancellation by killing the child. Tested with >1 KB bodies (`Expect: 100-continue`), refused connections, timeouts, mid-stream drops.
- ✅ Protocol-neutral types + two adapters (`src/client.rs`): native `/api/chat` (NDJSON, object tool args, `options.num_ctx`/`num_predict`, `message.thinking`) and OpenAI `/v1/chat/completions` (SSE `data:` … `[DONE]`, usage chunk, string tool args with fragment reassembly, `max_tokens`, `reasoning`). Tool-result messages carry `tool_name` (native) or `tool_call_id` (openai); tool-call round-trips verified in both directions.
- ✅ Streaming is the primary path (delta callback); non-streaming retained (`chat()`).
- ✅ Thinking: `thinking`/`reasoning` text never exposed — responses carry only `thought: bool` + `thought_chars`; CLI prints a single `[thinking…]` signal and a length note. Verified: no reasoning text in output/Debug.
- ✅ Error mapping: 404 → `ModelNotFound` (fail fast), 400 "does not support tools" → `ToolsUnsupported` (fail fast), 401/403 → `Auth`, 429/5xx → `Server` (retryable), connect/DNS/TLS/dropped stream → `Network` (retryable), timeout → `Timeout` (retryable), `Cancelled`; curl usage/local-I/O → `Client` (non-retryable).
- ✅ `RetryPolicy` exponential backoff (default 2 retries, 1s→2s capped 15s), only retryable errors, cancellation checked between attempts; streaming retries only before any output.
- ✅ `finish_reason`/`done_reason = length` → `was_truncated()` + CLI warning.
- ✅ Discovery: native `/api/tags` + `/api/show` capabilities (`tools` check), OpenAI `/v1/models`. `ModelClient::from_agent` / `request_for_agent` factory from agent config; `[general].request_timeout_seconds` is the fallback timeout for agents without their own.
- ✅ CLI: `harness chat <role> <message> [--system TEXT] [--no-stream] [--json] [--demo-tool] [--max-retries N]` — streamed output, retry notices, truncation warning, thinking length note, tool-call display, redaction; exits non-zero with the mapped error (fail-fast for 404/tools).
- ✅ Tests: 130 total — 88 unit, 22 mock-server integration tests (`tests/ollama_mock.rs`; `tests/mock_server.py` + `tests/common/` + `tests/fixtures/mock/` replay the recorded probe shapes), 18 CLI tests (including `chat` over both protocols, retries, 404 fail-fast, thinking stripping, secret redaction).
- ✅ Live endpoint: `probes/phase2_smoke.py` runs the compiled binary against the real endpoint via `.github/workflows/phase2-smoke.yml` (dev sandbox cannot POST to the tailnet host); results in `probes/results/phase2_smoke.txt`.

### Phase 3 — sessions and workspace isolation — DONE

- ✅ Numbered sessions with `/session <number>`: `harness --session N` resumes and, from a different directory, shows both paths (recorded project root + current dir) and requires an explicit `y` (`--yes` for non-interactive); refusal is non-zero and creates no new session. Cross-directory opens are recorded as `session_opened_from_other_dir` events while the recorded project root is kept.
- ✅ Resume context: `SessionMeta` records `last_cwd`, `last_opened_at`, retained `workspaces[]`, the `baseline` snapshot, and pending session-local approvals; the open summary prints the last cwd, last activity, retained task workspaces (with kind) and pending approvals.
- ✅ Task workspaces (`src/workspace.rs`): under `~/.harness/workspaces/<session>/<task>/` with `repo/`, `backup/`, `workspace.json`, `baseline.json`.
  - Git projects: `git worktree add --detach` + original-index copy + overlay of modified/untracked/deleted paths + rename-source handling; the overlay is verified by comparing the sorted `git status --porcelain -z -uall` triples of the worktree with the original project (rollback on mismatch). Unborn HEAD fails cleanly with no residue. The original project is never modified (no stash/clean/reset/checkout/restore).
  - Non-Git projects: full symlink-preserving copy; cap **2 GB / 50 000 files** (`[limits] non_git_max_bytes` / `non_git_max_files`). Above the cap creation is refused with nothing copied and an explicit choice is offered: `--in-place` opt-in (session-scoped, edits in the project root, promotion is a no-op, refused on Git projects) or abort.
- ✅ Baseline record: SHA-256 content hash per file (symlink → target string) captured at creation; change detection compares the workspace against the baseline (never against HEAD, so pre-existing dirty user state is not reported as task change); untracked files included; renames split into delete + add.
- ✅ Promotion (`harness workspace promote`): lists changes with `+added/-deleted` line stats and conflicts; Auto → selected/all non-conflicting files applied; conflicts (user changed the file since baseline) are listed and **never clobbered**; originals are backed up under `<task>/backup/<n>/` before overwrite; `--file PATH` selects exact paths (unsafe paths refused, `..` rejected); interactive per-file `y/N/a` prompt when neither `--all`/`--yes` nor `--file` is given; promotion advances the baseline for exactly the applied files (idempotent, subsequent edits diff cleanly); in-place promotion is a no-op.
- ✅ Retention and cleanup: workspaces are kept after tasks; `harness clean [--session N] [--yes]` lists workspaces and requires confirmation (`y`) before removal; `git worktree remove --force` + prune for worktrees, then task dir removal; `workspaces[]` in session meta and `workspace_removed` events updated; the user's project files are never touched.
- ✅ Project lock (`src/locks.rs`): `~/.harness/locks/<sha256(canonical-root)[..16]>.lock` (`session`, `pid`, `started_at`, `project_root`); a live holder from another session warns and requires confirmation before opening a second session; stale (dead pid/corrupt) locks are taken over silently; released on process exit and only when owned by the session+pid.
- ✅ Subprocess helper (`src/proc.rs`): `run_with_timeout` spawns in its own session (`setsid`) and kills the whole process group on timeout (SIGKILL, `-pgid`), drains stdout/stderr concurrently, returns `timed_out` + `exit_code = -1`. Tested: timeout while a grandchild holds the pipes, exit codes, missing binary, cwd, large output, non-UTF-8 bytes.
- ✅ SHA-256 (`src/sha256.rs`, std-only, FIPS 180-4): streaming API + file/bytes helpers; FIPS vectors + million-`a` test.
- ✅ Tests: **171 total** — 122 unit (incl. sha256 7, proc 6, workspace 16, locks 5), 2 main, 25 CLI (7 new Phase 3: dirty/untracked overlay, promotion with backup + selection + unsafe path, conflict never clobbered, non-Git cap refusal + in-place opt-in, clean confirmation, cross-directory resume confirmation, project-lock confirmation), 22 mock-server.

### Phase 4 — role policies and Planner — DONE

- ✅ `src/roles.rs`: **hard capability policy** (`RolePolicy::for_role`) — Planner: read/grep/glob/write_plan only, write scope `Plans/` only, no shell/checks/delegation/fetch; Manager: read/grep/glob/verify_diff/run_check/list_checks/delegate_coder only, no writes, checks-only shell, may delegate only to Coder; Coder: read/grep/glob/write/edit/bash/run_check/list_checks/verify_diff only, write scope = task workspace, full workspace shell, cannot spawn or write plans. `effective_tools()` intersects the configured allowlist with the hard set (config can only narrow, never widen).
- ✅ Write-scope checks: `check_write(project_root, workspace_root, rel)` refuses absolute paths and `..` escapes; Planner only `Plans/**`; Coder only inside the task workspace; Manager never. `may_use_tool`, `may_delegate_to`, `may_run_shell`, `may_run_checks` answers for the Phase 5 gate.
- ✅ Instruction loading with defined precedence (lowest → highest): `~/.harness/profiles/AGENTS.md` (shared) → `<project>/AGENTS.md` (project) → `~/.harness/profiles/<ROLE>.md` (role) → generated **Hard boundaries** block (runtime-enforced; cannot be edited away by a profile). `load_role_instructions()` returns sources with origins; `system_prompt()` renders them in order with a precedence header.
- ✅ CLI: `harness roles` (per-role capabilities, configured vs effective tools, instruction sources) and `harness roles show <role> [--project DIR]` (assembled system prompt).
- ✅ Tests: 7 unit tests in `roles.rs` (Planner/Manager/Coder boundaries, `Plans/`-only writes, allowlist cannot widen, precedence order, capability block) + 2 CLI tests. Planner cannot build (`bash`/`run_check` denied), code-edit (`write`/`edit` denied), or spawn (`delegate_coder` denied).

### Phase 5 — tool permissions and MCP — DONE

- ✅ `src/policy.rs` — runtime policy gate (`Policy::check`): every built-in or MCP call is evaluated **before** execution against role capability (hard limit), hard boundaries, the §6 classification table, and session-local `A` approvals. Modes only decide whether a prompt is shown.
  - Shell classifier (`classify_shell`): read-only utilities → `ShellReadOnly`; `sed -i`/mutating forms → `Shell`; git read verbs → `ReadOnly`; git local writes → `WorkspaceGitWrite`; network/package installs → `External`; `git push` → `ExternalDestructive`; `rm -rf /`, `sudo`, `chmod/chown`, `systemctl`, `kill`, `dd/mkfs` → `Destructive`; `git reset/clean/stash/restore/checkout -- . /branch -D` → `ForbiddenGit`. Chained lines take the worst segment.
  - Decisions: `Allow` / `Ask { class, target_key, can_always }` / `Deny { class, reason }`. Hard denies in **all** modes: out-of-bounds writes (Coder outside its workspace, Planner outside `Plans/`, Manager any write), forbidden git, destructive system ops, role capability violations. `A` is never offered for rows 10/13/14/15 (`Decide::Ask.can_always = false`; `persist_always` refuses).
  - `A` target keys: file edit → exact project-relative path; shell → whitespace-normalized command; check → check name; network → host (incl. non-default port); MCP → `server/tool`; promotion → exact path. Persisted session-locally in `approvals.json` via `Policy::with_session_store` (a new session starts without them).
  - `apply_answer` handles `y` (once), `n`, `a` (persist when allowed); `tool_def(tool)` provides JSON-schema tool definitions for every built-in tool.
- ✅ `src/mcp.rs` — `~/.harness/mcp/servers.json` (`mcpServers` / `servers`, stdio `command/args/env`, `url` reported as unsupported in V1, `timeout_seconds`, per-tool `tools` classification map). Stdio JSON-RPC 2.0 client: `initialize`/`notifications/initialized`, `tools/list`, `tools/call` with timeout + cancellation (`CancelFlag` checked every 50 ms), JSON-RPC error surfacing, `drop` kills the server. Classification: config override → `annotations.readOnlyHint` → undeclared (ask in every mode). Wire names `mcp__<server>__<tool>`. `discover_all` collects tools + per-server errors.
- ✅ MCP tools go through the same gate: `Policy::check` handles `mcp_server`/`mcp_tool`/`mcp_class` — undeclared or `write` asks in every mode, declared `read_only` auto in Auto/Non-destructive (ask in Ask first), Planner limited to `read_only` MCP tools, `A` keyed `mcp:<server>/<tool>` + `server/tool`.
- ✅ `src/cancel.rs` — shared cancellation flag for model waits / tool calls / checks.
- ✅ CLI: `harness mcp list [--discover]`.
- ✅ Tests: 13 policy unit tests (classification rows, modes, `A` scoping/persistence, MCP classification, hard denies) + 7 MCP unit tests (config parsing/redaction, stdio handshake/list/call, timeout, cancellation, wire names) + 1 CLI test → **198 total** (146 lib, 2 main, 28 CLI, 22 mock).

### Phase 6 — Coder, Manager, verification — DONE

- ✅ `src/checks.rs` — project-local `harness.toml` `[[checks]]` loading (`load_project_checks`, duplicate names rejected); `run_check` (argv only, timeout, whole process-group kill, cancellation via `CancelFlag`, stdout/stderr tails capped at 4000 chars); `verify_diff(info, baseline, max_lines)` → files added/modified/deleted, `+n/-m` per file, binary detection, unified diff (git `diff HEAD` for worktrees, synthetic for non-git/new files) capped at N lines.
- ✅ `src/tools.rs` — built-in tool executor: `read` (bytes-capped, dir listing, binary notice), `grep` (std-only regex engine: `. ^ $ * + ? | () [] {n,m}` + `\d \w \s`, capped matches), `glob` (`*`, `**`, `?`, `{a,b}`), `write`, `edit` (exact, unique match), `write_plan` (`Plans/` only), `bash` (`sh -c` in the active root, model-specified timeout capped 900 s, cancellation, output tails), `run_check`, `list_checks`, `verify_diff`. Every call goes through `Policy::check` first; `NeedsApproval`/`Denied`/`Error` outcomes are explicit. Path escapes refused (`safe_join`).
- ✅ `src/agent.rs` — shared agent-loop primitives: `Ui` trait (structured events + approval prompts), `call_model` (streaming with retries before output, cancellation, thinking/ツール events), `effective_tool_defs` (role hard set ∩ configured allowlist + permitted MCP tools), `execute_tool_call` (policy gate with interactive `y/n/a` loop, built-in or MCP execution, event logging, delegate hook).
- ✅ `src/orchestrator.rs` — `Orchestrator`: role loops with assembled instructions; **Planner** run (`Plans/`-only writes, written files reported); **Manager → Coder** delegation (`delegate_coder` brief + acceptance criteria verbatim into the Coder prompt; task workspace created/reused); evidence collection after each Coder attempt (diff summary + all configured checks, recorded as `check_start`/`check_result`/`coder_done` events); **repair cap** enforced (`1 + max_repair_cycles` delegations; further attempts return a cap error and the Manager reports `blocked`); **promotion** (`promote_after_solve`): Auto + `auto_promote` applies conflict-free changes, Ask first/Non-destructive prompt per file, conflicts never clobbered; backups via `workspace::promote`; status inference `complete|partial|blocked|awaiting-input` persisted in session meta.
- ✅ CLI: `harness run <planner|manager|coder> <message...> [--session N] [--task NAME] [--yes] [--json]` — text activity view or JSON event lines; project lock held for the run; auto-approve with `--yes`; JSON mode never blocks on stdin.
- ✅ Tests: `tests/orchestrator.rs` 5 end-to-end tests against the mock server (Manager delegates → Coder writes in workspace → check passes → promoted; repair cap stops the loop at 2 delegations and status `blocked`; Coder escape/spawn/`write_plan`/absolute-path writes all denied with no files escaping; Planner writes only `Plans/…` and its request offers only read/grep/glob/write_plan; status inference + evidence rules) + unit tests in `checks.rs` (5), `tools.rs` (6: read/grep/glob, write/edit, bash gate/cancel/timeout, run_check, glob, regex), `agent.rs` (3). **Total: 216 tests** (159 lib, 2 main, 28 CLI, 22 mock, 5 orchestrator).

### Phase 7 — terminal UX and modes — DONE

- ✅ `src/ui.rs` — shared **activity view** (`render_event`): line-based events for delegation briefs + acceptance criteria, concise rationale (assistant text), tool/MCP calls and results (ok/denied/failed), check start/results (status + duration), promotion plans/applied files, capped unified diff previews, retries, workspace/status/grind/goal/cancel lines; `--json` emits one JSON object per event (`event` field + all event fields). Thinking is only ever shown as `[role thinking…]` — raw private reasoning is never displayed. `LineUi` (plain/JSON, used by `harness run`) + `ChannelUi` (worker-thread UI for the REPL) + `approve_interactive` (`y`/`n`/`a` prompt; `a` refused when not offered; JSON mode never blocks on stdin).
- ✅ `src/cancel.rs` — `CancelFlag` extended with a **monotonic deadline** (`Instant::now() + duration`, set once per `/grind` or `/goal` acceptance; `expired()`, `remaining()`, `deadline_kind()`); `parse_duration` accepts `300s`, `5m`, `1h`, `1h30m`, `90m`, `2m30s`; rejects zero, negatives, non-numeric suffixes, unknown units, bare numbers for `/grind` and anything above `limits.max_grind_seconds` (default 24 h); `format_duration` for display.
- ✅ Cancellation propagated end-to-end: `proc::run_with_cancel` kills the whole child process group (setsid) on timeout **or** cancel flag at 10 ms granularity; `CurlHttp::send_streaming_cancel` polls curl's stdout channel every 50 ms and kills curl when the flag fires (even if the server is silent); `ModelClient::chat_stream_events_cancel` clamps the HTTP timeout to the remaining deadline and maps a deadline-induced curl timeout into a clean `Cancelled`. `agent::call_model` treats a cancellation-induced stream error as a clean stop; `checks::run_check` and `tools::do_bash` report `cancelled` status with partial output preserved.
- ✅ `src/repl.rs` — line-oriented interactive session loop (`harness` on a TTY or `harness --repl`): plain text goes to the Manager; commands `/goal [text]` (soft cap `limits.max_goal_minutes`, 0 = unlimited, one deadline), `/grind <duration>` (one monotonic deadline covering model waits, tools, checks and retries; expiry drops the stream, kills subprocesses, preserves the workspace + attempt log, makes no extra model call for a summary), `/plan [text]` (Planner, `Plans/`-only), `/session <n>` (same project root only; never silently redirects), `/sessions`, `/status` (session, mode, agents, deadline remaining, workspace count), `/mode <m>` (session-local), `/cancel`, `/help`, `/quit`. Work runs on a worker thread; the main-thread pump serves approvals and polls a command channel so `/cancel`, `/status` and `/quit` act **while a model call or check is in flight**; elapsed time shown while waiting. Worker errors are reported and the session stays open. Goal is stored in session meta (`note`).
- ✅ CLI: flags-only entry `harness [--mode …] [--session N] [--goal TEXT] [--repl] [--json]` enters the REPL when stdin is a TTY (or `--repl`); non-TTY keeps the status-and-exit behaviour for scripts. `harness run` now uses the shared `LineUi`.
- ✅ Tests: `src/cancel.rs` 3 tests (deadline expiry/clones, duration forms/errors); `src/ui.rs` 2 tests (activity lines never show thinking text; promotion/diff lines); `src/repl.rs` 4 tests (help/status/sessions/quit, bad `/grind` durations, mode + session switch, goal with no agents reports cleanly); `tests/cli.rs` +5 (REPL commands; bad `/grind` durations; `/grind 2s` stops an endless mock stream within seconds with `(stopped: deadline)`; `/cancel` during an in-flight endless stream stops promptly and exactly one model request was made; `/goal` with mock completes with Manager-only tools); `tests/grind_deadline.rs` 2 tests (deadline kills a `sleep 60` check subprocess — pid verified dead — preserves workspace/attempt log and stops in ~3 s; duration normalization `300s` == `5m`, `1h30m` == `90m`, rejections). **Total: 231 tests** (167 lib, 2 main, 33 CLI, 22 mock, 5 orchestrator, 2 grind-deadline).

### Phase 8 — packaging and documentation — DONE

- ✅ **Release artifact** (`scripts/build-release.sh`): runs the tests, `cargo build --release --offline`, stages `harness-v<ver>-<target>.tar.gz` (binary + README + LICENSE + `INSTALL.txt`) and a `.sha256` beside it under `dist/` (git-ignored), and prints the highest `GLIBC_*` symbols required. Built on Debian 12 (glibc 2.36) the binary's maximum requirement is **GLIBC_2.34** → runs unmodified on Debian 12 (2.36) and Debian 13 (2.41); it links only `libc` + `libgcc_s` and has zero external crates.
- ✅ **Install script** (`scripts/install.sh`): from a local tarball (`--from-tarball`, verifies `.sha256`), from a local binary (`--binary`), or from a GitHub Release (`HARNESS_RELEASE=vX` / `--version`, downloading via `curl`, resolving `latest` through the GitHub API, verifying the checksum). Installs to `~/.local/bin` (`--bindir`), prints the version and PATH advice; never touches `~/.harness`.
- ✅ **Release CI** (`.github/workflows/release.yml`): on `v*` tags or `workflow_dispatch` — toolchain info, `cargo test --offline`, `scripts/build-release.sh --out dist --skip-tests`, `objdump -T … | grep GLIBC_` report, `ldd`, install-from-tarball smoke test (`harness init`, `config check`, `--version`, scripted `/help` `/status` `/quit` REPL, `session new`, `workspace create/changes/show` in a temp git repo), then `gh release create`/`upload` with the tarball + checksum.
- ✅ **Skills** (`src/skills.rs`): `~/.harness/Skills/<name>/SKILL.md` (skills.sh layout; optional YAML front-matter `description:`). `list_skills`, `load_skill`, `describe` (front-matter → first body line), `has_scripts` detection, `skills_prompt_block` injected into the assembled role prompt between the role profile and the hard-boundaries block. CLI `harness skills [list|show <name>]`. Skills are instructions only — scripts they carry go through the normal policy gate (flagged `[scripts]`/`[contains extra files/scripts: ask before running them]`).
- ✅ **Documentation**: `docs/user-guide.md` (386 lines) — install, quick start, `~/.harness` layout, configuration + `.env`, endpoint profiles / model clients (protocol table, stripping, retries, timeouts), roles + instruction precedence, permissions (mode table, 15-row classification, hard denials, `A` scope), sessions (cross-directory confirm, lock), skills, MCP (`servers.json`, classification, wire names), task workspaces / promotion / recovery (post-interruption, `workspace list|show|changes|promote`, `clean`), interactive commands (`/goal`, `/grind`, `/plan`, `/session`, `/status`, `/cancel`, …), `harness.toml` checks, activity view + `--json` events, known limitations, troubleshooting. `README.md` updated with the install section, Phase 8 status, CLI additions and links; `LICENSE` (MIT) added.
- ✅ **Tests**: `src/skills.rs` 1 unit test; `tests/cli.rs` +2 (`skills list/show`, catalog in role prompt; release/install scripts executable + `bash -n` + workflow/guide presence and required sections) → **234 total** (168 lib, 2 main, 35 CLI, 22 mock, 5 orchestrator, 2 grind-deadline). Manual verification on Debian 12 (bookworm): release artifact 772K, sha256 printed, tarball install, `harness init`/`config check`/`session new`/`workspace create|changes`/scripted REPL all OK; glibc max 2.34.

## 11. Draft V1 acceptance criteria

- The binary runs on Debian 12 and Debian 13 from the user's current project directory.
- Runtime assets/settings are stored under `~/.harness`; the launch directory is retained as that session's project root.
- Numbered sessions persist and `/session <number>` reopens the selected session with its workspace and event history.
- Each agent can target its own remote Ollama endpoint/model; native `/api` and OpenAI-compatible `/v1` behavior is explicit per profile; `context_limit` is enforced via `options.num_ctx` on native and warned as advisory on openai.
- `.env` values are not committed, displayed, or logged.
- Planner writes only an approved plan under `Plans/` and cannot build, edit code, or spawn.
- Manager delegates to Coder and verifies evidence but cannot edit project files.
- Coder cannot spawn agents or write outside the allowed task workspace.
- Permission modes behave as defined, including for MCP actions; `A` approvals and runtime setting changes are scoped to one numbered session and never alter global defaults or leak to another session. File-edit `A` authorizes only the exact approved path; other tools use the confirmed target keys.
- Pre-existing project changes are preserved; the user can inspect changes before or during promotion according to the selected permission mode.
- `/grind 300s` and `/grind 5m` both use a five-minute monotonic wall-clock budget, including model/tool waits, and stop safely on expiry.
- `/goal` asks for help on its agreed blocker conditions and otherwise proceeds autonomously within policy.
- Agent activity is visible through concise status, tool events, diffs, and verification results.

## 12. Current next step

**All phases 0–8 are complete — V1 is implemented.** Remaining work is maintenance: live-endpoint verification from a machine that can reach the target endpoint (`probes/phase2_smoke.py` via GitHub Actions), Debian 13 verification of the release artifact (same glibc-floor check as Debian 12; CI smoke runs on Ubuntu 24.04), and post-V1 items listed in `docs/user-guide.md` → Known limitations (MCP HTTP/SSE transport, `fetch` tool, interactive `/goal` continuation prompt).
