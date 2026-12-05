#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
"""Fail-closed audit and receipt wrapper for disposable arena Codex hooks."""

from __future__ import annotations

from collections import Counter
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

PIXEL = "/usr/local/bin/pixel"
EVENTS = (
    "session-start", "prompt-submit", "pre-tool-use", "post-tool-use", "stop",
    "session-end", "subagent-start", "subagent-stop", "interrupt",
)
ALLOWED = {
    (PIXEL, "run-hook", "prompt-submit", "--provider", "codex"),
    (PIXEL, "run-hook", "metrics", "--provider", "codex"),
    *((PIXEL, "run-hook", "task-event", "--provider", "codex", "--event", event)
      for event in EVENTS),
}
SOURCE_NAMES = {"hooks.json", "config.toml", "requirements.toml", "plugin.json", "installed_plugins.json"}


def commands(value: object):
    if isinstance(value, dict):
        if "type" in value:
            if (
                value.get("type") != "command"
                or not isinstance(value.get("command"), str)
                or set(value) - {"type", "command", "timeout"}
            ):
                raise RuntimeError("non-command or unsupported Codex hook object is configured")
            yield value["command"]
            return
        if "hooks" in value:
            if set(value) - {"hooks", "matcher"} or not isinstance(value["hooks"], list):
                raise RuntimeError("unrecognized Codex hook container shape")
            if "matcher" in value and not isinstance(value["matcher"], str):
                raise RuntimeError("unrecognized Codex hook matcher shape")
            yield from commands(value["hooks"])
            return
        if "command" in value or "prompt" in value or "agent" in value:
            raise RuntimeError("Codex hook command has no supported command type")
        for key, child in value.items():
            if key != "enabled":
                yield from commands(child)
    elif isinstance(value, list):
        for child in value:
            yield from commands(child)
    elif value not in (None, False, ""):
        raise RuntimeError("unrecognized nonempty Codex hook-tree leaf")


def source_files(roots: list[Path]) -> list[Path]:
    found: set[Path] = set()
    for root in roots:
        if root.is_file():
            if root.name in SOURCE_NAMES:
                found.add(root)
            continue
        if not root.is_dir():
            continue
        for directory, dirs, files in os.walk(root):
            dirs[:] = [name for name in dirs if name not in {"sessions", "logs", "state"}]
            found.update(Path(directory) / name for name in files if name in SOURCE_NAMES)
    return sorted(found)


def parse(path: Path):
    text = path.read_text()
    if path.suffix == ".json":
        return json.loads(text)
    import tomllib
    return tomllib.loads(text)


def installed_commands() -> dict[str, list[str]]:
    """Compare the literal shell strings; quoted operators are not a shell parser."""
    groups = {}
    for event in EVENTS:
        name = "".join(word.title() for word in event.split("-"))
        name = "UserPromptSubmit" if event == "prompt-submit" else name
        command = f"'{PIXEL}' run-hook task-event --provider codex --event {event}"
        groups[name] = (
            [f"{command} --part {part}/3 || true" for part in range(1, 4)]
            if event == "prompt-submit" else [f"{command} || true"]
        )
    groups["PostToolUse"].append(f"'{PIXEL}' run-hook metrics --provider codex || true")
    return groups


