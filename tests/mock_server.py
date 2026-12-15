#!/usr/bin/env python3
"""Fixture mock server for Phase 2 client tests.

Replays response shapes recorded from the live Ollama endpoint
(`tests/fixtures/mock/`, derived from `probes/results/`) so the Rust client
can be tested without network access.

Usage:
    mock_server.py --config CONFIG.json --log REQUESTS.jsonl

CONFIG.json:
{
  "port": 0,                    # 0 = ephemeral
  "port_file": "/path/port",    # receives the bound port
  "routes": [
    {
      "method": "POST",                  # default POST
      "path": "/api/chat",               # required
      "body_contains": ["missing"],      # optional list of substrings; all must match
      "status": 200,                     # default 200
      "content_type": "text/event-stream",  # default application/json
      "fixture": "openai_stream_chat.txt",  # lines served as the body (one per line)
      "chunk_delay_ms": 0,               # optional pause before each line
      "endless": false,                  # optional: keep repeating the fixture (cancel tests)
      "times": 1,                        # optional: how many requests this route serves
      "fail_after_lines": 0              # optional: close connection after N lines
    }
  ]
}

Every request is appended to the JSONL log:
{"method": "...", "path": "...", "headers": {...}, "body": "..."}
Routes are matched in order; a route with "times" exhausted is skipped.
If nothing matches the server answers 404 {"error":"mock: no route"}.
"""
import argparse
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FIXTURES_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fixtures", "mock")

lock = threading.Lock()
remaining = {}
requests_log = []
config = {}


def load_fixture(name):
    with open(os.path.join(FIXTURES_DIR, name), "rb") as f:
        return f.read()


def match_route(method, path, body):
    for i, r in enumerate(config.get("routes", [])):
        if r.get("method", "POST").upper() != method.upper():
            continue
        if r.get("path") != path:
            continue
        needles = r.get("body_contains", [])
        if any(n not in body for n in needles):
            continue
        with lock:
            left = remaining.get(i)
            if left is not None and left <= 0:
                continue
            if left is not None:
                remaining[i] = left - 1
        return r
    return None


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # silence default stderr logging
        pass

    def _handle(self, method):
        length = int(self.headers.get("Content-Length", 0) or 0)
        raw = self.rfile.read(length) if length else b""
        body_text = raw.decode("utf-8", "replace")
        entry = {
            "method": method,
            "path": self.path,
            "headers": {k.lower(): v for k, v in self.headers.items()},
            "body": body_text,
        }
        with lock:
            requests_log.append(entry)
            with open(config["log"], "a", encoding="utf-8") as f:
                f.write(json.dumps(entry) + "\n")

        route = match_route(method, self.path, body_text)
        if route is None:
            payload = b'{"error": "mock: no route"}'
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return

        status = int(route.get("status", 200))
        ctype = route.get("content_type", "application/json")
        fixture = route.get("fixture")
        content = load_fixture(fixture) if fixture else (route.get("body", "{}").encode())

        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Connection", "close")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        self.close_connection = True

        delay = float(route.get("chunk_delay_ms", 0)) / 1000.0
        fail_after = int(route.get("fail_after_lines", 0))
        endless = bool(route.get("endless", False))

        def chunk(data: bytes):
            self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
            self.wfile.flush()

        def finish():
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()

        try:
            if delay <= 0 and not endless and not fail_after:
                chunk(content)
                finish()
                return
            lines = content.split(b"\n")
            if lines and lines[-1] == b"":
                lines.pop()
            served = 0
            while True:
                for line in lines:
                    if delay > 0:
                        time.sleep(delay)
                    chunk(line + b"\n")
                    served += 1
                    if fail_after and served >= fail_after:
                        # Abort the connection mid-stream.
                        self.close_connection = True
                        return
                if not endless:
                    break
            finish()
        except (BrokenPipeError, ConnectionResetError):
             # Client cancelled (dropped the stream) — expected in cancel tests.
            self.close_connection = True

    def do_POST(self):
        self._handle("POST")

    def do_GET(self):
        self._handle("GET")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", required=True)
    ap.add_argument("--log", required=True)
    args = ap.parse_args()
    with open(args.config, encoding="utf-8") as f:
        global config
        config = json.load(f)
    config["log"] = args.log
    for i, r in enumerate(config.get("routes", [])):
        if "times" in r:
            remaining[i] = int(r["times"])

    port = int(config.get("port", 0))
    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    bound_port = srv.server_address[1]
    with open(config["port_file"], "w", encoding="utf-8") as f:
        f.write(str(bound_port))
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
