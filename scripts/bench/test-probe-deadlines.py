#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Exercise the public output boundary with adversarial local measurements."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

DRIVER = Path(__file__).with_name("probe-deadlines.py")
PRIVATE = "private-canary"


class DeadlineTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / PRIVATE
        (self.root / ".git").mkdir(parents=True)

    def exe(self, name, outcome, ms, digest="a"):
        path = self.root / name
        row = dict(ms=ms, bytes=20 if outcome == "ok" else 0, outcome=outcome,
                   digest=[ord(digest)] * 32, path=PRIVATE)
        path.write_text("#!/bin/sh\necho private-canary >&2\necho 'PIXEL_SAMPLE="
                        + json.dumps(row) + "'\n")
        path.chmod(0o700)
        return path

    def pair(self, left, right, status):
        result = subprocess.run(
            [sys.executable, "-I", DRIVER, self.root, left, right, "--step", "history-fallback", "--reps", "2"],
            capture_output=True, text=True, check=False,
        )
        self.assertNotIn(PRIVATE, result.stdout + result.stderr)
        self.assertNotIn("digest", result.stdout + result.stderr)
        self.assertEqual(result.returncode, status)
        return result.stdout

    def test_alternation_keeps_each_arm_and_distinguishes_empty_from_timeout(self):
        row = json.loads(self.pair(self.exe("a", "timeout", 900), self.exe("b", "empty", 19), 0))
        self.assertEqual(row["before"], dict(runs=6, timeouts=6, nonempty=0, bytes=0, p50_ms=900, p95_ms=900))
        self.assertEqual(row["after"], dict(runs=6, timeouts=0, nonempty=0, bytes=0, p50_ms=19, p95_ms=19))

    def test_replacing_success_with_a_timeout_or_different_evidence_fails(self):
        left = self.exe("a", "ok", 50)
        changed = json.loads(self.pair(left, self.exe("b", "ok", 5, "b"), 1))
        self.assertEqual(changed["changed_or_lost_evidence"], 6)
        lost = json.loads(self.pair(left, self.exe("c", "timeout", 50), 1))
        self.assertEqual(lost["new_timeouts"], 6)

    def test_missing_binary_and_invalid_sample_fail_without_echoing_input(self):
        valid = self.exe("a", "ok", 50)
        self.assertEqual(self.pair(valid, self.root / "missing", 1), "")
        self.assertEqual(self.pair(valid, self.exe("c", "ok", PRIVATE), 1), "")


if __name__ == "__main__":
    unittest.main()
