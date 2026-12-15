#!/usr/bin/env python3
"""Probe the remote Ollama endpoint to pin down the client contract.

Stdlib only.  Writes one text file per probe plus a summary.md into
OUT_DIR (default probes/results), so a GitHub Actions runner (which can
reach the Tailscale host) can commit the results back to the repo.
"""

from __future__ import annotations

import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path

BASE = os.environ.get(
    "PROBE_URL", "https://ruths-mac-studio-1.tailbc8eba.ts.net"
).rstrip("/")
OUT = Path(os.environ.get("OUT_DIR", "probes/results"))
OUT.mkdir(parents=True, exist_ok=True)

RESULTS: list[dict] = []

WEATHER_TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Get the current weather for a city.",
            "parameters": {
                "type": "object",
                "properties": {
                    "city": {"type": "string", "description": "City name"}
                },
                "required": ["city"],
            },
        },
    }
]


def pretty(raw: str, limit: int = 9000) -> str:
    try:
        parsed = json.loads(raw)
    except Exception:
        return raw[:limit]
    return json.dumps(parsed, indent=2)[:limit]


def _write(name: str, code, elapsed: float, text: str, note: str = "") -> None:
    safe = name.replace("/", "_")
    (OUT / f"{safe}.txt").write_text(text, encoding="utf-8")
    RESULTS.append(
        {"name": name, "http": code, "seconds": round(elapsed, 2), "note": note}
    )


def call_json(
    name: str,
    path: str,
    payload=None,
    headers: dict | None = None,
    timeout: int = 300,
    note: str = "",
    extract=None,
):
    """POST when payload is given, else GET. Records pretty-printed body."""
    url = BASE + path
    data = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(
        url, data=data, method="POST" if data is not None else "GET"
    )
    req.add_header("Content-Type", "application/json")
    req.add_header("Accept", "application/json")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    t0 = time.monotonic()
    code: object
    raw = ""
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            code = resp.status
            raw = resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        code = exc.code
        raw = exc.read().decode("utf-8", "replace")
        note = (note + " http-error").strip()
    except Exception as exc:  # noqa: BLE001
        code = "EXC"
        raw = f"{type(exc).__name__}: {exc}"
    elapsed = time.monotonic() - t0
    parsed = None
    try:
        parsed = json.loads(raw)
    except Exception:
        pass
    text = f"HTTP {code}  time={elapsed:.2f}s\n"
    if parsed is not None and extract is not None:
        text += json.dumps(extract(parsed), indent=2)[:9000]
    else:
        text += pretty(raw)
    _write(name, code, elapsed, text, note)
    return code, parsed, raw, elapsed


def call_stream(
    name: str,
    path: str,
    payload: dict,
    headers: dict | None = None,
    timeout: int = 300,
    max_lines: int = 250,
):
    """Stream and record the first max_lines lines."""
    url = BASE + path
    req = urllib.request.Request(url, data=json.dumps(payload).encode(), method="POST")
    req.add_header("Content-Type", "application/json")
    req.add_header("Accept", "text/event-stream, application/x-ndjson")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    t0 = time.monotonic()
    code: object = "EXC"
    lines: list[str] = []
    truncated = False
    raw_total = 0
    note = ""
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            code = resp.status
            for raw_line in resp:
                raw_total += len(raw_line)
                text = raw_line.decode("utf-8", "replace").rstrip("\n")
                if text:
                    lines.append(text)
                if len(lines) >= max_lines:
                    truncated = True
                    # Closing the response early cancels the generation.
                    break
    except urllib.error.HTTPError as exc:
        code = exc.code
        lines.append(exc.read().decode("utf-8", "replace")[:2000])
        note = "http-error"
    except Exception as exc:  # noqa: BLE001
        lines.append(f"{type(exc).__name__}: {exc}")
        note = "exception"
    elapsed = time.monotonic() - t0
    saw_done = any(line.strip() == "data: [DONE]" for line in lines)
    head = (
        f"HTTP {code}  time={elapsed:.2f}s  lines={len(lines)}  "
        f"truncated={truncated}  bytes_read={raw_total}  saw_[DONE]={saw_done}\n"
    )
    _write(name, code, elapsed, head + "\n".join(lines)[:14000], note)


