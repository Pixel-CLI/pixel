# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT
import json
import tempfile
import unittest
from pathlib import Path
from uuid import uuid4

from prompt_delivery import digest, verify


class DeliveryTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        thread = str(uuid4())
        self.scenario = self.root / "task.json"
        self.scenario.write_text(json.dumps({"prompt": "question"}))
        self.output = self.root / "output"
        self.output.write_text(json.dumps({"type": "thread.started", "thread_id": thread}))
        sessions = self.root / "sessions"
        sessions.mkdir()
        self.rollout = sessions / f"rollout-date-{thread}.jsonl"
        directory = self.root / ".pixel/brief-parts"
        directory.mkdir(parents=True)
        self.cache = directory / f"{digest(thread)[:16]}-{digest('question')}.txt"

    def check(self, cache, messages, enabled):
        self.cache.write_text(cache)
        self.rollout.write_text("\n".join(json.dumps({"type": "response_item", "payload": {
            "type": "message", "role": role, "content": [{"text": text}]}})
            for role, text in messages))
        return verify(self.scenario, self.output, self.root, self.root, enabled)["verified"]

    def test_only_complete_pre_answer_developer_delivery_passes(self):
        head, tail = "[PIXEL:BRIEF]\n" + "x" * 9770 + "\n", "a caller" * 20
        prefix = [("user", "question"), ("developer", head)]
        self.assertTrue(self.check(head + tail, prefix + [("developer", tail)], True))
        for messages in (prefix, prefix + [("assistant", tail)],
                         [("user", "other"), ("developer", head + tail)],
                         [("developer", head + tail), ("user", "question")]):
            self.assertFalse(self.check(head + tail, messages, True))

    def test_the_installed_three_parts_can_leave_a_cached_suffix(self):
        head = "[PIXEL:BRIEF]\n" + "x" * 9770 + "\n"
        part = "é" * 4890 + "\n"
        cache = head + part * 2 + "a final line too long to fit"
        messages = [("user", "question")] + [("developer", text) for text in (head, part, part)]
        self.assertTrue(self.check(cache, messages, True))
        self.assertFalse(self.check(cache, messages[:-1], True))
        self.assertFalse(self.check(cache, messages[:-1] + [("developer", "wrong")], True))

    def test_off_requires_the_hook_to_have_run_and_returned_empty(self):
        messages = [("user", "question")]
        self.assertTrue(self.check("", messages, False))
        self.assertFalse(self.check("some brief", messages, False))
        self.assertFalse(self.check("", messages + [("developer", "[PIXEL:BRIEF]")], False))
        self.cache.unlink()
        with self.assertRaises(FileNotFoundError):
            verify(self.scenario, self.output, self.root, self.root, False)
