#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Pair two optimized pixel-cli unit-test executables on one trusted, frozen local checkout.

Build each revision (both need the measurement test) with
cargo test --locked --profile dev-release -p pixel-cli --bin pixel --no-run
and copy the executable Cargo reports before rebuilding. Then run

    python3 -I scripts/bench/probe-deadlines.py ROOT BEFORE AFTER --reps 3

Use a disposable local clone with the same history for both arms. Run without other
writers. The steps read the tree and local Git history directly. No agent, plugins,
index, transcript or daemon is involved. Startup is outside the Rust step timer.
Use --remaining-ms to replay a tighter residual budget after retrieval. Results
describe isolated steps, without gate selection, parallel contention or merging.
Only the JSON lines on stdout are intended to be shared. Keep test pipes private.
"""
import argparse
import json
import math
import os
from pathlib import Path
import subprocess
import sys

TEST = "execution_brief::probes::tests::measure_step_deadline"
HISTORY = (
    "Which commit introduced the password reset?",
    "Which commit introduced the application controller?",
    "Which commit introduced the retry backoff strategy?",
)
CASES = {
    "history-fallback": HISTORY,
    "cand-k-commit-patch": HISTORY,
    "name-files": (
        "Which files define the application controller?",
        "Which files define the application record?",
        "Which modules handle password reset tokens?",
        "Which files define the payment gateway adapter?",
    ),
    "error-origin": (
        "Where is the error message for invalid password reset token generated?",
        'Where is the error "invalid authentication credentials" generated?',
        "What produces the error message for an expired invalid authorization token in the request handler?",
    ),
}


def sample(exe, request):
    child = subprocess.run(
        [str(exe), "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"],
        input=json.dumps(request).encode(), capture_output=True, timeout=30, check=True,
        env={k: os.environ[k] for k in ("PATH", "HOME", "TMPDIR") if k in os.environ},
    )
    marker = b"PIXEL_SAMPLE="
    if child.stdout.count(marker) != 1:
        raise ValueError
    row = json.loads(child.stdout.split(marker)[1].splitlines()[0])
    if (row["outcome"] not in ("ok", "timeout", "empty")
            or any(type(row[k]) is not int or row[k] < 0 for k in ("ms", "bytes"))
            or (row["outcome"] == "ok") != (row["bytes"] > 0)
            or not isinstance(row["digest"], list) or len(row["digest"]) != 32):
        raise ValueError
    return row


def summary(rows):
    times = sorted(row["ms"] for row in rows)
    return {
        "runs": len(rows),
        "timeouts": sum(row["outcome"] == "timeout" for row in rows),
        "nonempty": sum(row["outcome"] == "ok" for row in rows),
        "bytes": sum(row["bytes"] for row in rows),
        "p50_ms": times[math.ceil(len(times) * .5) - 1],
        "p95_ms": times[math.ceil(len(times) * .95) - 1],
    }


def compare(name, pairs):
    changes = sum(a["outcome"] == "ok" and a["digest"] != b["digest"] for a, b in pairs)
    lost = sum(a["outcome"] != "timeout" and b["outcome"] == "timeout" for a, b in pairs)
    return dict(step=name, before=summary([a for a, _ in pairs]), after=summary([b for _, b in pairs]),
                changed_or_lost_evidence=changes, new_timeouts=lost, passed=not (changes or lost))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("root", type=Path)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--step", choices=CASES, action="append")
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--remaining-ms", type=int, default=3000)
    args = parser.parse_args()
    if args.reps <= 0 or not 0 < args.remaining_ms <= 3000 or not (args.root / ".git").exists():
        parser.error("expected a Git checkout, positive repetitions and 1..3000 ms")
    failures = 0
    for name in args.step or CASES:
        pairs = []
        for rep in range(args.reps):
            for i, prompt in enumerate(CASES[name]):
                request = dict(root=str(args.root.resolve()), prompt=prompt, step=name,
                               remaining_ms=args.remaining_ms)
                arms = (args.before.resolve(), args.after.resolve())
                order = (rep + i) % 2
                rows = [sample(arms[j], request) for j in (order, 1 - order)]
                pairs.append((rows[order], rows[1 - order]))
        report = compare(name, pairs)
        failures += not report["passed"]
        print(json.dumps(report), flush=True)
    return int(bool(failures))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, IndexError, KeyError, TypeError, subprocess.SubprocessError):
        sys.exit("Measurement failed. Verify the checkout and both test executables locally.")
