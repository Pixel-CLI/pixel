#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Contract of scripts/ci/rerun-unassigned.py: only a run that lost a job to a
missing runner is rerun. Retrying a real failure would turn a flaky or broken
release green by repetition; retrying without a limit would loop for ever."""

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import re
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github/workflows"
spec = importlib.util.spec_from_file_location("rerun", ROOT / "scripts/ci/rerun-unassigned.py")
rerun = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rerun)

NO_RUNNER = "The job was not acquired by Runner of type hosted even after multiple attempts"
QUEUE_NOTICE = "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."


def job(name, conclusion, runner="", notes=()):
    return {"name": name, "conclusion": conclusion, "runner_name": runner, "notes": notes}


MAC = job("Build aarch64-apple-darwin", "cancelled", notes=(QUEUE_NOTICE, NO_RUNNER))
LINUX = job("Build x86_64-unknown-linux-musl", "success", "GitHub Actions 1")


class Rerun(unittest.TestCase):
    def posts(self, jobs, attempt=1, conclusion="failure", status="completed", args=(), page=100):
        jobs = [{**j, "id": i} for i, j in enumerate(jobs)]
        run = {"id": 7, "name": "Release", "status": status, "conclusion": conclusion, "run_attempt": attempt}
        sent = []

        def api(path, method="GET"):
            if method == "POST":
                return sent.append(path)
            if path.endswith("/runs/7"):
                return run
            if "/annotations" in path:
                note = jobs[int(re.search(r"check-runs/(\d+)", path)[1])]["notes"]
                return [{"message": text} for text in note]
            # The latest attempt only: an earlier one's jobs are history.
            self.assertIn(f"/attempts/{attempt}/jobs", path)
            start = (int(re.search(r"&page=(\d+)", path)[1]) - 1) * page
            return {"total_count": len(jobs), "jobs": jobs[start:start + page]}

        with patch.object(rerun, "api", api), patch.dict(os.environ, GITHUB_REPOSITORY="o/r"), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(rerun.main(["7", *args]), 0)
        return sent

    def test_a_job_without_a_runner_is_rerun_with_only_the_failed_jobs(self):
        self.assertEqual(self.posts([LINUX, MAC, job("Publish", "skipped")]),
                         ["repos/o/r/actions/runs/7/rerun-failed-jobs"])

    def test_a_sibling_cancelled_by_fail_fast_does_not_block_the_rerun(self):
        self.assertEqual(len(self.posts([job("Build linux", "cancelled", "GitHub Actions 2"), MAC])), 1)

    def test_a_real_failure_is_never_retried(self):
        failed = job("Test", "failure", "GitHub Actions 3")
        for jobs in ([failed], [failed, MAC], [job("Test", "timed_out", "GitHub Actions 3"), MAC]):
            with self.subTest(jobs=[j["conclusion"] for j in jobs]):
                self.assertEqual(self.posts(jobs), [])

    def test_the_queue_notice_alone_is_not_a_missing_runner(self):
        # GitHub puts it on every macOS job, the successful ones included.
        self.assertEqual(self.posts([job("Smoke", "cancelled", notes=(QUEUE_NOTICE,))]), [])

    def test_a_job_that_ran_is_not_unassigned_whatever_it_printed(self):
        # A job can write its own annotations.
        self.assertEqual(self.posts([job("Smoke", "failure", "GitHub Actions 4", (NO_RUNNER,))]), [])

    def test_the_attempts_are_bounded(self):
        self.assertEqual(len(self.posts([MAC], attempt=rerun.MAX_ATTEMPTS - 1)), 1)
        self.assertEqual(self.posts([MAC], attempt=rerun.MAX_ATTEMPTS), [])

    def test_a_run_already_rerun_or_cancelled_by_hand_is_left_alone(self):
        self.assertEqual(self.posts([MAC], status="queued", conclusion=None), [])
        self.assertEqual(self.posts([MAC], conclusion="cancelled"), [])

    def test_a_real_failure_on_a_later_page_still_counts(self):
        self.assertEqual(self.posts([MAC, LINUX, job("Test", "failure", "GitHub Actions 3")], page=1), [])

    def test_dry_run_sends_nothing(self):
        self.assertEqual(self.posts([MAC], args=("--dry-run",)), [])

    def test_every_workflow_with_a_macos_lane_is_watched(self):
        watched = re.search(r"^    workflows: \[(.+)\]$", (WORKFLOWS / "rerun-unassigned.yml").read_text(), re.M)
        # release-build.yml is called by release.yml: its jobs belong to that run.
        lanes = {re.search(r"^name: (.+)$", text, re.M)[1]
                 for path in WORKFLOWS.glob("*.yml") if path.name != "release-build.yml"
                 for text in [path.read_text()]
                 if re.search(r"^[^#\n]*\bmacos-\d", text, re.M)}
        self.assertEqual(set(watched[1].split(", ")), lanes)


if __name__ == "__main__":
    unittest.main()
