#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Warm status latency on a temporary one-commit repo with a large history index.

python3 -I scripts/bench/status-history.py BEFORE AFTER --hunks 100000 --runs 9
Each daemon sees a fresh index, repeated reads and an external committed write.
"""

import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import socket
import sqlite3
import statistics
import subprocess
import tempfile
import time


def status(path, expected):
    start = time.monotonic_ns()
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(30)
        sock.connect(str(path))
        sock.sendall(b'{"op":"status"}\n')
        with sock.makefile() as stream:
            reply = json.loads(stream.readline())
    elapsed = (time.monotonic_ns() - start) / 1e6
    if not reply["ok"] or reply["result"]["facts"]["hunks_with_text"] != expected:
        raise RuntimeError(f"expected {expected} text hunks, got {reply}")
    return elapsed


def measure(binary, home, hunks, runs):
    root = home / "repo"
    root.mkdir()
    env = dict(os.environ, HOME=str(home), XDG_RUNTIME_DIR=str(home),
               GIT_CONFIG_GLOBAL="/dev/null", GIT_AUTHOR_NAME="Test", GIT_COMMITTER_NAME="Test",
               GIT_AUTHOR_EMAIL="test@example.com", GIT_COMMITTER_EMAIL="test@example.com",
               PIXEL_DAEMON_AUTO_START="0", PIXEL_METRICS="0")
    (root / "lib.rs").write_text("pub fn target() {}\n")
    (root / ".gitignore").write_text(".pixel/\n")
    for cmd in [["git", "init", "-q"], ["git", "add", "."], ["git", "commit", "-qm", "fixture"],
                [binary, "build-index", "--history"]]:
        subprocess.run(cmd, cwd=root, env=env, stdout=subprocess.DEVNULL, check=True, timeout=60)
    with closing(sqlite3.connect(root / ".pixel/history.db")) as db:
        with db:
            db.execute("DELETE FROM hunks")
            db.execute("""
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?)
                INSERT INTO hunks(commit_id,path,added,removed)
                SELECT (SELECT min(id) FROM commits), 'lib.rs',printf('%0400d',i),printf('%0400d',i)
                FROM n""", (hunks,))
        proc = subprocess.Popen([binary, "daemon", "start", "--foreground"], env=env, cwd=root)
        try:
            until = time.monotonic() + 10
            while not (path := next(home.glob("*.sock"), None)):
                if proc.poll() is not None or time.monotonic() > until:
                    raise RuntimeError("no daemon socket")
                time.sleep(.025)
            first = status(path, hunks)
            times = [status(path, hunks) for _ in range(runs)]
            with db:
                db.execute("UPDATE hunks SET added='', removed='' WHERE id=(SELECT min(id) FROM hunks)")
            changed = status(path, hunks - 1)
            print(f"PASS hunks={hunks} first_ms={first:.3f} after_write_ms={changed:.3f} "
                  f"warm_median_ms={statistics.median(times):.3f} "
                  f"warm_samples_ms={[round(t, 3) for t in times]}")
        finally:
            proc.terminate()
            proc.wait(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--hunks", type=int, default=100_000)
    parser.add_argument("--runs", type=int, default=9)
    args = parser.parse_args()
    if min(args.hunks, args.runs) < 1:
        parser.error("hunks and runs must be positive")
    for exe in args.binaries:
        subprocess.run([exe.resolve(), "--version"], check=True)
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            measure(exe.resolve(), Path(tmp), args.hunks, args.runs)
    print(f"PASS {len(args.binaries)} binaries, {args.runs} warm reads each")
