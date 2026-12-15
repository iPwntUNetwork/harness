#!/usr/bin/env python3
"""Fourth probe round: /api/show template + parameters for key models."""

from __future__ import annotations

import json
import os
import sys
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

MODELS = [
    "qwen3:30b",
    "qwen3-coder:30b",
    "krave-coder:latest",
    "devstral:24b",
    "proteus-devstral:latest",
    "huihui_ai/qwen3-abliterated:14b",
    "whiterabbitneo-v3-7b:latest",
    "mistral:7b",
]


def show(model: str) -> dict:
    payload = json.dumps({"model": model}).encode()
    req = urllib.request.Request(BASE + "/api/show", data=payload, method="POST")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.loads(resp.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as exc:
        return {"error": exc.read().decode("utf-8", "replace")}
    except Exception as exc:  # noqa: BLE001
        return {"error": f"{type(exc).__name__}: {exc}"}


def main() -> int:
    out: dict = {}
    for model in MODELS:
        d = show(model)
        info = d.get("model_info") or {}
        out[model] = {
            "capabilities": d.get("capabilities"),
            "parameters": d.get("parameters"),
            "template": d.get("template"),
            "template_len": len(d.get("template") or ""),
            "context_length": {
                k: v
                for k, v in info.items()
                if k.endswith("context_length") or k == "general.architecture"
            },
            "error": d.get("error"),
        }
    (OUT / "extra3_show_templates.json").write_text(
        json.dumps(out, indent=2), encoding="utf-8"
    )
    print("wrote extra3_show_templates.json for", len(out), "models")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
