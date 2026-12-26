#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Keep real security scans of every language on every pull request."""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = (ROOT / ".github/workflows/codeql.yml").read_text()


def step(name):
    return WORKFLOW.split(f"      - name: {name}\n", 1)[1].split("      - name:", 1)[0]


class CodeQLPolicy(unittest.TestCase):
    def test_every_run_scans_every_language_main_has_a_configuration_for(self):
        # The ruleset's code-scanning rule compares a pull request with main: one
        # configuration main has and the pull request lacks blocks the merge
        # ("1 configuration not found") while every required check is green.
        analyze = WORKFLOW.split("\njobs:\n", 1)[1]
        self.assertEqual(re.findall(r"^  ([\w-]+):$", analyze, re.M), ["analyze"])
        matrix = re.search(r"^        language: \[(.+)\]$", analyze, re.M)
        self.assertIsNotNone(matrix, "the language list must be literal, not computed from the change")
        self.assertCountEqual(matrix[1].split(", "), ["rust", "actions", "python", "javascript-typescript"])
        job = analyze.split("    steps:\n", 1)[0]
        for skip in ("if:", "needs:", "exclude:"):
            self.assertNotIn(skip, job)

    def test_security_feedback_runs_after_every_merge_and_every_night(self):
        self.assertIn("  push:\n    branches: [main]\n", WORKFLOW)
        self.assertIn('    - cron: "41 5 * * *"', WORKFLOW)
        self.assertIn("  workflow_dispatch:\n", WORKFLOW)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", WORKFLOW)
        self.assertIn("github.event_name == 'push' && github.sha || github.ref", WORKFLOW)

    def test_each_pr_still_initializes_and_uploads_actual_results(self):
        self.assertIn("  pull_request:\n    branches: [main]\n", WORKFLOW)
        for name, action in (("Initialize CodeQL", "init"), ("Analyze and upload results", "analyze")):
            body = step(name)
            self.assertNotIn("if:", body)
            self.assertIn(f"uses: github/codeql-action/{action}@", body)
        self.assertIn("category: /language:${{ matrix.language }}", WORKFLOW)
        self.assertNotIn("paths-ignore:", WORKFLOW)
        self.assertNotIn("paths:", WORKFLOW)
        self.assertNotIn("queries:", WORKFLOW)
        self.assertIn("build-mode: none", WORKFLOW)

    def test_branch_dispatch_cannot_publish_executable_cache_to_main(self):
        save = step("Save Rust extraction cache from main")
        self.assertIn("github.ref == 'refs/heads/main'", save)
        self.assertIn("github.event_name != 'pull_request'", save)
        self.assertNotIn("always()", save)
        self.assertIn("CODEQL_EXTRACTOR_RUST_OPTION_CARGO_TARGET_DIR=$RUNNER_TEMP/codeql-rust-target", WORKFLOW)
        self.assertIn("${{ runner.temp }}/codeql-rust-target", step("Restore Rust extraction cache"))
        self.assertNotIn("ref:", WORKFLOW)  # Dispatch scans its selected branch.

    def test_policy_contract_is_run_by_ci_and_optional_local_gates(self):
        for path in (".github/workflows/ci.yml", "scripts/ci/gates.sh"):
            self.assertIn("python3 scripts/test-codeql-policy.py", (ROOT / path).read_text())


if __name__ == "__main__":
    unittest.main()
