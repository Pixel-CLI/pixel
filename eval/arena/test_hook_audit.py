# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

import json
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from types import SimpleNamespace

from hook_audit import PIXEL, audit, run_hook


def pixel_hooks():
    result = {}
    for host, event in (("PreToolUse", "pre-tool-use"), ("PostToolUse", "post-tool-use"),
                        ("SessionStart", "session-start"), ("SessionEnd", "session-end"),
                        ("Stop", "stop"), ("SubagentStart", "subagent-start"),
                        ("SubagentStop", "subagent-stop"), ("Interrupt", "interrupt")):
        result[host] = [f"task-event --provider codex --event {event}"]
    result["PostToolUse"].append("metrics --provider codex")
    result["UserPromptSubmit"] = [
        f"task-event --provider codex --event prompt-submit --part {n}/3" for n in (1, 2, 3)
    ]
    return {"hooks": {k: [{"hooks": [{"type": "command",
                                      "command": f"'{PIXEL}' run-hook {cmd} || true"}]}
                          for cmd in cmds] for k, cmds in result.items()}}


class HookAuditTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.home = self.root / "home"
        self.repo = self.root / "repo"
        self.home.mkdir()
        self.repo.mkdir()

    def tearDown(self):
        self.temp.cleanup()

    def test_raw_requires_no_hooks_and_writes_receipt(self):
        receipt = self.root / "raw.json"
        audit("raw", self.home, self.repo, receipt, "1", self.root / "no-system-config")
        self.assertEqual(json.loads(receipt.read_text())["commands"], [])

    def test_accepts_installed_parts_without_invalidating_operator_review(self):
        path = self.home / "hooks.json"
        original = json.dumps(pixel_hooks())
        path.write_text(original)
        (self.home / "config.toml").write_text('[hooks.state.example]\ntrusted_hash = "example"')
        receipt = self.root / "pixel.json"
        audit("pixel", self.home, self.repo, receipt, "2", self.root / "no-system-config")
        self.assertEqual(len(json.loads(receipt.read_text())["commands"]), 12)
        self.assertEqual(path.read_text(), original)

    def test_rejects_missing_duplicate_misplaced_and_modified_installer_commands(self):
        for mutation in ("metrics", "duplicate", "wrong-event", "wrong-part", "extra-shell"):
            with self.subTest(mutation=mutation):
                tree = pixel_hooks()
                parts = tree["hooks"]["UserPromptSubmit"]
                if mutation == "metrics":
                    tree["hooks"]["PostToolUse"].pop()
                elif mutation == "duplicate":
                    parts.append(parts[0])
                elif mutation == "wrong-event":
                    tree["hooks"]["Stop"].append(parts.pop())
                elif mutation == "wrong-part":
                    parts[1] = parts[0]
                else:
                    parts[0]["hooks"][0]["command"] += " || echo other"
                (self.home / "hooks.json").write_text(json.dumps(tree))
                with self.assertRaisesRegex(RuntimeError, "allowlist"):
                    audit("pixel", self.home, self.repo, self.root / "receipt", "1",
                          self.root / "no-system-config")

    def test_valid_static_registry_is_insufficient_without_live_codex_trust(self):
        (self.home / "hooks.json").write_text(json.dumps(pixel_hooks()))
        receipt = self.root / "receipt"
        registry = pixel_hooks()["hooks"]
        hooks = [{"command": item["hooks"][0]["command"], "enabled": True,
                  "trustStatus": "trusted", "sourcePath": str(self.home / "hooks.json")}
                 for group in registry.values() for item in group]
        hooks[0]["trustStatus"] = "untrusted"
        replies = ({"id": 1, "result": {}},
                   {"id": 2, "result": {"data": [{"errors": [], "hooks": hooks}]}})
        with patch("hook_audit.subprocess.Popen") as popen:
            server = popen.return_value.__enter__.return_value
            server.stdout = iter(json.dumps(x) for x in replies)
            with self.assertRaisesRegex(RuntimeError, "/hooks"):
                audit("pixel", self.home, self.repo, receipt, "1",
                      self.root / "no-system-config", require_trust=True)
        server.terminate.assert_called_once()
        self.assertFalse(receipt.exists())

    def test_raw_rejects_foreign_hook_and_pixel_rejects_plugin_hook(self):
        (self.home / "plugin.json").write_text(json.dumps({"hooks": {"Stop": []}}))
        for arm in ("raw", "pixel"):
            with self.subTest(arm=arm), self.assertRaisesRegex(RuntimeError, "unexpected hook source"):
                audit(arm, self.home, self.repo, self.root / "receipt", "1", self.root / "no-system")

    def test_plugin_registry_fails_closed(self):
        (self.home / "config.toml").write_text('plugins = ["foreign"]\n')
        with self.assertRaisesRegex(RuntimeError, "plugin registry"):
            audit("raw", self.home, self.repo, self.root / "audit.json", "1", self.root / "no-system-config")

    def test_runtime_receipt_contains_response_not_prompt_input(self):
        context = "indexed caller candidates"
        stdout = json.dumps({"hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit", "additionalContext": context,
        }}).encode()
        proc = subprocess.CompletedProcess([PIXEL], 0, stdout, b"hook stderr")
        receipt = self.root / "runtime.jsonl"
        output = bytearray()
        fake_stdin = SimpleNamespace(buffer=io.BytesIO(b"PRIVATE PROMPT"))
        fake_stdout = SimpleNamespace(buffer=SimpleNamespace(write=output.extend, flush=lambda: None))
        fake_stderr = SimpleNamespace(buffer=SimpleNamespace(write=lambda _: None, flush=lambda: None))
        with patch("hook_audit.subprocess.run", return_value=proc), \
             patch("hook_audit.sys.stdin", fake_stdin), \
             patch("hook_audit.sys.stdout", fake_stdout), \
             patch("hook_audit.sys.stderr", fake_stderr):
            result = run_hook(receipt, [PIXEL, "run-hook", "prompt-submit", "--provider", "codex"])
        record = json.loads(receipt.read_text())
        self.assertEqual(result, 0)
        self.assertTrue(record["forwarded_to_codex"])
        self.assertEqual(record["additional_context"], context)
        self.assertEqual(record["stderr"], "hook stderr")
        self.assertNotIn(b"PRIVATE PROMPT", receipt.read_bytes())
        self.assertEqual(bytes(output), stdout)

    def test_empty_successful_hook_response_is_valid_abstention(self):
        proc = subprocess.CompletedProcess([PIXEL], 0, b"", b"")
        receipt = self.root / "empty.jsonl"
        with patch("hook_audit.subprocess.run", return_value=proc), \
             patch("hook_audit.sys.stdin", SimpleNamespace(buffer=io.BytesIO())), \
             patch("hook_audit.sys.stdout", SimpleNamespace(buffer=SimpleNamespace(write=lambda _: None, flush=lambda: None))), \
             patch("hook_audit.sys.stderr", SimpleNamespace(buffer=SimpleNamespace(write=lambda _: None, flush=lambda: None))):
            result = run_hook(receipt, [PIXEL, "run-hook", "prompt-submit", "--provider", "codex"])
        record = json.loads(receipt.read_text())
        self.assertEqual(result, 0)
        self.assertTrue(record["response_valid"])
        self.assertFalse(record["emitted_context"])
        self.assertFalse(record["forwarded_to_codex"])

    def test_arena_rejects_retired_caller_facts_flag_before_creating_results(self):
        with tempfile.TemporaryDirectory(prefix="arena-flags-") as temporary:
            root = Path(temporary)
            docker_bin = root / "bin"
            docker_bin.mkdir()
            docker = docker_bin / "docker"
            docker.write_text("#!/bin/sh\nexit 99\n")
            docker.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{docker_bin}:{os.environ['PATH']}",
                "REPO_SNAPSHOT": str(root / "repo"),
                "ARENA_RESULTS_DIR": str(root / "results"),
            }
            runner = Path(__file__).parents[1] / "arena.sh"
            result = subprocess.run(
                ["bash", str(runner), "--arms", "raw pixel", "--tasks", "g4-transfer-callers",
                 "--codex-caller-facts"],
                check=False, capture_output=True, cwd=runner.parents[1], env=env, text=True,
            )
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn("--codex-caller-facts is retired", result.stderr)
            self.assertFalse((root / "results").exists())


if __name__ == "__main__":
    unittest.main()
