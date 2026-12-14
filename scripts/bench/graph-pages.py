#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Warm daemon requests on a real symbol pair and N unrelated graph file rows.

python3 -I scripts/bench/graph-pages.py BEFORE AFTER --files 100000 --runs 9

Build each CLI with cargo build --locked --profile dev-release --no-default-features
-p pixel-cli. This isolates graph file cardinality. The tree and search index
stay tiny, so this measures neither cold startup nor a full monorepo.
"""

import argparse
import json
import os
from pathlib import Path
import socket
import sqlite3
import statistics
import subprocess
import tempfile
import time
from contextlib import closing


CASES = {
    "status": dict(op="status"),
    "who-calls": dict(op="uses", uid_or_name="threshold", role="callers"),
    "find-symbol": dict(op="symbol", name="threshold"),
    "list-signatures": dict(op="skeleton", file="lib.rs"),
    "pack-context": dict(op="context", uid="threshold"),
    "find-code": dict(op="resolve", phrase="threshold"),
    "find-code-weak": dict(op="resolve", phrase="garnet phase startup"),
}


def ask(path, op):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(15)
        sock.connect(str(path))
        sock.sendall(json.dumps(op).encode() + b"\n")
        with sock.makefile() as stream:
            reply = json.loads(stream.readline())
    if not reply["ok"]:
        raise RuntimeError(reply["error"])
    result = reply["result"]
    return result["graph"] if op["op"] == "status" else result


def measure(binary, home, files, runs):
    root = home / "repo"
    root.mkdir()
    env = dict(os.environ, HOME=str(home), XDG_RUNTIME_DIR=str(home),
               GIT_CONFIG_GLOBAL="/dev/null", GIT_AUTHOR_NAME="Test", GIT_COMMITTER_NAME="Test",
               GIT_AUTHOR_EMAIL="test@example.com", GIT_COMMITTER_EMAIL="test@example.com",
               PIXEL_DAEMON_AUTO_START="0", PIXEL_METRICS="0")
    (root / "lib.rs").write_text(
        'pub fn threshold() -> i32 { 4 }\npub fn configure() -> i32 { threshold() }\n'
        'pub fn message() -> &\'static str { "garnet login required" }\n')
    (root / ".gitignore").write_text(".pixel/\n")
    for cmd in [["git", "init", "-q"], ["git", "add", "."], ["git", "commit", "-qm", "fixture"],
                [binary, "prepare-repo", "--no-daemon", "--json"]]:
        subprocess.run(cmd, cwd=root, env=env, stdout=subprocess.DEVNULL, check=True, timeout=60)
    proc = subprocess.Popen([binary, "daemon", "start", "--foreground"], env=env, cwd=root)
    try:
        until = time.monotonic() + 10
        while not (path := next(home.glob("*.sock"), None)):
            if proc.poll() is not None or time.monotonic() > until:
                raise RuntimeError("no daemon socket")
            time.sleep(.025)
        ask(path, CASES["who-calls"])
        with closing(sqlite3.connect(root / ".pixel/graph.v2.db")) as db:
            db.execute("""
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?)
                INSERT INTO files(path,blob_oid,lang)
                SELECT printf('modules/team_%06d/src/page%d.rs',i,i), 'aaaabbbbccccdddd','rust'
                FROM n""", (files,))
            db.commit()
        reference = {name: ask(path, op) for name, op in CASES.items()}
        if (reference["status"]["files"] != files + 1
                or reference["who-calls"]["edges"][0]["symbol"]["name"] != "configure"
                or reference["find-code-weak"]["tier"] != "t2"):
            raise RuntimeError(f"unexpected fixture: {reference}")
        timings = {name: [] for name in CASES}
        for _ in range(runs):
            for name, op in CASES.items():
                started = time.monotonic_ns()
                result = ask(path, op)
                timings[name].append((time.monotonic_ns() - started) / 1e6)
                if result != reference[name]:
                    raise RuntimeError(f"{name} result changed during measurement")
        return reference, timings
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--files", type=int, default=100_000)
    parser.add_argument("--runs", type=int, default=9)
    args = parser.parse_args()
    if min(args.files, args.runs) < 1:
        parser.error("files and runs must be positive")
    baseline = None
    for binary in args.binaries:
        binary = binary.resolve()
        subprocess.run([binary, "--version"], check=True)
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            results, timings = measure(binary, Path(tmp), args.files, args.runs)
        if baseline is None:
            baseline = results
        for name, times in timings.items():
            if baseline[name] != results[name]:
                raise RuntimeError(f"{name} result differs from baseline")
            print(f"PASS {name} median_ms={statistics.median(times):.3f} "
                  f"samples_ms={[round(t, 3) for t in times]}")
        print(f"PASS {len(CASES)} warm requests x {args.runs}, graph={results['status']}")


if __name__ == "__main__":
    main()