def extract_chat_summary(parsed: dict) -> dict:
    """Pull the parts of an /api/chat or /v1/chat/completions reply we care about."""
    out: dict = {}
    if "choices" in parsed:
        out["id_prefix"] = str(parsed.get("id"))[:8]
        out["model"] = parsed.get("model")
        out["object"] = parsed.get("object")
        out["usage"] = parsed.get("usage")
        choice = (parsed.get("choices") or [{}])[0]
        out["finish_reason"] = choice.get("finish_reason")
        msg = choice.get("message") or {}
        out["message_keys"] = sorted(msg.keys())
        out["role"] = msg.get("role")
        out["content"] = (msg.get("content") or "")[:600]
        for key in ("thinking", "reasoning", "reasoning_content"):
            if key in msg:
                out[f"{key}_len"] = len(msg.get(key) or "")
                out[f"{key}_head"] = (msg.get(key) or "")[:200]
        if msg.get("tool_calls"):
            out["tool_calls"] = msg["tool_calls"]
        return out
    # native /api/chat
    msg = parsed.get("message") or {}
    out["model"] = parsed.get("model")
    out["done"] = parsed.get("done")
    out["done_reason"] = parsed.get("done_reason")
    out["message_keys"] = sorted(msg.keys())
    out["content"] = (msg.get("content") or "")[:600]
    for key in ("thinking",):
        if key in msg:
            out[f"{key}_len"] = len(msg.get(key) or "")
            out[f"{key}_head"] = (msg.get(key) or "")[:200]
    if msg.get("tool_calls"):
        out["tool_calls"] = msg["tool_calls"]
    out["stats"] = {
        k: parsed.get(k)
        for k in (
            "total_duration",
            "load_duration",
            "prompt_eval_count",
            "prompt_eval_duration",
            "eval_count",
            "eval_duration",
        )
        if k in parsed
    }
    return out


def extract_show(parsed: dict) -> dict:
    info = parsed.get("model_info") or {}
    keep_info = {
        k: v
        for k, v in info.items()
        if k.endswith("context_length")
        or k.endswith("embedding_length")
        or k.endswith("block_count")
        or k == "general.architecture"
        or k == "general.parameter_count"
    }
    keys = ("capabilities", "details", "license", "system")
    out = {k: parsed.get(k) for k in keys}
    out["model_info"] = keep_info
    template = parsed.get("template") or ""
    out["template_head"] = template[:1200]
    out["parameters"] = parsed.get("parameters")
    return out


def openai_tools_probe(prefix: str, model: str) -> None:
    messages = [
        {
            "role": "system",
            "content": "You are a terse assistant. Use tools when asked.",
        },
        {
            "role": "user",
            "content": (
                "Use the get_weather tool to check the weather in "
                "Melbourne, Australia."
            ),
        },
    ]
    payload = {
        "model": model,
        "messages": messages,
        "tools": WEATHER_TOOLS,
        "stream": False,
        "temperature": 0,
    }
    code, body, raw, _ = call_json(
        f"{prefix}_openai_toolcall",
        "/v1/chat/completions",
        payload,
        extract=extract_chat_summary,
    )
    if code != 200 or not isinstance(body, dict):
        return
    choice = (body.get("choices") or [{}])[0]
    msg = choice.get("message") or {}
    tool_calls = msg.get("tool_calls") or []
    if not tool_calls:
        return
    follow_messages = list(messages)
    assistant_msg = {
        "role": "assistant",
        "content": msg.get("content") or "",
        "tool_calls": tool_calls,
    }
    follow_messages.append(assistant_msg)
    for tc in tool_calls:
        follow_messages.append(
            {
                "role": "tool",
                "tool_call_id": tc.get("id"),
                "content": json.dumps(
                    {"city": "Melbourne", "temp_c": 21, "condition": "sunny"}
                ),
            }
        )
    follow = {
        "model": model,
        "messages": follow_messages,
        "tools": WEATHER_TOOLS,
        "stream": False,
        "temperature": 0,
    }
    call_json(
        f"{prefix}_openai_toolresult",
        "/v1/chat/completions",
        follow,
        extract=extract_chat_summary,
    )


