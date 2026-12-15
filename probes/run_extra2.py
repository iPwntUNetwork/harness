#!/usr/bin/env python3
"""Third probe round: attribute which surface honors num_ctx.

Each step unloads mistral:7b, sets a distinct num_ctx via exactly one
mechanism, then reads /api/ps to see the runtime context_length.
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run as base  # noqa: E402

BASE = os.environ.get(
    "PROBE_URL", "https://ruths-mac-studio-1.tailbc8eba.ts.net"
).rstrip("/")
OUT = Path(os.environ.get("OUT_DIR", "probes/results"))
OUT.mkdir(parents=True, exist_ok=True)
base.BASE = BASE
base.OUT = OUT
base.RESULTS.clear()

PING = [{"role": "user", "content": "Reply with one word: pong"}]


def post(path: str, payload: dict, timeout: int = 120):
    req = urllib.request.Request(
        BASE + path, data=json.dumps(payload).encode(), method="POST"
    )
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace")
    except Exception as exc:  # noqa: BLE001
        return "EXC", f"{type(exc).__name__}: {exc}"


def get_ps() -> list:
    _, body = post_get("/api/ps")
    try:
        return [
            {k: m.get(k) for k in ("name", "context_length", "size_vram")}
            for m in json.loads(body).get("models", [])
        ]
    except Exception:  # noqa: BLE001
        return [{"raw": body[:500]}]


def post_get(path: str):
    try:
        with urllib.request.urlopen(BASE + path, timeout=30) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except Exception as exc:  # noqa: BLE001
        return "EXC", str(exc)


def unload_model() -> None:
    post("/api/generate", {"model": "mistral:7b", "keep_alive": 0})
    time.sleep(1)


def record(name: str, value) -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / f"extra2_{name}.txt").write_text(
        json.dumps(value, indent=2), encoding="utf-8"
    )
    print(name, json.dumps(value))


def main() -> int:
    results = {}

    # baseline: no num_ctx anywhere
    unload_model()
    post(
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": PING,
            "stream": False,
            "options": {"num_predict": 4},
        },
    )
    results["baseline_native_default"] = get_ps()

    # A) OpenAI surface with options.num_ctx
    unload_model()
    post(
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": PING,
            "stream": False,
            "max_tokens": 4,
            "options": {"num_ctx": 8192},
        },
    )
    results["openai_options_num_ctx_8192"] = get_ps()

    # B) OpenAI surface with top-level num_ctx
    unload_model()
    post(
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": PING,
            "stream": False,
            "max_tokens": 4,
            "num_ctx": 8192,
        },
    )
    results["openai_toplevel_num_ctx_8192"] = get_ps()

    # C) native surface with options.num_ctx
    unload_model()
    post(
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": PING,
            "stream": False,
            "options": {"num_predict": 4, "num_ctx": 8192},
        },
    )
    results["native_options_num_ctx_8192"] = get_ps()

    # D) OpenAI surface with options.num_ctx=4096 + temperature/seed etc.
    unload_model()
    post(
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": PING,
            "stream": False,
            "max_tokens": 4,
            "options": {"num_ctx": 4096, "temperature": 0.1, "seed": 7},
        },
    )
    results["openai_options_num_ctx_4096"] = get_ps()

    # Leave the server tidy: unload mistral again.
    unload_model()
    results["after_unload"] = get_ps()

    record("num_ctx_attribution", results)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
