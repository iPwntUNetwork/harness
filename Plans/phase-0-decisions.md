# Phase 0 Decisions — Agentic Coding Harness

> **Status:** **All confirmed 2026-12-15** — including §C6/§H.3 (Option A: auto-promote under Auto approval; conflicts prompt). Confirmed decisions merged into `Plans/agentic-coding-harness-build-plan.md` §2–§7.
> **Date:** 2026-12-15
> **Companion to:** `Plans/agentic-coding-harness-build-plan.md`
> **Verified evidence:** `probes/results/` (raw probe output from the live endpoint)

This document closes out Phase 0. Section A is **verified fact** (probed against the live endpoint). Sections C–G were proposals, all **confirmed** by the user on 2026-12-15 (status table in section H) and merged into `Plans/agentic-coding-harness-build-plan.md` §2–§7.

---

## A. Ollama endpoint contract (VERIFIED)

Probed against `https://ruths-mac-studio-1.tailbc8eba.ts.net` (Ollama **0.40.10**, Tailscale host, no auth required). Raw outputs in `probes/results/`.

### A.1 Surfaces and paths

Both API styles are live on the same base URL:

| Surface | Paths | Notes |
|---|---|---|
| OpenAI-compatible | `POST /v1/chat/completions`, `GET /v1/models` | Standard shapes + a few Ollama extensions (below) |
| Native Ollama | `POST /api/chat`, `GET /api/tags`, `GET /api/version`, `POST /api/show`, `GET /api/ps`, `POST /api/generate` | Needed for per-agent context limits (A.5) |

Base URL is the scheme+host (+ optional port) of the endpoint; the protocol style is selected **per agent** in config (`protocol = "native" | "openai"`), because the two surfaces differ in behavior (A.5).

### A.2 Auth

- No auth is required. A bogus `Authorization: Bearer totally-bogus-key` header is **accepted with HTTP 200** on both surfaces.
- Therefore: `API_KEY` is optional. The client may send `Authorization: Bearer <key>` when a key is configured (for other deployments that do enforce it), but the harness must never assume auth protects anything, and must still redact keys from all logs/UI/session files.

### A.3 OpenAI-compatible surface — verified shapes

Non-streaming `POST /v1/chat/completions` response:
```json
{
  "id": "chatcmpl-929",
  "object": "chat.completion",
  "model": "mistral:7b",
  "usage": {"prompt_tokens": 13, "prompt_tokens_details": {"cached_tokens": 0},
            "completion_tokens": 8, "total_tokens": 21},
  "choices": [{
    "index": 0,
    "finish_reason": "stop",            // "stop" | "length" | "tool_calls"
    "message": {"role": "assistant", "content": "..."}   // see extensions below
  }]
}
```
Extensions/quirks the client must handle:
- **Thinking models** (e.g. `qwen3:30b`): the reply's `message` contains a non-standard **`reasoning`** string alongside `content`. Treat `reasoning` as private; never display it in the activity view.
- **Tool calls**: `message.tool_calls[]` = `{id, index, type: "function", function: {name, arguments}}` where `arguments` is a **JSON-encoded string**. `finish_reason` is `"tool_calls"`. Sending the assistant message back with its `tool_calls` + `{"role":"tool","tool_call_id":…,"content":…}` messages continues the loop correctly (verified end-to-end).
- **Streaming**: SSE lines `data: {chunk}`; chunks carry `choices[0].delta` with incremental `content`, `reasoning` (thinking models), or a complete `tool_calls[]` entry in one delta; a final `delta:{}` chunk carries `finish_reason`; a usage chunk with `choices: []` and `usage` + `timings` follows; stream ends with `data: [DONE]` (verified present). `stream_options: {include_usage: true}` works.
- `response_format: {"type": "json_object"}` is honored (verified valid JSON out).
- `stop: ["..."]` and `seed` are accepted (verified: stop sequence cut the output).
- `max_tokens` maps to generation limit; `temperature` works.
- `think: false` is **ignored** on this surface (thinking model still emits `reasoning`).
- **`num_ctx` is ignored on this surface**, whether placed in `options.num_ctx` or top-level (A.5).
- Errors: `404` for unknown model with `{"error":{"message":"model 'x' not found","type":"not_found_error","param":null,"code":null}}`; `400` when tools are passed to a non-tool model: `{"error":{"message":"… does not support tools","type":"invalid_request_error",…}}`.

