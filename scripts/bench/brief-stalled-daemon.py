#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Measure isolated prompt-submit hooks against a daemon answering only ping."""
import json
import os
from pathlib import Path
import socket
import statistics
import math
import subprocess
import sys
import tempfile
import threading
import time

CASES = {
    "literal": "Where is ChargePayment defined?",
    "prose": "the ledger must calculate disputed refunds",
    "missing": "the calendar misses upcoming astronomy observations",
}


def measure(binary, count):
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        base = Path(tmp).resolve()
        src, home = base / "repo", base / "home"
        src.mkdir()
        home.mkdir()
        env = dict(PATH=os.environ["PATH"], HOME=str(home), XDG_RUNTIME_DIR=str(home),
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   PIXEL_DAEMON_AUTO_START="0", PIXEL_BRIEF="1")

        def run(*args, payload=None):
            return subprocess.run(args, cwd=src, env=env, input=payload, text=True,
                                  capture_output=True, check=True, timeout=12).stdout

        run("git", "init", "-q")
        (src / "payments.go").write_text("package commerce\nfunc ChargePayment() {}\n")
        (src / "ledger.go").write_text("package commerce\n// calculate disputed refunds in the ledger\nfunc Refund() {}\n")
        for i in range(50):
            (src / f"unrelated{i}.go").write_text(f"package widgets\nfunc Unrelated{i}() {{}}\n")
        run("git", "add", ".")
        run("git", "-c", "user.name=Bench", "-c", "user.email=bench@example.org", "commit", "-qm", "base")
        run(binary, "build-index", ".")
        run(binary, "daemon", "start", ".")
        try:
            path, = home.glob("pixel-*.sock")
            with socket.socket(socket.AF_UNIX) as s:
                s.settimeout(2)
                s.connect(str(path))
                s.sendall(b'{"op":"ping"}\n')
                ping = s.makefile("rb").readline()
                assert json.loads(ping)["ok"]
        finally:
            run(binary, "daemon", "stop", ".")
        path.unlink(missing_ok=True)
        with socket.socket(socket.AF_UNIX) as server:
            server.bind(str(path))
            server.listen()
            server.settimeout(.2)
            waiting = []
            done = threading.Event()

            def responder():
                while not done.is_set():
                    try:
                        conn, _ = server.accept()
                    except TimeoutError:
                        continue
                    conn.settimeout(2)
                    data = conn.makefile("rb").readline()
                    if data and json.loads(data)["op"] == "ping":
                        conn.sendall(ping)
                        conn.close()
                    else:
                        waiting.append(conn)

            worker = threading.Thread(target=responder, daemon=True)
            worker.start()
            samples = []
            try:
                for i in range(count):
                    for case, prompt in CASES.items():
                        payload = json.dumps(dict(prompt=prompt, cwd=str(src), session_id=f"{i}-{case}", brief_only=True))
                        start = time.monotonic()
                        reply = run(binary, "run-hook", "task-event", "--provider", "pi",
                                    "--event", "prompt-submit", payload=payload)
                        wall = round(1000 * (time.monotonic() - start))
                        result = json.loads(reply).get("context", "") or ""
                        rec = json.loads((src / ".pixel/brief-decisions.jsonl").read_text().splitlines()[-1])
                        expected = {"literal": "payments.go:2", "prose": "ledger.go", "missing": None}[case]
                        ok = (expected in result if expected else not result) and wall < 3000
                        print(case, wall, rec["signal"], len(result.encode()), rec["stages"],
                              "PASS" if ok else "FAIL", flush=True)
                        samples.append((wall, ok))
            finally:
                done.set()
                worker.join(3)
                for conn in waiting:
                    conn.close()
            assert waiting, "the fixture never received a daemon query"
        times = sorted(t for t, _ in samples)
        passed = sum(ok for _, ok in samples)
        print(binary, f"{passed}/{len(samples)} median_ms={statistics.median(times)} p95_ms={times[math.ceil(.95 * len(times))-1]} max_ms={max(times)}")
        return passed == len(samples)


if __name__ == "__main__":
    sys.exit(not measure(str(Path(sys.argv[1]).resolve()), int(sys.argv[2])))
