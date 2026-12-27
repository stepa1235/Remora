#!/usr/bin/env python3
"""Compare two local smoke executables. No production capture or input."""
import argparse
import os
from queue import Queue, Empty
import re
import subprocess
from threading import Thread
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--host", nargs="+", required=True, help="host executable, optionally with a runner")
parser.add_argument("--viewer", nargs="+", required=True, help="viewer executable, optionally with a runner")
parser.add_argument("--nvenc", action="store_true", help="use NVENC on the synthetic host")
args = parser.parse_args()
processes = {}
messages = Queue()


def start(role, command):
    proc = subprocess.Popen(
        [*command, "--smoke", f"--peer-{role}"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        env={**os.environ, "SLINT_BACKEND": "winit-software"},
    )
    processes[role] = proc

    def read():
        for line in proc.stdout:
            messages.put((role, line.decode("utf-8", errors="replace").strip()))
        messages.put((role, None))

    Thread(target=read, daemon=True).start()


try:
    start("host", args.host + (["--nvenc"] if args.nvenc else []))
    codes, passed = {}, set()
    deadline = time.monotonic() + 40
    while len(passed) < 2:
        try:
            role, message = messages.get(timeout=max(0.01, deadline - time.monotonic()))
        except Empty as error:
            raise TimeoutError("Timed out waiting for both clients") from error
        if message is None:
            if role not in passed:
                raise RuntimeError(f"{role} exited before passing")
            continue
        if message == "LISTEN" and role == "host" and "viewer" not in processes:
            start("viewer", args.viewer)
        elif message.startswith("COMPARE "):
            code = message[8:]
            if not re.fullmatch(r"[A-F0-9]{4}(-[A-F0-9]{4}){2}", code) or role in codes:
                raise RuntimeError("Unexpected comparison request")
            codes[role] = code
            if len(codes) == 2:
                if codes["host"] != codes["viewer"]:
                    raise RuntimeError("Session codes differ")
                for proc in processes.values():
                    proc.stdin.write((code + "\n").encode("ascii"))
                    proc.stdin.flush()
                print("Matched both codes")
        elif message == "PASS interop":
            passed.add(role)
        elif message:
            if args.nvenc and message.startswith("RECEIVED ") and "NVENC" not in message:
                raise RuntimeError("NVENC was requested but unavailable")
            print(role, message)
    for role, proc in processes.items():
        if proc.wait(timeout=5) != 0:
            raise RuntimeError(f"{role} failed")
    print("PASS interop (two processes)")
finally:
    for proc in processes.values():
        if proc.poll() is None:
            proc.kill()
        proc.wait()