def native_tools_probe(prefix: str, model: str) -> None:
    messages = [
        {
            "role": "system",
            "content": "You are a terse assistant. Use tools when asked.",
        },
        {
            "role": "user",
            "content": (
                "Use the get_weather tool to check the weather in "
                "Melbourne, Australia."
            ),
        },
    ]
    payload = {
        "model": model,
        "messages": messages,
        "tools": WEATHER_TOOLS,
        "stream": False,
        "options": {"temperature": 0},
    }
    code, body, raw, _ = call_json(
        f"{prefix}_native_toolcall",
        "/api/chat",
        payload,
        extract=extract_chat_summary,
    )
    if code != 200 or not isinstance(body, dict):
        return
    msg = body.get("message") or {}
    tool_calls = msg.get("tool_calls") or []
    if not tool_calls:
        return
    follow_messages = list(messages)
    follow_messages.append(
        {
            "role": "assistant",
            "content": msg.get("content") or "",
            "tool_calls": tool_calls,
        }
    )
    for tc in tool_calls:
        fn = tc.get("function") or {}
        follow_messages.append(
            {
                "role": "tool",
                "tool_name": fn.get("name"),
                "content": json.dumps(
                    {"city": "Melbourne", "temp_c": 21, "condition": "sunny"}
                ),
            }
        )
    follow = {
        "model": model,
        "messages": follow_messages,
        "tools": WEATHER_TOOLS,
        "stream": False,
        "options": {"temperature": 0},
    }
    call_json(
        f"{prefix}_native_toolresult",
        "/api/chat",
        follow,
        extract=extract_chat_summary,
    )


def thinking_probes(slug: str, model: str) -> None:
    question = {
        "role": "user",
        "content": "What is 17 * 23? Think briefly, then reply with the final number only.",
    }
    call_json(
        f"openai_{slug}_think_default",
        "/v1/chat/completions",
        {
            "model": model,
            "messages": [question],
            "stream": False,
            "max_tokens": 1600,
        },
        extract=extract_chat_summary,
    )
    call_json(
        f"native_{slug}_think_default",
        "/api/chat",
        {
            "model": model,
            "messages": [question],
            "stream": False,
            "options": {"num_predict": 1600},
        },
        extract=extract_chat_summary,
    )
    call_json(
        f"native_{slug}_think_off",
        "/api/chat",
        {
            "model": model,
            "messages": [question],
            "stream": False,
            "think": False,
            "options": {"num_predict": 200},
        },
        extract=extract_chat_summary,
    )
    call_json(
        f"openai_{slug}_think_false_param",
        "/v1/chat/completions",
        {
            "model": model,
            "messages": [question],
            "stream": False,
            "think": False,
            "max_tokens": 200,
        },
        extract=extract_chat_summary,
    )
    call_json(
        f"openai_{slug}_reasoning_effort_none",
        "/v1/chat/completions",
        {
            "model": model,
            "messages": [question],
            "stream": False,
            "reasoning_effort": "none",
            "max_tokens": 200,
        },
        extract=extract_chat_summary,
    )