def check_trust(repo: Path, expected: list[str], hook_file: Path) -> None:
    """Ask the same Codex binary that will run the task; never create trust."""
    with subprocess.Popen(["codex", "app-server"], cwd=repo, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as server:
        def send(message):
            server.stdin.write(json.dumps(message) + "\n")
            server.stdin.flush()

        def request(number, method, params):
            send({"id": number, "method": method, "params": params})
            for line in server.stdout:
                response = json.loads(line)
                if response.get("id") == number:
                    if "result" not in response:
                        raise RuntimeError(f"Codex rejected {method}")
                    return response["result"]
            raise RuntimeError(f"Codex closed before answering {method}")

        try:
            request(1, "initialize", {"clientInfo": {"name": "pixel-arena", "version": "1"},
                                     "capabilities": {"experimentalApi": True}})
            send({"method": "initialized"})
            entries = request(2, "hooks/list", {"cwds": [str(repo)]})["data"]
            if len(entries) != 1 or entries[0].get("errors"):
                raise RuntimeError("Codex could not enumerate the arena hooks")
            actual = entries[0]["hooks"]
            if Counter(h.get("command") for h in actual) != Counter(expected):
                raise RuntimeError("effective Codex commands differ from the audited registry")
            if any(not h["enabled"] or h["trustStatus"] != "trusted"
                   or h["sourcePath"] != str(hook_file) for h in actual):
                raise RuntimeError("review the installed hooks in Codex /hooks before running the arena")
        finally:
            server.terminate()


def audit(
    arm: str, codex_home: Path, repo: Path, receipt: Path, rep: str,
    system_codex: Path = Path("/etc/codex"), require_trust: bool = False,
) -> None:
    if not receipt.is_absolute():
        raise RuntimeError("audit receipt path must be absolute")
    hook_file = codex_home / "hooks.json"
    files = source_files([codex_home, repo / ".codex", system_codex])
    found = {}
    for path in files:
        value = parse(path)
        if not isinstance(value, dict):
            raise RuntimeError(f"invalid Codex configuration in {path}")
        if path.name in {"config.toml", "requirements.toml", "installed_plugins.json"} and value.get("plugins"):
            raise RuntimeError(f"plugin registry present in {path}")
        tree = value.get("hooks", {})
        if path.suffix == ".toml" and isinstance(tree, dict):
            tree = {key: item for key, item in tree.items() if key != "state"}
        if not tree:
            continue
        if path != hook_file or arm == "raw":
            raise RuntimeError(f"unexpected hook source in {path}")
        if not isinstance(tree, dict):
            raise RuntimeError(f"invalid hook registry in {path}")
        found = {event: list(commands(groups)) for event, groups in tree.items()}
    if arm == "pixel" and found != installed_commands():
        raise RuntimeError("installed Pixel event commands differ from the arena allowlist")
    expected = [command for group in found.values() for command in group]
    if require_trust:
        check_trust(repo, expected, hook_file)
    receipt.parent.mkdir(parents=True, exist_ok=True)
    receipt.write_text(json.dumps({"arm": arm, "rep": rep, "hook_sources": list(map(str, files)),
                                   "commands": expected, "trust_checked": require_trust}, indent=2) + "\n")


def run_hook(receipt: Path, argv: list[str]) -> int:
    if tuple(argv) not in ALLOWED or "prompt-submit" not in (argv[2], argv[-1]):
        raise RuntimeError("refusing to execute a command outside the exact Pixel prompt-hook allowlist")
    if not receipt.is_absolute():
        raise RuntimeError("hook receipt path must be absolute")
    proc = subprocess.run(argv, input=sys.stdin.buffer.read(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    sys.stderr.buffer.write(proc.stderr)
    sys.stderr.buffer.flush()
    event_name = None
    context = None
    valid = False
    if proc.returncode == 0 and not proc.stdout.strip():
        # An empty successful response is Codex's valid no-op/abstention shape.
        valid = True
    elif proc.returncode == 0:
        try:
            response = json.loads(proc.stdout)
            if isinstance(response, dict):
                specific = response.get("hookSpecificOutput")
                if specific is None:
                    valid = True
                elif isinstance(specific, dict):
                    event_name = specific.get("hookEventName")
                    context = specific.get("additionalContext")
                    valid = (
                        event_name == "UserPromptSubmit"
                        and ("additionalContext" not in specific or isinstance(context, str))
                    )
        except (ValueError, AttributeError):
            pass
    record = {
        "returncode": proc.returncode,
        "stderr": proc.stderr.decode(errors="replace"),
        "response_valid": valid,
        "forwarded_to_codex": valid and isinstance(context, str) and bool(context.strip()),
        "emitted_context": isinstance(context, str) and bool(context.strip()),
        "hook_event_name": event_name,
        "additional_context": context if isinstance(context, str) else None,
        "additional_context_bytes": len(context.encode()) if isinstance(context, str) else 0,
        "additional_context_sha256": hashlib.sha256(context.encode()).hexdigest() if isinstance(context, str) else None,
    }
    receipt.parent.mkdir(parents=True, exist_ok=True)
    with receipt.open("a") as stream:
        stream.write(json.dumps(record) + "\n")
    sys.stdout.buffer.write(proc.stdout)
    sys.stdout.buffer.flush()
    return proc.returncode if valid else (proc.returncode or 1)


def main() -> int:
    args = sys.argv[1:]
    if args and args[0] == "audit":
        import argparse
        parser = argparse.ArgumentParser()
        parser.add_argument("audit", choices=["audit"])
        parser.add_argument("--arm", required=True, choices=["raw", "pixel"])
        parser.add_argument("--codex-home", type=Path, required=True)
        parser.add_argument("--repo", type=Path, required=True)
        parser.add_argument("--receipt", type=Path, required=True)
        parser.add_argument("--rep", default="1")
        parser.add_argument("--require-trust", action="store_true")
        parser.add_argument("--system-codex", type=Path, default=Path("/etc/codex"))
        options = parser.parse_args(args)
        audit(options.arm, options.codex_home, options.repo, options.receipt, options.rep, options.system_codex, options.require_trust)
        return 0
    if len(args) >= 3 and args[0] == "--receipt" and "--" in args:
        split = args.index("--")
        return run_hook(Path(args[1]), args[split + 1:])
    raise SystemExit("usage: hook_audit.py audit --arm raw|pixel --codex-home PATH --repo PATH --receipt PATH [--rep N]")


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, ValueError, json.JSONDecodeError) as exc:
        print(f"arena hook audit failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
