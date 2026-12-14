#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Race real checkouts against a cold Pixel scan in a disposable repository."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def check(binary, tmp):
    root = tmp / "repo"
    root.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull)

    def git(*args, check=True):
        return subprocess.run(
            ["git", "-c", "commit.gpgsign=false", *args],
            cwd=root, env=env, capture_output=True, timeout=10, check=check,
        )

    git("init", "-q", "-b", "first")
    (root / "tracked").write_text("original\n")
    git("add", "tracked")
    git("-c", "user.name=Test", "-c", "user.email=t@example.com", "commit", "-qm", "base")
    git("branch", "second")
    # Keep status busy enumerating paths without changing the tracked tree.
    for i in range(1800):
        directory = root / str(i)
        directory.mkdir()
        (directory / "empty").touch()

    trace = tmp / "trace.jsonl"
    attempts = failures = 0
    pixel_env = dict(env, GIT_TRACE2_EVENT=str(trace))
    with subprocess.Popen(
        [binary, "what-changed", "--base", "HEAD", "--json", "--metrics", "off"],
        cwd=root, env=pixel_env, stdout=subprocess.DEVNULL,
    ) as scan:
        try:
            deadline = time.monotonic() + 30
            while scan.poll() is None and time.monotonic() < deadline:
                branch = ("second", "first")[attempts % 2]
                checkout = git("checkout", "-q", branch, check=False)
                attempts += 1
                if checkout.returncode:
                    if b"index.lock" not in checkout.stderr:
                        checkout.check_returncode()
                    failures += 1
            if scan.wait(timeout=5):
                raise RuntimeError("Pixel scan failed")
        finally:
            if scan.poll() is None:
                scan.kill()
                scan.wait()
            subprocess.run([binary, "daemon", "stop", "."], cwd=root, env=env, timeout=10)

    starts = [json.loads(line) for line in trace.read_text().splitlines()]
    status = [e["argv"] for e in starts if e["event"] == "start" and "status" in e["argv"]]
    print(f"{attempts} checkouts, {failures} index.lock failures, {len(status)} status calls")
    return attempts >= 2 and failures == 0 and status and all(
        "--no-optional-locks" in args for args in status
    )


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as scratch:
        sys.exit(0 if check(Path(sys.argv[1]).resolve(strict=True), Path(scratch)) else 1)
