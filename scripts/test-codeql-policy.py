#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Keep real PR security scans and select Rust from the change being merged."""

import json
from pathlib import Path
import os
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = (ROOT / ".github/workflows/codeql.yml").read_text()


def step(name):
    return WORKFLOW.split(f"      - name: {name}\n", 1)[1].split("      - name:", 1)[0]


class CodeQLPolicy(unittest.TestCase):
    def test_matrix_scans_rust_inputs_in_the_pr_diff(self):
        selector = textwrap.dedent(step("Select analysis languages").split("        run: |\n")[1]
                                   .split("\n  analyze:")[0])
        self.assertIn("matrix: ${{ steps.select.outputs.matrix }}", WORKFLOW)
        self.assertIn("language: ${{ fromJSON(needs.languages.outputs.matrix) }}", WORKFLOW)
        fast = ["actions", "python", "javascript-typescript"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                subprocess.run(["git", "-c", "user.name=test", "-c", "user.email=t@example.org",
                                "-c", "commit.gpgsign=false", *args], cwd=root, check=True,
                               stdout=subprocess.DEVNULL)
            def select(event):
                output = root / ".git/output"
                output.write_text("")
                subprocess.run(["bash", "-eu", "-o", "pipefail", "-c", selector], cwd=root,
                               env=dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_OUTPUT=str(output)),
                               check=True)
                return json.loads(output.read_text().removeprefix("matrix="))
            git("init", "-q")
            git("commit", "--allow-empty", "-qm", "base")
            for path, want in [("README.md", fast), ("src/a.rs", ["rust", *fast]),
                               ("nested/Cargo.toml", ["rust", *fast]), ("Cargo.lock", ["rust", *fast]),
                               (".github/workflows/codeql.yml", ["rust", *fast])]:
                with self.subTest(path=path):
                    file = root / path
                    file.parent.mkdir(parents=True, exist_ok=True)
                    file.write_text("changed")
                    git("add", path)
                    git("commit", "-qm", path)
                    self.assertCountEqual(select("pull_request"), want)
            git("mv", "src/a.rs", "notes.txt")
            git("commit", "-qm", "rename away from Rust")
            self.assertCountEqual(select("pull_request"), ["rust", *fast])
            git("commit", "--allow-empty", "-qm", "no changes")
            for event in ("push", "schedule", "workflow_dispatch"):
                self.assertCountEqual(select(event), ["rust", *fast])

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
