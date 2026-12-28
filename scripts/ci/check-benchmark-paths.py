# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Check Pixel's Rust benchmark paths against the Git trees used to judge them."""

import json
import re
import runpy
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def check(revision, fixture, paths):
    tree = subprocess.check_output(
        ["git", "ls-tree", "-rz", "--name-only", revision], cwd=ROOT
    )
    tracked = set(tree.decode(errors="surrogateescape").split("\0"))
    tracked.discard("")
    for path in sorted(set(paths) - tracked):
        yield f"{fixture.relative_to(ROOT)}: {path} is absent from {revision}"


def comparison(suite, cases):
    root = ROOT / "docs/bench" / suite
    environment = (root / "raw/environment.txt").read_text()
    corpus = re.search(r"^\s*pixel\s+([0-9a-f]{7,40})\s+rust\b", environment, re.MULTILINE)
    if not corpus:
        raise ValueError(f"{suite} has no pinned Rust corpus")
    for case, fields in cases.items():
        fixture = root / f"cases/{case}-rust.json"
        paths = []
        for row in json.loads(fixture.read_text()):
            for field in fields:
                value = row[field]
                paths.extend(value if isinstance(value, list) else [value])
        yield from check(corpus[1], fixture, paths)


def errors():
    yield from comparison("vs-gitnexus", {
        "impact": ["def_file", "truth_files"],
        "changes": ["file"],
        "path": ["from_file", "to_file"],
    })
    yield from comparison("vs-tools", {"queries": ["truth_file"]})
    graph = runpy.run_path(str(ROOT / "scripts/bench/bench-graph-edges.py"))
    rows = graph["load_set"](graph["SET"])
    yield from check(
        graph["COMMIT"], graph["SET"],
        (row[key] for row in rows for key in ("src_path", "dst_path")),
    )


if __name__ == "__main__":
    missing = list(errors())
    if missing:
        raise SystemExit("\n".join(missing))
