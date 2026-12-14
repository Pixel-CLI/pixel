#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Exercise the actual board writer without a token or a network call."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest
from unittest.mock import patch

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github/workflows"
SYNC = (WORKFLOWS / "board-sync.yml").read_text()
SCRIPT = textwrap.dedent(SYNC.split("python3 - <<'PY'\n")[1].rsplit("\n          PY", 1)[0])


class BoardSync(unittest.TestCase):
    def test_privileged_steps_only_run_on_the_default_branch(self):
        signal = (WORKFLOWS / "board-event.yml").read_text()
        self.assertIn("run-name: Board PR ${{ github.event.number }}", signal)
        self.assertIn("types: [opened, reopened, edited, closed]", signal)
        self.assertIn("github.event.action != 'edited' || github.event.pull_request.state == 'open'", signal)
        self.assertNotIn("secrets.", signal)
        self.assertIn("workflow_run:\n    workflows: [Board event]", SYNC)
        self.assertIn("github.event.workflow_run.conclusion == 'success'", SYNC)
        self.assertIn("github.event.workflow_run.event == 'pull_request'", SYNC)
        for workflow in [signal, SYNC]:
            self.assertIn("permissions: {}", workflow)
            self.assertNotIn("pull_request_target:", workflow)
            self.assertNotIn("uses:", workflow)

    def setUp(self):
        self.run_data = dict(display_title="Board PR 42", head_repository={"node_id": "fork"},
                             head_branch="feature", pull_requests=[])
        self.writes = []

    def sync(self, state):
        def gh(args):
            fields = dict(arg.split("=", 1) for arg in args if "=" in arg)
            query = fields.pop("query")
            if "pullRequest(" in query:
                self.assertEqual(fields, dict(owner="owner", name="repo", pr="42"))
                pr = dict(state=state, headRepository={"id": "fork"}, headRefName="feature",
                          closingIssuesReferences={"nodes": [{"id": "linked", "number": 7}]})
                data = {"repository": {"pullRequest": pr}}
            elif "items(" in query:
                first = "cursor" not in fields
                item = dict(id="other", content={"id": "unrelated"}) if first else dict(
                    id="card", content={"id": "linked"})
                page = dict(nodes=[{"content": None}, item],
                            pageInfo=dict(hasNextPage=first, endCursor="next"))
                data = {"node": {"items": page}}
            else:
                self.assertIn("updateProjectV2ItemFieldValue", query)
                self.writes.append(fields)
                data = {}
            return json.dumps({"data": data})

        with tempfile.NamedTemporaryFile("w") as event:
            json.dump({"workflow_run": self.run_data}, event)
            event.flush()
            with patch.dict(os.environ, GITHUB_EVENT_PATH=event.name, GH_TOKEN="stub",
                            GITHUB_REPOSITORY="owner/repo"), patch.object(subprocess, "check_output", gh):
                exec(SCRIPT, {})

    def test_live_state_selects_only_the_linked_card_even_on_a_later_page(self):
        for state, option in [("OPEN", "47fc9ee4"), ("MERGED", "98236657"), ("CLOSED", "f75ad846")]:
            with self.subTest(state=state):
                self.writes.clear()
                self.sync(state)
                self.assertEqual(self.writes, [dict(project="PVT_kwHOAGnAQs4BlIxX", item="card",
                                                    field="PVTSSF_lAHOAGnAQs4BlIxXzhj2yRU", option=option)])

    def test_forged_pr_hints_cannot_move_another_contributors_cards(self):
        for change in [dict(display_title="Board PR 42 extra"), dict(head_branch="other"),
                       dict(head_repository={"node_id": "other"}), dict(head_repository=None)]:
            with self.subTest(change=change), patch.dict(self.run_data, change):
                with self.assertRaises(SystemExit) as error:
                    self.sync("MERGED")
                self.assertNotEqual(error.exception.code, 0)
                self.assertEqual(self.writes, [])


if __name__ == "__main__":
    unittest.main()
