#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Rerun a failed Actions run when GitHub never gave one of its jobs a machine.

GitHub drops a hosted job after about 15 minutes without a runner. Nothing ran,
so a rerun hides no defect; a job that did run and failed is never retried.
rerun-unassigned.yml calls this when a workflow with a macOS lane completes.

usage: rerun-unassigned.py <run id> [--dry-run]
"""

import json
import os
import subprocess
import sys

UNASSIGNED = "The job was not acquired by Runner of type hosted"
# Total attempts, the first included: about two hours of waiting at most.
MAX_ATTEMPTS = 8


def api(path, method="GET"):
    out = subprocess.run(["gh", "api", "-X", method, path], check=True,
                         capture_output=True, text=True).stdout
    return json.loads(out) if out.strip() else None


def unassigned(repo, job):
    """True only for a job that never started and carries GitHub's own reason."""
    if job["conclusion"] not in ("cancelled", "failure") or job.get("runner_name"):
        return False
    notes = api(f"repos/{repo}/check-runs/{job['id']}/annotations?per_page=100")
    return any(UNASSIGNED in (note.get("message") or "") for note in notes)


def decide(repo, run):
    """(rerun?, reason) for the run's latest attempt."""
    if run["status"] != "completed" or run["conclusion"] != "failure":
        return False, f"run is {run['status']}/{run['conclusion']}, not a completed failure"
    if run["run_attempt"] >= MAX_ATTEMPTS:
        return False, f"attempt {run['run_attempt']} of {MAX_ATTEMPTS}: giving up"
    jobs, page = [], 1
    while True:
        data = api(f"repos/{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}"
                   f"/jobs?per_page=100&page={page}")
        jobs += data["jobs"]
        if not data["jobs"] or len(jobs) >= data["total_count"]:
            break
        page += 1
    waiting = [job for job in jobs if unassigned(repo, job)]
    if not waiting:
        return False, "no job was left without a runner"
    # A cancelled sibling is fail-fast's doing. A failed one is a real verdict.
    failed = [job["name"] for job in jobs if job["conclusion"] not in
              ("success", "skipped", "neutral", "cancelled") and job not in waiting]
    if failed:
        return False, "a job really failed: " + ", ".join(failed)
    return True, "no runner for: " + ", ".join(job["name"] for job in waiting)


def main(argv):
    args = [arg for arg in argv if arg != "--dry-run"]
    if len(args) != 1 or not args[0].isdigit():
        print(__doc__, file=sys.stderr)
        return 2
    repo = os.environ["GITHUB_REPOSITORY"]
    # Live state, not the event's copy: a maintainer may have rerun it already.
    run = api(f"repos/{repo}/actions/runs/{args[0]}")
    rerun, reason = decide(repo, run)
    print(f"{run['name']} {run['id']} attempt {run['run_attempt']}: "
          f"{'rerun' if rerun else 'left alone'} ({reason})")
    if rerun and "--dry-run" not in argv:
        api(f"repos/{repo}/actions/runs/{run['id']}/rerun-failed-jobs", "POST")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
