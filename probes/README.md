# Endpoint probes

Evidence scripts used to verify the remote Ollama contract documented in
`Plans/phase-0-decisions.md` §A. Raw outputs are committed under `probes/results/`.

## Why a GitHub Actions workflow?

The dev sandbox that wrote the harness code has an outbound network allowlist
(GitHub, npm, PyPI only), so it cannot POST to the Tailscale endpoint directly.
`.github/workflows/probe.yml` runs the same scripts on an Ubuntu runner, which
can, and commits the results back to the branch.

## Running

- Manual: Actions → **probe-endpoint** → Run workflow → choose script
  (`run.py` — main contract; `run_extra.py` — streaming tools/thinking, error
  bodies, num_ctx; `run_extra2.py` — num_ctx attribution; `run_extra3.py` —
  `/api/show` templates).
- Push: update `probes/trigger.txt` (path-triggered, defaults to `run.py`).

Override the endpoint with the `PROBE_URL` env var (default:
`https://ruths-mac-studio-1.tailbc8eba.ts.net`).

The scripts only use the Python standard library and take a few minutes
(30B models load on first call).
