#!/usr/bin/env python3
"""Second probe round: streaming tool calls / thinking deltas / errors / num_ctx."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run as base  # noqa: E402  (reuses call_json / call_stream / helpers)

BASE = os.environ.get(
    "PROBE_URL", "https://ruths-mac-studio-1.tailbc8eba.ts.net"
).rstrip("/")
OUT = Path(os.environ.get("OUT_DIR", "probes/results"))
OUT.mkdir(parents=True, exist_ok=True)
base.BASE = BASE
base.OUT = OUT
base.RESULTS.clear()

WEATHER_TOOLS = base.WEATHER_TOOLS
TOOL_MSGS = [
    {"role": "system", "content": "You are a terse assistant. Use tools when asked."},
    {
        "role": "user",
        "content": "Use the get_weather tool to check the weather in Melbourne, Australia.",
    },
]


def raw_call(name: str, path: str, payload: dict, timeout: int = 300) -> None:
    """Record the raw response body (no extraction), esp. for error shapes."""
    req = urllib.request.Request(
        BASE + path, data=json.dumps(payload).encode(), method="POST"
    )
    req.add_header("Content-Type", "application/json")
    t0 = time.monotonic()
    code: object
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            code = resp.status
            body = resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        code = exc.code
        body = exc.read().decode("utf-8", "replace")
    except Exception as exc:  # noqa: BLE001
        code = "EXC"
        body = f"{type(exc).__name__}: {exc}"
    elapsed = time.monotonic() - t0
    base._write(name, code, elapsed, f"HTTP {code}  time={elapsed:.2f}s\n{body[:6000]}")


def main() -> int:
    # 1. streamed tool call, OpenAI surface
    base.call_stream(
        "extra_openai_stream_toolcall",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": TOOL_MSGS,
            "tools": WEATHER_TOOLS,
            "stream": True,
            "temperature": 0,
        },
        max_lines=120,
    )

    # 2. streamed tool call, native surface
    base.call_stream(
        "extra_native_stream_toolcall",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": TOOL_MSGS,
            "tools": WEATHER_TOOLS,
            "stream": True,
            "options": {"temperature": 0},
        },
        max_lines=120,
    )

    # 3. thinking deltas: streamed, both surfaces (short budget, low num_predict)
    think_msgs = [
        {"role": "user", "content": "What is 6 * 7? Think briefly, then answer."}
    ]
    base.call_stream(
        "extra_openai_stream_think",
        "/v1/chat/completions",
        {
            "model": "qwen3:30b",
            "messages": think_msgs,
            "stream": True,
            "max_tokens": 120,
        },
        max_lines=80,
    )
    base.call_stream(
        "extra_native_stream_think",
        "/api/chat",
        {
            "model": "qwen3:30b",
            "messages": think_msgs,
            "stream": True,
            "options": {"num_predict": 120},
        },
        max_lines=80,
    )

    # 4. raw error body: tools on a completion-only model
    raw_call(
        "extra_err_tools_completion_only_openai",
        "/v1/chat/completions",
        {
            "model": "neuraldaredevil-8b-abliterated:latest",
            "messages": TOOL_MSGS,
            "tools": WEATHER_TOOLS,
            "stream": False,
            "max_tokens": 5,
        },
    )
    raw_call(
        "extra_err_tools_completion_only_native",
        "/api/chat",
        {
            "model": "neuraldaredevil-8b-abliterated:latest",
            "messages": TOOL_MSGS,
            "tools": WEATHER_TOOLS,
            "stream": False,
        },
    )

    # 5. num_ctx: is it settable through either surface?
    ping = {"role": "user", "content": "Reply with the single word: pong"}
    base.call_json(
        "extra_openai_options_num_ctx",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "temperature": 0,
            "max_tokens": 8,
            "options": {"num_ctx": 2048},
        },
        extract=base.extract_chat_summary,
    )
    base.call_json(
        "extra_openai_top_level_num_ctx",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "temperature": 0,
            "max_tokens": 8,
            "num_ctx": 2048,
        },
        extract=base.extract_chat_summary,
    )
    base.call_json(
        "extra_native_options_num_ctx",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "options": {"temperature": 0, "num_predict": 8, "num_ctx": 2048},
        },
        extract=base.extract_chat_summary,
    )
    raw_call(
        "extra_ps_after_num_ctx",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "options": {"temperature": 0, "num_predict": 4, "num_ctx": 2048},
        },
    )
    base.call_json(
        "extra_get_ps2",
        "/api/ps",
        extract=lambda p: [
            {k: m.get(k) for k in ("name", "context_length", "size_vram")}
            for m in p.get("models", [])
        ],
    )

    # 6. OpenAI `stop` sequence and `seed` acceptance
    base.call_json(
        "extra_openai_stop_seed",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [
                {"role": "user", "content": "List the numbers 1 to 9 separated by commas."}
            ],
            "stream": False,
            "temperature": 0,
            "max_tokens": 40,
            "stop": [", 6"],
            "seed": 42,
        },
        extract=base.extract_chat_summary,
    )

    # 7. native `keep_alive` short value accepted?
    base.call_json(
        "extra_native_keep_alive",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "keep_alive": "5m",
            "options": {"temperature": 0, "num_predict": 8},
        },
        extract=base.extract_chat_summary,
    )

    # summary
    lines = ["# Extra probe results", ""]
    lines += ["| probe | http | seconds | note |", "|---|---|---|---|"]
    for row in base.RESULTS:
        lines.append(
            f"| {row['name']} | {row['http']} | {row['seconds']} | {row['note']} |"
        )
    lines.append("")
    (OUT / "summary-extra.md").write_text("\n".join(lines), encoding="utf-8")
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
