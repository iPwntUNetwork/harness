#!/usr/bin/env python3
"""Drive a command inside a pseudo-terminal with a scripted step list.

Used by the integration tests to exercise the full-screen TUI end to end.

Usage:
    pty_drive.py --out CAPTURE.bin --rows 30 --cols 100 --timeout 30 \
        --script '[["wait",1.0],["send","hi"],["key","enter"],["wait",3.0]]' \
        -- ./target/debug/harness [args...]

Steps:
    ["wait", seconds]        sleep, draining output
    ["send", text]           write text verbatim
    ["key", name]            write a named key: enter, tab, esc, up, down, left,
                             right, backspace, delete, home, end, pgup, pgdn,
                             ctrl-c, ctrl-d, ctrl-l, ctrl-u
    ["drain", seconds]       wait for output to settle (same as wait)

Every byte read from the pty is appended to `--out`. The process's exit code
is printed on stdout (or 124 if the timeout hit before the child exited).
"""
import argparse
import fcntl
import json
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time

KEYS = {
    "enter": b"\r",
    "tab": b"\t",
    "esc": b"\x1b",
    "up": b"\x1b[A",
    "down": b"\x1b[B",
    "right": b"\x1b[C",
    "left": b"\x1b[D",
    "home": b"\x1b[H",
    "end": b"\x1b[F",
    "backspace": b"\x7f",
    "delete": b"\x1b[3~",
    "pgup": b"\x1b[5~",
    "pgdn": b"\x1b[6~",
    "ctrl-c": b"\x03",
    "ctrl-d": b"\x04",
    "ctrl-l": b"\x0c",
    "ctrl-u": b"\x15",
}


def drain(master, capture, settle=0.15, max_wait=0.5):
    end = time.time() + max_wait
    last = time.time()
    while time.time() < end and time.time() - last < settle:
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                return False
            if not chunk:
                return False
            capture.append(chunk)
            last = time.time()
        elif capture and time.time() - last >= settle:
            break
    return True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--rows", type=int, default=30)
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--script", required=True)
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    args = ap.parse_args()
    cmd = args.cmd
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        print(2)
        return 2
    steps = json.loads(args.script)

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", args.rows, args.cols, 0, 0))
    env = dict(os.environ)
    env.setdefault("TERM", "xterm-256color")
    child = subprocess.Popen(
        cmd,
        stdin=slave,
        stdout=slave,
        stderr=subprocess.DEVNULL,
        env=env,
        close_fds=True,
        start_new_session=True,
    )
    os.close(slave)
    capture = []
    deadline = time.time() + args.timeout
    rc = None
    try:
        for step in steps:
            if time.time() > deadline:
                break
            kind = step[0]
            if kind == "wait":
                if not drain(master, capture, settle=0.2, max_wait=step[1]):
                    break
            elif kind == "send":
                os.write(master, step[1].encode("utf-8"))
            elif kind == "key":
                os.write(master, KEYS[step[1]])
            else:
                raise SystemExit(f"unknown step {kind}")
            if child.poll() is not None:
                break
        # Wait for the child to exit, draining output meanwhile.
        while time.time() < deadline:
            if not drain(master, capture, settle=0.1, max_wait=0.2):
                break
            if child.poll() is not None:
                break
        if child.poll() is None:
            child.kill()
            try:
                child.wait(timeout=5)
            except Exception:
                pass
            rc = 124
        else:
            rc = child.returncode
        # Final drain.
        drain(master, capture, settle=0.05, max_wait=0.3)
    finally:
        try:
            os.close(master)
        except OSError:
            pass
        with open(args.out, "wb") as f:
            f.write(b"".join(capture))
    print(rc)
    return 0


if __name__ == "__main__":
    sys.exit(main())
