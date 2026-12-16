# harness

Terminal-first agentic coding harness in Rust (Planner / Manager / Coder) for remote Ollama endpoints, targeting Debian 12 and Debian 13.

## Status

| Phase | State |
|---|---|
| 0 — product and safety contract | ✅ complete (`Plans/phase-0-decisions.md`, endpoint verified in `probes/`) |
| 1 — Rust foundation and persistent config | ✅ implemented: config, env expansion, redaction, logging, `~/.harness` layout, numbered sessions |
| 2 — Ollama clients | ✅ implemented: native `/api/chat` + OpenAI `/v1/chat/completions` clients, streaming, tool calls, thinking stripping, error mapping, timeouts, cancellation, retries, discovery, `harness chat` |
| 3 — sessions and workspace isolation | ✅ implemented: resume context, Git worktree + dirty/untracked overlay, non-Git copy cap + in-place opt-in, baseline/conflict detection, promotion with backup, `harness clean`, project lock |
| 4 — role policies and Planner | ✅ implemented: hard role capability matrix, instruction loading precedence, `harness roles` |
| 5 — tool permissions and MCP | ✅ implemented: policy gate (classification table, modes, session-local `A`), MCP stdio client + `harness mcp list` |
| 6 — Coder/Manager/verification | ✅ implemented: orchestrator (`harness run`), built-in tool executor, checks, repair cap, evidence, promotion |
| 7 — terminal UX and modes | ✅ implemented: full-screen TUI (`--tui`, default on a TTY) and interactive REPL (`--repl`), `/goal`, `/grind <duration>` monotonic deadline, `/plan`, `/session`, `/status`, `/cancel`, `/mode`, `--json` events |
| 8 — packaging and documentation | ✅ implemented: release artifact + install script (`scripts/build-release.sh`, `scripts/install.sh`, `.github/workflows/release.yml`), skills loader, [docs/user-guide.md](docs/user-guide.md) |

**Full user guide: [docs/user-guide.md](docs/user-guide.md)** — install, setup, `.env`, endpoint profiles, roles, permissions, sessions, skills, MCPs, workspace recovery, known limitations. `harness chat` remains the model-client diagnostic path; `harness workspace …` is the workspace CLI.

## Install

```sh
# One-step from source (installs missing prerequisites + rustup, clones, builds, installs to ~/.local/bin):
curl -fsSL https://raw.githubusercontent.com/iPwntUNetwork/harness/main/scripts/install-from-source.sh | bash
# ...or pin a release / branch:
curl -fsSL https://raw.githubusercontent.com/iPwntUNetwork/harness/main/scripts/install-from-source.sh | bash -s -- --version v0.1.1
# From a GitHub Release (downloads the tarball + .sha256, verifies, installs to ~/.local/bin):
HARNESS_RELEASE=v0.1.1 scripts/install.sh
# From a tarball you built locally:
scripts/install.sh --from-tarball dist/harness-v0.1.1-x86_64-unknown-linux-gnu.tar.gz
# From a local binary:
scripts/install.sh --binary target/release/harness
```

`scripts/install-from-source.sh` automates the full build-from-source flow: it checks `git`, `curl`, `python3` and a C compiler (installing the missing ones via `apt-get`, `--skip-deps` to skip), installs Rust via rustup if `cargo` is missing (requires ≥ 1.63), clones the repo into a temp directory, builds the release binary and installs it to `~/.local/bin` (`--bindir DIR` / `HARNESS_BINDIR`). Options: `--version TAG` (default: latest GitHub release), `--branch NAME`, `--repo URL`, `--src-dir DIR`, `--keep-src`. It never touches `~/.harness`; run `harness init` afterwards.

The release tarball (`dist/harness-v<ver>-x86_64-unknown-linux-gnu.tar.gz`) contains the static-ish binary, README and `INSTALL.txt`. Built on Debian 12 it requires **glibc ≥ 2.34** (Debian 12 has 2.36, Debian 13 has 2.41) and the system `curl`. CI (`.github/workflows/release.yml`) runs the tests, builds the artifact, checks `objdump -T … | grep GLIBC_` and smoke-tests the installed binary; pushing a `v*` tag publishes a GitHub Release with the tarball + checksum.

## Build

```sh
cargo build --release      # -> target/release/harness
cargo test                 # 261 tests, std-only (no external crates)
scripts/build-release.sh   # dist/harness-v<ver>-x86_64-unknown-linux-gnu.tar.gz + .sha256
```