### A.4 Native surface — verified shapes

Non-streaming `POST /api/chat` response:
```json
{
  "model": "mistral:7b",
  "created_at": "2026-12-15T04:21:39.449517Z",
  "message": {"role": "assistant", "content": "..."},
  "done": true,
  "done_reason": "stop",               // "stop" | "length"
  "total_duration": 224543583, "load_duration": 16542208,
  "prompt_eval_count": 13, "prompt_eval_cached_count": 12,
  "prompt_eval_duration": 33920000, "eval_count": 8, "eval_duration": 162657000
}
```
Verified specifics:
- **Tool calls**: `message.tool_calls[]` = `{id, function: {index, name, arguments}}` where `arguments` is a **JSON object** (not a string). Tool results are sent back as `{"role": "tool", "tool_name": "<name>", "content": "..."}` and the loop works end-to-end. `done_reason` stays `"stop"` for tool calls.
- **Streaming**: NDJSON lines (one JSON object per line, no `data:` prefix, **no `[DONE]` sentinel**). Each line has `message: {role, content, thinking?, tool_calls?}` and `done: false`; the last line has `done: true` with the stats fields. Tool calls arrive complete in one line; thinking arrives as incremental `message.thinking` deltas.
- **Thinking models**: `message.thinking` holds the private reasoning stream; `message.content` holds the visible answer. `"think": false` removes the `thinking` field — but for `qwen3:30b` the model then emits its reasoning inline in `content` instead (it does not stop thinking; verified). Treat `think` as a formatting switch, not a speed switch.
- `options`: `temperature`, `num_predict` (max output tokens), **`num_ctx` (context window — honored, see A.5)**, `seed` all accepted. Top-level `keep_alive` and `format: "json"` accepted (`format: "json"` verified valid JSON out).
- Errors: `404` `{"error":"model 'x' not found"}`; `400` `{"error":"… does not support tools"}`.

### A.5 Context limit — the key asymmetry (drives the protocol choice)

Per-agent context limit is a confirmed requirement. Probe evidence (`probes/results/extra2_num_ctx_attribution.txt`, read back via `/api/ps`):

| Mechanism | Runtime `context_length` |
|---|---|
| native `/api/chat` with `options: {num_ctx: 8192}` | **8192** ✅ honored |
| OpenAI `/v1/chat/completions` with `options: {num_ctx: 8192}` | 32768 (model max — ignored) ❌ |
| OpenAI `/v1/chat/completions` with top-level `num_ctx: 8192` | 32768 (ignored) ❌ |
| no num_ctx (baseline) | 32768 (model max; loaded 22 GB VRAM for mistral:7b) |

**Consequence:** an agent's `context_limit` can only be enforced on the **native** surface. Recommended rule: `protocol = "native"` is the default for all roles (it also supports thinking control and keep-alive cleanly); `protocol = "openai"` is available for OpenAI-compatible endpoints that lack `/api/chat`, accepting that `context_limit` is advisory there (log a startup warning when `context_limit` is set with `protocol = "openai"`). Also: setting `num_ctx` keeps server VRAM sane (8.9 GB vs 22.4 GB for mistral at 32k), so the client should always send `num_ctx` on native when the agent has a context limit configured.

### A.6 Model inventory (from `/api/tags`, `/api/show` — `probes/results/extra3_show_templates.json`)

| Model | Tools | Thinking | Arch / ctx | Notable defaults | Suggested role |
|---|---|---|---|---|---|
| `qwen3-coder:30b` | ✅ | – | qwen3moe 30.5B / 262144 | temp 0.7, top_p 0.8 | **Coder** |
| `krave-coder:latest` | ✅ | – | qwen3moe (qwen3-coder tuned) | `num_ctx 32768`, `num_predict 4096`, temp 0.15 | Coder alt |
| `qwen3:30b` | ✅ | ✅ | qwen3moe 30.5B / 262144 | temp 0.6 | **Manager / Planner** (thinking) |
| `devstral:24b` | ✅ | – | llama 23.6B / 131072 | – | Manager/Planner alt (faster, no thinking) |
| `proteus-devstral:latest` | ✅ | – | llama (devstral tuned) | `num_ctx 16384`, temp 0.1 | Coder/Manager alt |
| `huihui_ai/qwen3-abliterated:14b` | ✅ | ✅ | qwen3 14.8B / 40960 | temp 0.6 | smaller thinking option |
| `whiterabbitneo-v3-7b:latest` (+ `WhiteRabbitNeo/…`) | ✅ | – | qwen2 7.6B / 32768 | – | small tools-capable option |
| `mistral:7b` | ✅ | – | llama 7.2B / 32768 | – | fast smoke tests / fallback |
| `llama2-uncensored`, `dolphin-mistral`, `neuraldaredevil-8b-*` | ❌ | – | 7–8B | completion-only | not usable for tool roles |

