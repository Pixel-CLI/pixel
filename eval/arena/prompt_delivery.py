#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Tie one codex exec trial to its installed hook's cache and initial model context."""
import hashlib
import json
import sys
import uuid
from pathlib import Path


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def records(path):
    with path.open() as stream:
        for line in stream:
            yield json.loads(line)


def verify(scenario, transcript, home, repo, enabled):
    prompt = json.loads(scenario.read_text())["prompt"]
    threads = [row["thread_id"] for row in records(transcript) if row["type"] == "thread.started"]
    if len(threads) != 1:
        raise ValueError("expected one scored thread")
    thread = str(uuid.UUID(threads[0]))
    paths = list((home / "sessions").rglob(f"rollout-*-{thread}.jsonl"))
    if len(paths) != 1:
        raise ValueError("expected one persisted rollout for the scored thread")
    cache = repo / ".pixel" / "brief-parts" / f"{digest(thread)[:16]}-{digest(prompt)}.txt"
    # An empty cache proves the OFF hook ran for this exact session and question.
    expected = cache.read_text()
    seen_prompt = 0
    texts = []
    for row in records(paths[0]):
        if row["type"] != "response_item":
            continue
        item = row["payload"]
        if item.get("role") == "assistant" or item["type"] in {"reasoning", "function_call", "custom_tool_call"}:
            break
        if item["type"] != "message":
            continue
        for block in item.get("content", []):
            text = block.get("text", "")
            if item.get("role") == "user" and text == prompt:
                seen_prompt += 1
            if item.get("role") == "developer" and seen_prompt:
                texts.append(text)
    heads = [i for i, t in enumerate(texts) if t.startswith("[PIXEL:BRIEF]")]
    matched = ""
    if len(heads) == 1:
        for part in texts[heads[0]:]:
            if not part or not expected.startswith(matched + part):
                break
            matched += part
    ok = seen_prompt == 1 and (
        (len(heads) == 1 and bool(expected) and matched == expected)
        if enabled else (not expected and not heads)
    )
    return {"thread_id": thread, "prompt_sha256": digest(prompt), "brief_enabled": enabled,
            "cache_bytes": len(expected.encode()), "cache_sha256": digest(expected),
            "delivered_bytes": len(matched.encode()), "brief_heads": len(heads), "verified": ok}


if __name__ == "__main__":
    scenario, transcript, home, repo, enabled = sys.argv[1:]
    result = verify(Path(scenario), Path(transcript), Path(home), Path(repo), enabled == "1")
    print(json.dumps(result))
    sys.exit(0 if result["verified"] else 1)
