# harness

Terminal-first agentic coding harness in Rust (Planner / Manager / Coder) for remote Ollama endpoints, targeting Debian 12 and Debian 13.

## Status

| Phase | State |
|---|---|
| 0 — product and safety contract | ✅ complete (`Plans/phase-0-decisions.md`, endpoint verified in `probes/`) |
| 1 — Rust foundation and persistent config | ✅ implemented: config, env expansion, redaction, logging, `~/.harness` layout, numbered sessions |
| 2 — Ollama clients | next |
| 3+ — workspace isolation, roles, permissions, MCP, modes, packaging | planned (`Plans/agentic-coding-harness-build-plan.md`) |

No implementation of the model clients, orchestration, workspace isolation, or interactive loop exists yet.

## Build

```sh
cargo build --release      # -> target/release/harness
cargo test                 # 73 tests, std-only (no external crates)
```

The crate has **no external dependencies** — std only. Minimum supported Rust is 1.63 (Debian 12's `rustc`); built and tested with 1.99.

> Sandbox note: this repo's dev sandbox cannot reach `static.rust-lang.org` or `crates.io`. `scripts/bootstrap-rust.sh` installs a Rust 1.99 toolchain from the npm registry (`@toolchain-bin/*` packages of the official rust-installer artifacts). This is a development-sandbox workaround only; on a normal Debian machine use `rustup` or distro packages.

## CLI (Phase 1)

```text
harness [--mode auto|ask|non-destructive] [--session N] [--goal TEXT]
harness init                    Create ~/.harness (idempotent; files 0600, dirs 0700)
harness config check            Validate config.toml; print summary (secrets redacted)
harness session new             Create a numbered session for the current directory
harness session list            List saved sessions
harness session show N          Show session metadata and recent events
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
tests/        CLI integration tests
```
