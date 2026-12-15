# harness

Terminal-first agentic coding harness in Rust (Planner / Manager / Coder) for remote Ollama endpoints, targeting Debian 12 and Debian 13.

## Status

| Phase | State |
|---|---|
| 0 — product and safety contract | ✅ complete (`Plans/phase-0-decisions.md`, endpoint verified in `probes/`) |
| 1 — Rust foundation and persistent config | ✅ implemented: config, env expansion, redaction, logging, `~/.harness` layout, numbered sessions |
| 2 — Ollama clients | ✅ implemented: native `/api/chat` + OpenAI `/v1/chat/completions` clients, streaming, tool calls, thinking stripping, error mapping, timeouts, cancellation, retries, discovery, `harness chat` |
| 3+ — workspace isolation, roles, permissions, MCP, modes, packaging | planned (`Plans/agentic-coding-harness-build-plan.md`) |

No orchestration, workspace isolation, tool execution, or interactive loop exists yet — `harness chat` is the Phase 2 model-client smoke path.

## Build

```sh
cargo build --release      # -> target/release/harness
cargo test                 # 130 tests, std-only (no external crates)
```

The crate has **no external dependencies** — std only. Model calls are executed by spawning the system **`curl`** binary (headers pass through a `0600` temp config file, never argv, so API keys do not appear in the process list). Minimum supported Rust is 1.63 (Debian 12's `rustc`); built and tested with 1.99.

The mock-server integration tests (`tests/ollama_mock.rs`, `tests/cli.rs` chat tests) need `python3` (stdlib only) and `curl`; they start `tests/mock_server.py`, which replays the response shapes recorded from the live endpoint into `tests/fixtures/mock/`.

> Sandbox note: this repo's dev sandbox cannot reach `static.rust-lang.org` or `crates.io`. `scripts/bootstrap-rust.sh` installs a Rust 1.99 toolchain from the npm registry (`@toolchain-bin/*` packages of the official rust-installer artifacts). This is a development-sandbox workaround only; on a normal Debian machine use `rustup` or distro packages.

## CLI (Phases 1–2)

```text
harness [--mode auto|ask|non-destructive] [--session N] [--goal TEXT]
harness init                    Create ~/.harness (idempotent; files 0600, dirs 0700)
harness config check            Validate config.toml; print summary (secrets redacted)
harness session new             Create a numbered session for the current directory
harness session list            List saved sessions
harness session show N          Show session metadata and recent events
harness chat <role> <message> [--system TEXT] [--no-stream] [--json]
                                [--demo-tool] [--max-retries N]
                                Send a prompt to an agent's model (streamed by default)
harness version
```

Environment: `HARNESS_HOME` overrides `~/.harness`; `HARNESS_LOG=error|warn|info|debug|trace` (JSON log lines on stderr).

`--session N` refuses to open a session from a different directory (prints both project roots); an existing session's `--mode` change is session-local and never touches global config.

## Configuration (`~/.harness/config.toml`)

TOML, with `${VAR}` / `${VAR:-default}` expansion from the environment and `~/.harness/.env` (the `.env` file must be `0600` or the harness refuses to load it). See `harness init` output or `src/paths.rs` for the annotated default file. Key sections:

- `[general]` — default protocol (`native` | `openai`), default permission mode, request timeout.
- `[permissions]` — non-destructive policy switches, `auto_promote` (Option A), `destructive_git_policy`.
- `[limits]` — repair-cycle cap (3), `/goal` soft cap (120 min), `/grind` ceiling (24h), non-Git copy caps.
- `[[checks]]` — verification checks (usually also/instead in the project's `harness.toml`).
- `[agents.planner|manager|coder]` — `base_url`, `protocol`, `model`, `temperature`, `context_limit`, `max_output_tokens`, `request_timeout_seconds`, `api_key`, `tool_allowlist`, `enabled`.

Endpoint facts for the current target (`https://ruths-mac-studio-1.tailbc8eba.ts.net`, Ollama 0.40.10) are documented in `Plans/phase-0-decisions.md` §A. `context_limit` is enforced only with `protocol = "native"` (`options.num_ctx`); with `openai` it is advisory and a warning is printed.

```toml
[agents.coder]
base_url = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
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
scripts/      sandbox dev helpers (Rust bootstrap)
src/          harness library + binary
tests/        CLI integration tests, model-client mock-server tests (mock_server.py),
              fixtures/mock/ (response shapes replayed from probes/results/)
```
