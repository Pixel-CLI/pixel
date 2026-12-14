#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Check first paths in Pi hook replies from two sibling packages."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


ASK = "Where is ChargePayment defined?"
FILE = "ChargePayment.go" if "--same-name" in sys.argv else "pay.go"
A = f"services/a/{FILE}"
B = f"services/b/{FILE}"
SHARED = "shared/pay.go"
CASES = [
    (".", ASK, A),
    ("services/a", ASK, A),
    ("services/b", ASK, B),
    ("services/b", f"Where is ChargePayment defined in {A}?", A),
    ("services/a", f"Where is ChargePayment defined in {B}?", B),
    ("services/b", "Where is ValidateLedger defined?", SHARED),
]


def measure(binary):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        src, home = root / "repo", root / "home"
        src.mkdir()
        home.mkdir()
        env = dict(PATH=os.environ["PATH"], HOME=str(home), XDG_RUNTIME_DIR=str(home),
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   PIXEL_DAEMON_AUTO_START="0", PIXEL_BRIEF="1")

        def run(*args, payload=None):
            return subprocess.run(args, cwd=src, env=env, input=payload, text=True,
                                  capture_output=True, check=True, timeout=15).stdout

        run("git", "init", "-q")
        for file in [A, B, SHARED]:
            path = src / file
            path.parent.mkdir(parents=True)
            name = "ValidateLedger" if file == SHARED else "ChargePayment"
            path.write_text(f"package {path.parent.name}\nfunc {name}() {{}}\n")
        run("git", "add", ".")
        run("git", "-c", "user.name=Bench", "-c", "user.email=bench@example.org", "commit", "-qm", "base")
        run(binary, "search-content", "-F", "ChargePayment", "-l", "--no-daemon", ".")
        passed = 0
        for route in ["text", "graph"]:
            if route == "graph":
                run(binary, "rebuild-graph", ".")
            for i, (folder, prompt, expected) in enumerate(CASES):
                payload = json.dumps(dict(prompt=prompt, cwd=str(src / folder),
                                          session_id=f"{route}-{i}", brief_only=True))
                reply = run(binary, "run-hook", "task-event", "--provider", "pi",
                            "--event", "prompt-submit", payload=payload)
                result = json.loads(reply).get("context", "") or ""
                files = re.findall(r"(?:services/[ab]|shared)/\w+\.go:[12]\b", result)
                ok = bool(files) and files[0].startswith(expected + ":") and expected + ":2" in files
                ok &= ("text fallback" in result) == (route == "text")
                if prompt == ASK:
                    ok &= {f.split(":")[0] for f in files} == {A, B}
                print(route, folder, prompt, expected, files, "PASS" if ok else "FAIL")
                passed += ok
        total = 2 * len(CASES)
        print(binary, f"{passed}/{total}")
        return passed == total


if __name__ == "__main__":
    sys.exit(not measure(str(Path(sys.argv[1]).resolve())))