def main() -> int:
    # --- discovery (no model load) -------------------------------------
    call_json("get_api_version", "/api/version")
    call_json(
        "get_api_ps",
        "/api/ps",
        extract=lambda p: {
            "models": [
                {
                    k: m.get(k)
                    for k in (
                        "name",
                        "model",
                        "size",
                        "size_vram",
                        "context_length",
                        "expires_at",
                    )
                }
                for m in p.get("models", [])
            ]
        },
    )
    call_json(
        "get_v1_models",
        "/v1/models",
        extract=lambda p: {
            "object": p.get("object"),
            "count": len(p.get("data", [])),
            "ids": [m.get("id") for m in p.get("data", [])],
            "first": (p.get("data") or [None])[0],
        },
    )
    for model in ("mistral:7b", "qwen3-coder:30b"):
        call_json(
            f"show_{model.replace(':', '_')}",
            "/api/show",
            {"model": model},
            extract=extract_show,
        )

    # --- basic chat, both surfaces, non-stream + stream ----------------
    ping = {"role": "user", "content": "Reply with exactly one word: pong"}
    call_json(
        "openai_mistral_nostream",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "temperature": 0,
            "max_tokens": 8,
        },
        extract=extract_chat_summary,
    )
    call_stream(
        "openai_mistral_stream",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": True,
            "stream_options": {"include_usage": True},
            "temperature": 0,
            "max_tokens": 8,
        },
    )
    call_json(
        "native_mistral_nostream",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "options": {"temperature": 0, "num_predict": 8},
        },
        extract=extract_chat_summary,
    )
    call_stream(
        "native_mistral_stream",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": True,
            "options": {"temperature": 0, "num_predict": 8},
        },
    )

    # --- tool calls, both surfaces --------------------------------------
    openai_tools_probe("mistral7b", "mistral:7b")
    native_tools_probe("mistral7b", "mistral:7b")

    # --- JSON mode ------------------------------------------------------
    json_prompt = {
        "role": "user",
        "content": 'Return a JSON object with keys "ok" (bool) and "n" (int). No prose.',
    }
    call_json(
        "openai_mistral_json_mode",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [json_prompt],
            "stream": False,
            "temperature": 0,
            "response_format": {"type": "json_object"},
            "max_tokens": 60,
        },
        extract=extract_chat_summary,
    )
    call_json(
        "native_mistral_json_mode",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [json_prompt],
            "stream": False,
            "format": "json",
            "options": {"temperature": 0, "num_predict": 60},
        },
        extract=extract_chat_summary,
    )

    # --- thinking model behaviour ----------------------------------------
    thinking_probes("qwen3_30b", "qwen3:30b")

    # --- coder model tool calls (planned Coder model) --------------------
    openai_tools_probe("qwen3coder", "qwen3-coder:30b")
    native_tools_probe("qwen3coder", "qwen3-coder:30b")

    # --- error shapes ----------------------------------------------------
    call_json(
        "err_openai_bad_model",
        "/v1/chat/completions",
        {
            "model": "definitely-not-a-model:1b",
            "messages": [ping],
            "stream": False,
            "max_tokens": 5,
        },
    )
    call_json(
        "err_native_bad_model",
        "/api/chat",
        {
            "model": "definitely-not-a-model:1b",
            "messages": [ping],
            "stream": False,
        },
    )
    call_json(
        "err_openai_tools_on_completion_only_model",
        "/v1/chat/completions",
        {
            "model": "neuraldaredevil-8b-abliterated:latest",
            "messages": [ping],
            "tools": WEATHER_TOOLS,
            "stream": False,
            "max_tokens": 5,
        },
        extract=extract_chat_summary,
    )

    # --- auth header behaviour -------------------------------------------
    code, _, _, _ = call_json(
        "auth_openai_bogus_bearer",
        "/v1/chat/completions",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "temperature": 0,
            "max_tokens": 8,
        },
        headers={"Authorization": "Bearer totally-bogus-key"},
        extract=extract_chat_summary,
    )
    call_json(
        "auth_native_bogus_bearer",
        "/api/chat",
        {
            "model": "mistral:7b",
            "messages": [ping],
            "stream": False,
            "options": {"temperature": 0, "num_predict": 8},
        },
        headers={"Authorization": "Bearer totally-bogus-key"},
        extract=extract_chat_summary,
    )

    # --- summary -----------------------------------------------------------
    lines = [
        "# Ollama endpoint probe results",
        "",
        f"- endpoint: `{BASE}`",
        f"- generated: {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}",
        "",
        "| probe | http | seconds | note |",
        "|---|---|---|---|",
    ]
    for row in RESULTS:
        lines.append(
            f"| {row['name']} | {row['http']} | {row['seconds']} | {row['note']} |"
        )
    lines.append("")
    (OUT / "summary.md").write_text("\n".join(lines), encoding="utf-8")
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
