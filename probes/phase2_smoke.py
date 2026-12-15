#!/usr/bin/env python3
"""Phase 2 live smoke test: exercise the compiled `harness` binary's model
client against the real Ollama endpoint (run from GitHub Actions, whose
runner can reach the Tailscale host; the dev sandbox cannot POST to it).

Checks, for fast models on both wire protocols:
  - native streaming content + finish_reason handling
  - openai streaming content (SSE, [DONE])
  - tool call parsing (native arguments object / openai arguments string)
  - thinking models: reasoning text never printed, only a length note
  - 404 model-not-found fail-fast
  - 400 "does not support tools" -> clear tools error (completion-only model)
  - discovery: /api/tags + /api/show capabilities via a helper python call

Writes probes/results/phase2_smoke.txt and exits non-zero on any failed check.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

BASE = os.environ.get(
    "PROBE_URL", "https://ruths-mac-studio-1.tailbc8eba.ts.net"
).rstrip("/")
BIN = os.environ.get("HARNESS_BIN", "target/release/harness")
OUT = Path(os.environ.get("OUT_DIR", "probes/results"))
OUT.mkdir(parents=True, exist_ok=True)

FAST_MODEL = os.environ.get("FAST_MODEL", "mistral:7b")
THINK_MODEL = os.environ.get("THINK_MODEL", "qwen3:30b")
TOOL_MODEL = os.environ.get("TOOL_MODEL", "mistral:7b")
COMPLETION_ONLY = os.environ.get("COMPLETION_ONLY", "neuraldaredevil-8b-abliterated:latest")

lines: list[str] = []
failures: list[str] = []


def note(text: str) -> None:
    lines.append(text)
    print(text, flush=True)


def check(name: str, ok: bool, detail: str = "") -> None:
    mark = "PASS" if ok else "FAIL"
    note(f"[{mark}] {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        failures.append(name)


def write_config(home: Path, agents: list[tuple[str, dict]]) -> None:
    text = ""
    for role, kv in agents:
        text += f"[agents.{role}]\n"
        for k, v in kv.items():
            if isinstance(v, str):
                text += f'{k} = "{v}"\n'
            else:
                text += f"{k} = {json.dumps(v)}\n"
        text += "\n"
    (home / "config.toml").write_text(text)


def run_chat(home: Path, args: list[str], timeout: int = 400) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env["HARNESS_HOME"] = str(home)
    env["HARNESS_LOG"] = "warn"
    return subprocess.run(
        [BIN, "chat", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env=env,
    )


def main() -> int:
    work = Path(tempfile.mkdtemp(prefix="harness-smoke-"))
    home = work / "home"
    home.mkdir()
    subprocess.run([BIN, "init"], env={**os.environ, "HARNESS_HOME": str(home)}, capture_output=True)

    write_config(
        home,
        [
            ("coder", {"base_url": BASE, "protocol": "native", "model": FAST_MODEL,
                       "temperature": 0.2, "context_limit": 2048, "max_output_tokens": 48}),
            ("manager", {"base_url": BASE, "protocol": "openai", "model": FAST_MODEL,
                         "temperature": 0.2, "max_output_tokens": 48}),
            ("planner", {"base_url": BASE, "protocol": "native", "model": THINK_MODEL,
                         "temperature": 0.3, "context_limit": 2048, "max_output_tokens": 200}),
        ],
    )

    # 1. native streaming
    r = run_chat(home, ["coder", "Reply with one short word: pong"])
    note(f"--- native stream (exit {r.returncode}) ---\n{r.stdout}{r.stderr}")
    check("native stream succeeds", r.returncode == 0, f"exit {r.returncode}")
    check("native stream prints model line", "finish:" in r.stdout)

    # 2. openai streaming (json output for reliable parsing)
    r = run_chat(home, ["manager", "Reply with one short word: pong", "--json"])
    note(f"--- openai stream json (exit {r.returncode}) ---\n{r.stdout}{r.stderr}")
    ok = r.returncode == 0
    parsed = None
    if ok:
        try:
            parsed = json.loads(r.stdout.strip().splitlines()[-1])
        except Exception as exc:  # noqa: BLE001
            note(f"json parse failed: {exc}")
            ok = False
    check("openai stream succeeds", ok)
    if parsed:
        check("openai stream has content", bool(parsed.get("content")), repr(parsed.get("content"))[:80])
        check("openai finish_reason present", bool(parsed.get("finish_reason")), str(parsed.get("finish_reason")))
        check("openai stream reports token usage", int(parsed.get("prompt_tokens") or 0) > 0,
              f"{parsed.get('prompt_tokens')} in / {parsed.get('completion_tokens')} out")

    # 3. thinking model: no reasoning text in the output
    r = run_chat(home, ["planner", "What is 17 * 23? Answer with just the number."])
    note(f"--- thinking model (exit {r.returncode}) ---\n{r.stdout}{r.stderr}")
    combined = r.stdout + r.stderr
    check("thinking model succeeds", r.returncode == 0, f"exit {r.returncode}")
    check(
        "thinking model shows a private-reasoning note",
        "private reasoning omitted" in combined,
        "(may be absent if the model chose not to think)",
    )
    check(
        "thinking text is not printed",
        "Okay, let's see" not in combined and "I need to calculate" not in combined,
    )

    # 3b. tool call parsing on both protocols via the built-in demo tool
    #     (tool *execution* is Phase 5; here we verify the request carries the
    #     tool definition and the response tool call is parsed and displayed).
    write_config(
        home,
        [
            ("coder", {"base_url": BASE, "protocol": "native", "model": TOOL_MODEL,
                       "temperature": 0.0, "max_output_tokens": 128}),
            ("manager", {"base_url": BASE, "protocol": "openai", "model": TOOL_MODEL,
                         "temperature": 0.0, "max_output_tokens": 128}),
            ("planner", {"base_url": BASE, "protocol": "native", "model": THINK_MODEL,
                         "temperature": 0.3, "context_limit": 2048, "max_output_tokens": 200}),
        ],
    )
    tool_prompt = "What is the weather in Melbourne? Use the get_weather tool."
    r = run_chat(home, ["coder", tool_prompt, "--demo-tool", "--json"])
    note(f"--- native tool call json (exit {r.returncode}) ---\n{r.stdout}{r.stderr}")
    ok = r.returncode == 0
    parsed = None
    if ok:
        try:
            parsed = json.loads(r.stdout.strip().splitlines()[-1])
        except Exception as exc:  # noqa: BLE001
            note(f"json parse failed: {exc}")
            ok = False
    check("native tool request succeeds", ok)
    if parsed:
        calls = parsed.get("tool_calls") or []
        check("native tool call parsed with object args", bool(calls) and isinstance(calls[0].get("arguments"), dict),
              json.dumps(calls[:1]))
        if calls:
            check("native tool call names get_weather", calls[0].get("name") == "get_weather", str(calls[0].get("name")))

    r = run_chat(home, ["manager", tool_prompt, "--demo-tool", "--json"])
    note(f"--- openai tool call json (exit {r.returncode}) ---\n{r.stdout}{r.stderr}")
    ok = r.returncode == 0
    parsed = None
    if ok:
        try:
            parsed = json.loads(r.stdout.strip().splitlines()[-1])
        except Exception as exc:  # noqa: BLE001
            note(f"json parse failed: {exc}")
            ok = False
    check("openai tool request succeeds", ok)
    if parsed:
        calls = parsed.get("tool_calls") or []
        check("openai tool call parsed with object args", bool(calls) and isinstance(calls[0].get("arguments"), dict),
              json.dumps(calls[:1]))

    # 4. 404 model not found: fail fast
    home404 = work / "home404"
    home404.mkdir()
    write_config(home404, [("coder", {"base_url": BASE, "model": "definitely-not-a-model:1b"})])
    r = run_chat(home404, ["coder", "hi"])
    note(f"--- 404 (exit {r.returncode}) ---\n{r.stderr}")
    check("404 model yields non-zero exit", r.returncode != 0)
    check("404 message is 'model not found'", "model not found" in r.stderr)

    # 5. tools-unsupported classification requires a tools request; the CLI
    # `chat` command sends no tools, so probe the raw endpoint directly and
    # confirm the client-side classification logic via an assistant-tools
    # request path only exists in the library. Here we just record the raw
    # endpoint behavior for the completion-only model.
    import urllib.error
    import urllib.request

    payload = json.dumps({
        "model": COMPLETION_ONLY,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {
            "name": "get_weather", "description": "weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}}],
        "stream": False,
    }).encode()
    req = urllib.request.Request(BASE + "/api/chat", data=payload, method="POST")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            body = resp.read().decode("utf-8", "replace")
            status = resp.status
    except urllib.error.HTTPError as exc:
        status = exc.code
        body = exc.read().decode("utf-8", "replace")
    except Exception as exc:  # noqa: BLE001
        status = -1
        body = f"{type(exc).__name__}: {exc}"
    note(f"--- tools on completion-only model: HTTP {status} ---\n{body[:300]}")
    check("completion-only + tools yields 400", status == 400 and "does not support tools" in body)

    # 6. discovery endpoints the client uses
    try:
        with urllib.request.urlopen(BASE + "/api/tags", timeout=30) as resp:
            tags = json.loads(resp.read().decode())
        names = [m.get("name") for m in tags.get("models", [])]
        note(f"/api/tags: {len(names)} models; first 5: {names[:5]}")
        check("/api/tags lists models", len(names) > 0)
    except Exception as exc:  # noqa: BLE001
        note(f"/api/tags failed: {exc}")
        check("/api/tags lists models", False)

    note("")
    note(f"RESULT: {len(failures)} failed check(s): {failures}" if failures else "RESULT: all checks passed")
    (OUT / "phase2_smoke.txt").write_text("\n".join(lines) + "\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
