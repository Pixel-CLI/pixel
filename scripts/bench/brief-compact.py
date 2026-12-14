#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Measure Pixel content bytes and definition locations on an indexed Pixel checkout.
Run: python3 scripts/bench/brief-compact.py <pixel binary> <prepared Pixel checkout>
Both arms use the same binary and index, no model. No claim about billed cost.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

CASES = [
    ("Where is GraphStore defined and how does GraphStore::open configure SQLite?", "crates/pixel-graph/src/store.rs", "pub struct GraphStore "),
    ("Where is the function probe_deadline defined and used?", "crates/pixel/src/execution_brief/chain.rs", "fn probe_deadline("),
    ("Who calls brief_extension_source in pi_global.rs?", "crates/pixel-setup/src/pi_global.rs", "fn brief_extension_source("),
    ("How does finish_with_record build a brief?", "crates/pixel/src/execution_brief/chain.rs", "fn finish_with_record("),
    ("What does op_status return in crates/pixel-daemon/src/api.rs?", "crates/pixel-daemon/src/api.rs", "fn op_status("),
]


def main(binary, root):
    root = Path(root).resolve()
    exe = str(Path(binary).resolve())
    env = dict(os.environ, PIXEL_METRICS="0", PIXEL_BRIEF_CONTEXT="0",
               PIXEL_BRIEF_DEDUPE="0", PIXEL_BRIEF_LOG="0", PIXEL_BRIEF="1")
    rows = []
    for i, (prompt, path, signature) in enumerate(CASES):
        source = (root / path).read_text().splitlines()
        line = next(k for k, s in enumerate(source, 1) if signature in s)
        pattern = rf"^### {re.escape(path)}:(\d+)(?:-(\d+))?(?: — |$)"
        row = {"symbol": signature, "line": line}
        for mode in ([0, 1] if i % 2 == 0 else [1, 0]):
            cmd = [exe, "run-hook", "task-event", "--provider", "pi", "--event", "prompt-submit"]
            payload = dict(hook_event_name="UserPromptSubmit", cwd=str(root), prompt=prompt,
                           session_id="compact-replay", brief_only=True)
            raw = subprocess.check_output(cmd, cwd=root, input=json.dumps(payload).encode(),
                                          env=dict(env, PIXEL_BRIEF_COMPACT=str(mode)), timeout=20)
            text = json.loads(raw).get("context") or ""
            found = any(int(a) <= line <= int(b or a) for a, b in re.findall(pattern, text, re.M))
            row["compact" if mode else "normal"] = {"bytes": len(text.encode()), "definition": found}
        rows.append(row)
        print(json.dumps(row), flush=True)
    for arm in ("normal", "compact"):
        print(arm, "bytes", sum(r[arm]["bytes"] for r in rows),
              "definition hits", sum(r[arm]["definition"] for r in rows), "/", len(rows))
    return int(any(not r["normal"]["definition"] or not r["compact"]["definition"]
                   or r["compact"]["bytes"] > 2048 for r in rows))


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