The crate has **no external dependencies** — std only. Model calls are executed by spawning the system **`curl`** binary (headers pass through a `0600` temp config file, never argv, so API keys do not appear in the process list). Minimum supported Rust is 1.63 (Debian 12's `rustc`); built and tested with 1.99.

The mock-server integration tests (`tests/ollama_mock.rs`, `tests/cli.rs` chat tests) need `python3` (stdlib only) and `curl`; they start `tests/mock_server.py`, which replays the response shapes recorded from the live endpoint into `tests/fixtures/mock/`.

> Sandbox note: this repo's dev sandbox cannot reach `static.rust-lang.org` or `crates.io`. `scripts/bootstrap-rust.sh` installs a Rust 1.99 toolchain from the npm registry (`@toolchain-bin/*` packages of the official rust-installer artifacts). This is a development-sandbox workaround only; on a normal Debian machine use `rustup` or distro packages.

## CLI (Phases 1–8)

```text
harness [--mode auto|ask|non-destructive] [--session N] [--goal TEXT]
        [--tui | --repl] [--json] [--yes]
                                Open a session (full-screen TUI on a TTY; --repl for
                                the line-oriented loop/scripted input; --json events)
harness                         (on a TTY) same as above: opens the session TUI
harness init                    Create ~/.harness (idempotent; files 0600, dirs 0700)
harness config check            Validate config.toml; print summary (secrets redacted)
harness session new             Create a numbered session for the current directory
harness session list            List saved sessions
harness session show N          Show session metadata and recent events
harness roles [show <role>] [--project DIR]
                                Role capabilities, effective tools, instruction sources
harness mcp list [--discover]   List configured MCP servers (and discovered tools)
harness skills [list|show NAME] List skills under ~/.harness/Skills (SKILL.md)
harness workspace create --session N --task NAME [--in-place]
                                Create an isolated task workspace (Git worktree +
                                dirty/untracked overlay, or non-Git copy; refuses
                                over 2 GB / 50k files and offers --in-place or abort)
harness workspace list [--session N]
harness workspace show --session N --task NAME
harness workspace changes --session N --task NAME
harness workspace promote --session N --task NAME [--all | --file PATH]... [--yes]
                                Apply task changes to the project (conflicts are
                                listed and never clobbered; originals backed up)
harness clean [--session N] [--yes]
                                Prune task workspaces (asks for confirmation)
harness chat <role> <message> [--system TEXT] [--no-stream] [--json]
                                [--demo-tool] [--max-retries N]
                                Send a prompt to an agent's model (streamed by default)
harness version
```

Environment: `HARNESS_HOME` overrides `~/.harness`; `HARNESS_LOG=error|warn|info|debug|trace` (JSON log lines on stderr).

`--session N` from a different directory prints both project roots and requires an explicit `y` (`--yes` skips the prompt; stdin closed/answered `n` → refusal, non-zero exit, no new session, the recorded project root is kept). An existing session's `--mode` change is session-local and never touches global config.

`harness clean` lists the task workspaces and requires confirmation (`y`); it removes only `~/.harness/workspaces/...` (unregistering Git worktrees) and never touches the user's project files.

## Sessions and task workspaces (Phase 3)

- **Sessions**: numbered per `~/.harness/sessions/<n>/` (`meta.json`, `events.jsonl`, `approvals.json`). Resume context: `last_cwd`, `last_opened_at`, retained `workspaces[]`, `baseline` snapshot, pending session-local approvals — shown when a session is opened.
- **Task workspace** `~/.harness/workspaces/<session>/<task>/`:
  - Git project → `git worktree add --detach` (`repo/`) with the user's exact staged index copied over, modified/untracked files overlaid and deleted ones removed; verified by comparing `git status --porcelain -z -uall` against the original. The original project is never stashed/cleaned/reset/checked out.
  - Non-Git project → full symlink-preserving copy; over the cap (`[limits] non_git_max_bytes` 2 GB / `non_git_max_files` 50 000) creation is refused with nothing copied and you must choose `--in-place` (session-scoped edits in the project root; promotion is a no-op; refused for Git projects) or abort.
  - `baseline.json` records SHA-256 content hashes at creation; **task changes** are computed against the baseline, so pre-existing dirty/untracked project state is never mistaken for agent work.
- **Promotion**: `workspace promote` lists changes with `+added/-deleted` stats and conflicts. Files whose original changed since the baseline are **conflicts** and are never overwritten; `--all`/`--yes` applies non-conflicting files, `--file PATH` selects exact paths (`..`/absolute refused), otherwise an interactive `y/N/a` prompt runs per file. Overwritten originals are backed up under `<task>/backup/<n>/`; after a successful apply the baseline advances for the applied files (promotion is idempotent, later edits diff cleanly).
- **Retention / clean**: workspaces are kept until `harness clean` (confirmation required).
- **Project lock**: `~/.harness/locks/<sha256(canonical-root)[..16]>.lock`; a live session on the same project triggers a warning and requires confirmation before a second session opens; stale (dead pid/corrupt) locks are taken over silently; released when the process exits.
- **Subprocess helper** (`src/proc.rs`): timeouts kill the whole process group (`setsid` + `kill(-pgid, SIGKILL)`), so grandchildren cannot hang the harness.

## Configuration (`~/.harness/config.toml`)

TOML, with `${VAR}` / `${VAR:-default}` expansion from the environment and `~/.harness/.env` (the `.env` file must be `0600` or the harness refuses to load it). See `harness init` output or `src/paths.rs` for the annotated default file. Key sections:

- `[general]` — default protocol (`native` | `openai`), default permission mode, request timeout.
- `[permissions]` — non-destructive policy switches, `auto_promote` (Option A), `destructive_git_policy`.
- `[limits]` — repair-cycle cap (3), `/goal` soft cap (120 min), `/grind` ceiling (24h), non-Git copy caps.
- `[[checks]]` — verification checks (usually also/instead in the project's `harness.toml`).
- `[agents.planner|manager|coder]` — `base_url`, `protocol`, `model`, `temperature`, `context_limit`, `max_output_tokens`, `request_timeout_seconds`, `api_key`, `tool_allowlist`, `enabled`.

`context_limit` is enforced only with `protocol = "native"` (`options.num_ctx`); with `openai` it is advisory and a warning is printed.

```toml
[agents.coder]
base_url = "http://localhost:11434"
protocol = "native"
model = "qwen3-coder:30b"
temperature = 0.2
context_limit = 32768
api_key = "${HARNESS_API_KEY}"
```

## Model clients (Phase 2)

Each agent (`planner` / `manager` / `coder`) talks to its own endpoint with its own `protocol`, `model`, `temperature`, `context_limit`, `max_output_tokens`, `request_timeout_seconds` and optional `api_key`. Both Ollama wire surfaces are implemented behind one protocol-neutral client (`src/client.rs`, transport in `src/http.rs`):

| | native `/api/chat` | openai `/v1/chat/completions` |
|---|---|---|
| Streaming | NDJSON lines, terminal `done:true` | SSE `data: …` chunks, `data: [DONE]` (usage chunk handled) |
| Tool-call arguments | JSON **object** | JSON **string** (normalized to an object; split fragments reassembled) |
| Tool result message | `tool_name` | `tool_call_id` |
| Private reasoning | `message.thinking` | `delta/message.reasoning` |
| Context window | `options.num_ctx` honored | ignored (advisory warning at config load) |
| Output cap | `options.num_predict` | `max_tokens` |

- **Thinking is stripped.** Private reasoning text is never surfaced: responses carry only `thought: bool` and `thought_chars`; `harness chat` prints `[thinking…]` once and `note: private reasoning omitted (N chars)` at the end.
- **Truncation warning.** `finish_reason`/`done_reason = "length"` prints a warning to stderr.
- **Error mapping** (`ChatError`): `404` → `ModelNotFound` (fail fast); `400 "does not support tools"` → `ToolsUnsupported` (config error, fail fast); `401/403` → `Auth`; `429/5xx` → `Server` (retryable); connection/DNS/TLS/dropped stream → `Network` (retryable); timeout → `Timeout` (retryable); `Cancelled`; local transport problems → `Client` (not retryable).
- **Retries.** `RetryPolicy` (default 2 retries, 1s → 2s → … capped at 15s) applies only to retryable errors. Streaming retries happen only before any output has been produced; `harness chat` accepts `--max-retries N`.
- **Timeouts.** Per-request `--max-time` = agent `request_timeout_seconds` (default 600 s, `[general].request_timeout_seconds` is the fallback); connect timeout ≤ 15 s.
- **Cancellation.** The streaming callback returning `false` kills the `curl` child (dropping the connection cancels generation server-side) and returns `ChatError::Cancelled`.
- **Discovery.** Native `/api/tags` + `/api/show` (`capabilities`: `completion`, `tools`, `thinking`); OpenAI `/v1/models`.
- **Secrets.** `api_key` goes in an `Authorization: Bearer` header (never the URL/body), passed via a `0600` temp curl config file removed after the call; outputs are redacted.

Live verification: `probes/phase2_smoke.py` runs the compiled binary against the real endpoint from a GitHub Actions runner (`.github/workflows/phase2-smoke.yml`); results are committed under `probes/results/`.

## Security properties (Phase 1)

- `.env` must be owner-only; group/other bits are rejected with a `chmod 600` hint.
- Secrets registered from `.env` sensitive names (`*_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, …) and `api_key` config values are redacted (`[REDACTED]`) in all output, logs, session `meta.json`, `events.jsonl` and `approvals.json`; `Bearer <token>` sequences are scrubbed even when unregistered.
- Session-local approvals (`A`) are stored in `sessions/<n>/approvals.json` keyed by `(tool, target)`; they never touch global config and never apply to other sessions.
- Logs are JSON lines on stderr (`ts`, `level`, `event`, …), redacted.

## Repository layout

```text
Plans/        living build plan + verified Phase 0 decisions
probes/       endpoint probe scripts + committed results (run via GitHub Actions)
scripts/      bootstrap-rust.sh (sandbox toolchain), build-release.sh, install.sh
docs/         user guide (docs/user-guide.md)
src/          harness library + binary (agent, cancel, checks, client, config, http, locks,
              mcp, orchestrator, policy, repl, roles, session, skills, tools, ui, workspace, …)
tests/        CLI integration tests, model-client mock-server tests (mock_server.py),
              fixtures/mock/ (response shapes replayed from probes/results/)
```