Timing observed (cold loads included): `qwen3-coder:30b` tool call 106 s cold, 7–14 s warm on native; `qwen3:30b` trivial arithmetic with thinking 48 s (native) / 183 s (OpenAI), thinking off still 17.7 s at `num_predict 200`. **Implication:** generous per-request timeouts (default ≥ 10 min) and streaming for all calls; the UI must show elapsed time so long first-token waits are visible.

### A.7 Client requirements derived from the probes

1. Two adapters (`NativeClient`, `OpenAiClient`) sharing one internal `ChatRequest/ChatResponse/ToolCall/Done` model; streaming is the primary path; non-streaming kept for checks/tests.
2. Accumulate streamed deltas into full content, tool calls, and stats. Native: split NDJSON by line, stop on `done: true`. OpenAI: strip `data: `, stop on `[DONE]`, handle the usage chunk with `choices: []`.
3. Normalize tool-call `arguments` (JSON object on native, JSON string on OpenAI) into one internal JSON value; serialize back per surface.
4. Drop `reasoning`/`thinking` from any displayed output; keep only a length/boolean signal ("thought for N chars") if useful.
5. Map `finish_reason`/`done_reason` (`stop`/`length`/`tool_calls`) and surface `length` as a truncation warning.
6. Error mapping: 404 → `ModelNotFound` (fail fast, don't retry); 400 "does not support tools" → `ToolsUnsupported` (config error, fail fast); network/timeout/5xx → retry/backoff per existing conventions.
7. Timeouts: per-request wall-clock timeout configurable per agent (default 600 s), cancellation via disconnect (dropping the SSE/NDJSON connection cancels generation server-side — verified: truncating the stream stops output).

---

## B. Proposed defaults for this endpoint

```toml
# ~/.harness/config.toml (excerpt — proposal)
[agents.coder]
base_url   = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
protocol   = "native"          # "native" | "openai"
model      = "qwen3-coder:30b"
temperature = 0.2
context_limit = 32768          # sent as options.num_ctx on native
tool_allowlist = ["read", "write", "edit", "grep", "glob", "bash", "run_check"]

[agents.manager]
base_url   = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
protocol   = "native"
model      = "qwen3:30b"       # thinking model; strip `thinking` from display
temperature = 0.3
context_limit = 16384
tool_allowlist = ["read", "grep", "glob", "verify_diff", "run_check", "delegate_coder"]

[agents.planner]
base_url   = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
protocol   = "native"
model      = "qwen3:30b"       # or devstral:24b if latency matters more than thinking
temperature = 0.4
context_limit = 16384
tool_allowlist = ["read", "grep", "glob", "write_plan"]
```

Alternates: Manager/Planner on `devstral:24b` if `qwen3:30b` thinking latency is unacceptable; Coder on `krave-coder:latest` (tuned defaults) or `proteus-devstral:latest`.

---

## C. Workspace protection (PROPOSED)

1. **Project root** = canonical path of the launch directory; stored in session metadata. Never silently changed.
2. **Task workspace** = `~/.harness/workspaces/<session>/<task>/`. Created per Coder task (and per verification run).
3. **Git projects** (has `.git` at launch root):
   - `git -C <root> worktree add --detach <workspace>/repo HEAD` (isolated checkout; original index/worktree untouched).
   - Overlay the user's current on-disk state: enumerate modified/untracked files with `git -C <root> status --porcelain -z` and copy those files (including deletions recorded in the status) into the task workspace. Result: the task workspace starts as an exact copy of what the user sees in their directory, including dirty and untracked files, without touching the original.
   - Verify the overlay: compare `git status --porcelain -z` of task workspace to the original's; mismatch → abort task with a clear error (never proceed on an unverified copy).
   - Never run stash/clean/reset/checkout against the user's directory. Destructive git ops are denied in all modes by default (see E.3).
4. **Non-Git projects**: default is to copy the directory tree (excluding `~/.harness`-like harness artifacts; no other exclusions in V1) into the task workspace and run there. If the tree exceeds a configurable size cap (proposal: 2 GB or 50 000 files), refuse to auto-copy and offer two explicit choices: (a) user opts into **in-place mode** for that session (Coder edits the project directly; still no destructive ops; promotion step is a no-op), or (b) abort. In-place mode is never the silent default.
5. **Retention**: task workspaces are kept after success, failure, timeout, and cancellation, so `/session <n>` can inspect/resume. A `harness clean` command (later) prunes old workspace dirs with confirmation.
6. **Promotion** (harness owns it; Manager never triggers file writes):
   - Compute the task diff vs the baseline snapshot (in the workspace).
   - In **Auto approval** *(confirmed — Option A)*: apply automatically after verification passes, using patch-apply with a 3-way/context check; if the original changed since baseline for any affected file/hunk, do NOT clobber — mark conflict and ask the user. A pre-write backup of any overwritten file is kept under `<task>/backup/`.
   - In **Ask first**: show the diff summary + per-file list, ask `Y/N/A` per file (A = exact path, session-scoped).
   - In **Non-destructive**: promotion is a write to the user's real project → always ask (same per-file prompt as Ask first), since it can overwrite existing files.
   - Non-Git / new files: copy with a pre-write backup of any overwritten file kept under `~/.harness/workspaces/<session>/<task>/backup/`.
7. **Baseline record**: store `{project_root, head_commit (if git), file list + hashes of changed/untracked files, timestamp}` with the session so conflict detection is possible later.

**Decision needed:** C1–C3, C4 (size cap / in-place opt-in), C6 (auto-promote under Auto approval?).

---

## D. Manager verification contract (PROPOSED)

1. **Acceptance criteria** live in the task brief created by the Manager; the harness passes them verbatim into the Coder's task and into the verifier's report.
2. **Configured checks** are user-defined in project-local `harness.toml` at the project root (new file, part of V1 spec):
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
   Only checks defined here are runnable by anyone. V1 does **not** allow the Manager (or Coder) to invent arbitrary verification commands; if no checks are configured, verification is diff-inspection only and the Manager must report `unverified` when the criteria need execution evidence.
3. **Verifier tools** exposed to the Manager (read-only, run in the task workspace):
   - `verify_diff` → structured summary: files added/modified/deleted, `+n/-m` per file, full unified diff capped at N lines.
   - `run_check(<name>)` → runs one configured check in the workspace; returns `{exit_code, duration_s, stdout_tail, stderr_tail, truncated}`; no shell interpolation beyond the configured argv.
   - `list_checks` → names + commands.
   The Manager has **no** write tool; it cannot modify the workspace or original project.
4. **Loop**: Manager → `delegate_coder(brief)` → Coder works in workspace → verifier evidence collected by harness → Manager judges against criteria → accept, or reissue a **focused** task quoting the failing check output; cap = `max_repair_cycles` (proposal default 3). At cap or blocked → report `blocked` with evidence.
5. **Evidence is recorded** in the session event log (diff summary, check exit codes/output tails, durations) so `/session <n>` and audit can show how completion was decided.

**Decision needed:** D2 (`harness.toml` project-local check config) and D4 (max repair cycles default).

---

## E. Permission classifier & `A` scope (PROPOSED)

### E.1 Mode semantics (unchanged from plan)

Role capabilities and workspace boundaries are hard limits in every mode. Modes only control whether a confirmation prompt is shown.

### E.2 Action classification table (Non-destructive mode)

| # | Action | Class | Non-destructive behavior |
|---|---|---|---|
| 1 | Read/list/search files, `git status/diff/log/show` inside workspace or project (read-only) | read-only | auto |
| 2 | Create/edit files inside the isolated task workspace | workspace-write | auto (original project untouched; promotion is the gate) |
| 3 | Delete/rename/move files inside the task workspace | workspace-write-destructive | **ask** |
| 4 | Run a configured check (`run_check`) or test/build command from the project's check list | check-run | auto |
| 5 | Run a non-configured shell command classified read-only (e.g. `ls`, `cat`, `grep`, `wc`, `find -name`) inside workspace | shell-readonly | auto |
| 6 | Run any other shell command | shell | **ask** |
| 7 | Git write ops inside the task workspace (`add`, `commit`, `branch`, `tag` locally) | workspace-write | auto |
| 8 | Network access: `curl/wget`, package installs (`apt`, `pip`, `npm install`, `cargo add`), anything fetching from the network | external | **ask** |
| 9 | Remote git writes: `git push`, force-push, tag push | external-destructive | **ask** (force-push = destructive; denied unless explicitly approved per call) |
| 10 | Deploy/publish/release commands | external-destructive | **ask** (never auto) |
| 11 | MCP tool call — default classification | depends on MCP tool declaration (`read_only`, `write`, `external`); default **ask** if undeclared | ask auto only if declared `read_only` |
| 12 | Promote/apply changes to the user's project | promotion | **ask** (per-file Y/N/A) |
| 13 | Write outside the task workspace (home dir, `/etc`, other projects) | out-of-bounds | **deny** (hard boundary, not a prompt) |
| 14 | Destructive system ops (`rm -rf /`-style, `chmod/chown` outside workspace, `systemctl`, `kill` of foreign processes) | destructive | **deny** by default; never auto in any mode |
| 15 | `git reset --hard`, `git clean -[fdx]`, `git checkout -- .`, `git restore .`, `git stash`, `git branch -D`, history rewrites | forbidden-git | **deny** in all modes by default (policy override requires explicit config) |

### E.3 Hard denials (all modes, including Auto approval)

- Any write outside the task workspace and `~/.harness`.
- The forbidden-git list (E.2 #15) against the original project; in the task workspace, `reset/clean/stash` are also denied in V1 (the workspace is disposable; no need).
- Reading/printing secret values (`.env` contents are redacted wherever logged/displayed; tools may not exfiltrate them over the network).
- Role capability violations (Manager writes, Coder spawning, Planner writing outside `Plans/`).

### E.4 `A` (always) scope

Confirmed: file-edit `A` = exact path, session-local, never global. Proposal for non-file tools:

- **`A` applies to (tool + normalized target) for the current session only**, where the target key is:
  - file edits: the exact path;
  - shell: the exact command string (normalized whitespace);
  - configured checks: the check name;
  - network: the host (not the full URL);
  - MCP: `server/tool`;
  - git-write in workspace: the git subcommand (`add`, `commit`, …) scoped to the task workspace;
  - promotion: the exact file path.
- `A` is stored in the session record (so resumption keeps it) and never written to global config; new sessions start without it.
- `A` is never offered for rows #10, #13, #14, #15 (external-destructive/deploy, out-of-bounds, destructive, forbidden-git) — those stay per-call or denied.

**Decision needed:** E.2 classification rows (especially #2 "edits in isolated workspace are auto in non-destructive") and E.4 target keys.

---

## F. Modes, sessions, and resume (PROPOSED)

### F.1 `/grind <duration>`

- Accept `N` + unit `s|m|h` (e.g. `300s`, `5m`, `1h`) and compound forms (`1h30m`, `90m` = accepted, normalizes to seconds). Reject zero, negatives, non-numeric suffixes, and durations > 24 h with a clear error.
- Single monotonic deadline from command acceptance (`Instant::now() + duration`). Model/API waits, tool execution, verification, and retries all count. At expiry: stop scheduling, cancel in-flight HTTP requests (drop the stream) and kill any running check subprocess, keep the workspace + attempt log, print a partial-result summary without making another model call.

### F.2 `/goal`

- Autonomous within policy until: verified success; permission required (prompt); or **stuck** defined as:
  1. `max_repair_cycles` (default 3) consecutive Coder attempts on the same task produce no new diff and the same failing check, or
  2. verifier says `blocked`/`unverified` and no configured check can advance it, or
  3. a required credential/input is missing.
- Soft resource cap: proposal `max_goal_minutes = 120` (configurable; 0 = unlimited), checked at the same monotonic points as `/grind`; on hitting it, preserve state and ask the user whether to continue.
- Permission/safety rules remain hard limits regardless of mode.

### F.3 Sessions

- IDs allocated globally starting at 1, stored under `~/.harness/sessions/<n>/` (`meta.json`, `events.jsonl`, `approvals.json`, `workspace/` path refs).
- `/session <n>` restores project root, modes, session-local overrides and approvals, and the workspace refs. If cwd ≠ recorded project root, print both paths and require explicit `y` before opening; never silently redirect. On open, show a summary (status: complete/partial/blocked/awaiting input; last activity; pending approvals) before continuing.
- Runtime setting changes and `A` approvals are saved only in that session record. New sessions start from global defaults.

**Decision needed:** F.2 defaults (repair cycles, goal time cap).

---

## G. Remaining V1 engineering choices (PROPOSED)

| Topic | Proposal |
|---|---|
| Config format | TOML (`~/.harness/config.toml`), env-var expansion `${VAR}`, `.env` loader (owner-only perms), redaction filter on all log/UI/session output. No new dependencies beyond what's needed; serde-based. |
| Terminal UX | V1 = line-oriented interactive CLI (prompt loop) with streamed event lines; approval prompts inline `[Y/N/A]`; `--json` event stream option for tests. TUI (ratatui) deferred post-V1. |
| Skills | `~/.harness/Skills/<skill-name>/SKILL.md` (skills.sh layout); skill = markdown instructions; skills containing scripts require ask-first in Non-destructive mode. |
| MCP | `~/.harness/mcp/servers.json` (standard MCP server config: command/args/env or url); each tool declares or defaults to ask; MCP calls go through the same policy gate. |
| Binary/distribution | `cargo build --release` static-ish binary for `x86_64-unknown-linux-gnu`, target Debian 12 (glibc ≥ 2.36) verified on Debian 13; GitHub Releases artifact + install script; `--version`/`--check-update` later. |
| Concurrency | One Coder task at a time per session; one session may hold the project lock `~/.harness/locks/<hash-of-project-root>.lock`; a second session against the same project warns and requires confirmation. |
| CLI commands | `harness [--mode ...] [--session N]`, `/goal`, `/grind <dur>`, `/session <n>`, `/plan`, `/status`, `/cancel`, `/help`, `/sessions`; plus `harness clean` for workspace pruning. |

**Decision needed:** G rows you care about (config TOML, CLI-not-TUI, skills/MCP layout, distribution).

---

## H. Decision status (updated 2026-12-15)

| # | Topic | Status |
|---|---|---|
| 1 | A/B — endpoint contract + role→model defaults | ✅ CONFIRMED |
| 2 | C — workspace protection (worktree + overlay, non-Git copy/opt-in, conflict detection) | ✅ CONFIRMED |
| 3 | C6 — promotion under Auto approval: **Option A — auto-promote after verification; conflicts always prompt** | ✅ CONFIRMED |
| 4 | D — verification via `harness.toml` checks only, max 3 repair cycles | ✅ CONFIRMED |
| 5 | E — classification table + `A` target keys | ✅ CONFIRMED |
| 6 | F — `/grind` compound durations max 24h; `/goal` stuck rules + soft 120 min cap | ✅ CONFIRMED |
| 7 | G — TOML config, line CLI (no TUI in V1), `Skills/<name>/SKILL.md`, `mcp/servers.json`, GitHub Releases binary | ✅ CONFIRMED |

### Question 3 — resolved (Option A confirmed 2026-12-15)

**Decision: Option A — auto-promote.** In Auto approval mode, after verification passes the harness applies the verified diff to the user's project automatically, without prompting. If the original project changed since the baseline for any affected file/hunk, the harness stops, shows the conflict, and asks instead of overwriting. A backup of any overwritten file is kept. Ask first and Non-destructive modes continue to prompt per file (`Y/N/A`, `A` = exact path, session-scoped).

Original explanation for reference:

When work happens in the isolated task workspace, the Coder's edits never touch the user's real project directory until **promotion** applies the diff back. The question is only about what happens in **Auto approval mode** *after* the Manager has accepted the work:

- **Option A — auto-promote:** apply the verified diff to the user's project automatically, without asking. Only conflicts prompt (if the user changed an affected file since the baseline, the harness stops and asks instead of overwriting). Rationale: Auto approval means the user already opted into no per-action prompts, and verification passed.
- **Option B — always ask once at promotion:** even in Auto approval, show the diff summary and ask once before touching the real project (per-file `Y/N/A`, same as Ask first). Rationale: the isolated workspace is a sandbox, and writes to the real project are a separate, higher-stakes event — this is the only moment the user's actual files change.

(`A` at promotion stays path-scoped and session-only in either option.)
