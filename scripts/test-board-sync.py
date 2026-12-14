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
        self.assertIn("push:\n    branches: [main]\n    paths: [.github/workflows/board-sync.yml]", SYNC)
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
        self.pr = dict(headRepository={"id": "fork"}, headRefName="feature",
                       baseRepository={"id": "local", "defaultBranchRef": {"name": "trunk"}},
                       baseRefName="trunk", baseRef=None, body="Closes #8",
                       closingIssuesReferences={"nodes": [{"id": "linked", "number": 7}]})
        self.issue = dict(id="linked", number=7, state="OPEN", repository={"id": "local"})

    def stack(self):
        self.parent = dict(number=41, headRepository={"id": "local"}, headRefName="lower")
        self.run_data["head_repository"]["node_id"] = "local"
        self.pr.update(headRepository={"id": "local"}, baseRefName="lower",
                       baseRef={"associatedPullRequests": {"nodes": [self.parent]}},
                       body="Closes #7\r\nRefs #8", closingIssuesReferences={"nodes": []})

    def sync(self, state, event_name="workflow_run"):
        def gh(args):
            fields = dict(arg.split("=", 1) for arg in args if "=" in arg)
            query = fields.pop("query")
            if "pullRequest(" in query:
                self.assertEqual(fields, dict(owner="owner", name="repo", pr="42"))
                data = {"repository": {"pullRequest": dict(self.pr, state=state)}}
            elif "pullRequests(" in query:
                self.assertIn("states:[OPEN]", query)
                first = "cursor" not in fields
                node = dict(number=41, baseRefName="trunk") if first else dict(number=42, baseRefName="lower")
                page = dict(nodes=[node], pageInfo=dict(hasNextPage=first, endCursor="next"))
                data = {"repository": {"defaultBranchRef": {"name": "trunk"}, "pullRequests": page}}
            elif "items(" in query:
                first = "cursor" not in fields
                item = dict(id="other", content=dict(self.issue, id="unrelated", number=8)) if first else dict(
                    id="card", content=self.issue)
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
                            GITHUB_EVENT_NAME=event_name, GITHUB_REPOSITORY="owner/repo"), \
                    patch.object(subprocess, "check_output", gh), patch("time.sleep"):
                exec(SCRIPT, {})

    def test_live_state_selects_only_the_linked_card_even_on_a_later_page(self):
        for state, option in [("OPEN", "47fc9ee4"), ("MERGED", "98236657"), ("CLOSED", "f75ad846")]:
            with self.subTest(state=state):
                self.writes.clear()
                self.sync(state)
                self.assertEqual(self.writes, [dict(project="PVT_kwHOAGnAQs4BlIxX", item="card",
                                                    field="PVTSSF_lAHOAGnAQs4BlIxXzhj2yRU", option=option)])

    def test_only_the_open_stacked_task_moves_on_signal_and_deployment(self):
        self.stack()
        for event, state, expected in [("workflow_run", "OPEN", "47fc9ee4"), ("push", "OPEN", "47fc9ee4"),
                                       ("workflow_run", "CLOSED", "f75ad846"), ("workflow_run", "MERGED", None),
                                       ("push", "CLOSED", None)]:
            with self.subTest(event=event, state=state):
                self.writes.clear()
                self.sync(state, event)
                self.assertEqual([(w["item"], w["option"]) for w in self.writes],
                                 [("card", expected)] if expected else [])

    def test_multiple_local_clauses_are_deduplicated(self):
        self.stack()
        self.pr["body"] = "Fixes #7, resolves #8, closes #7"
        self.sync("OPEN")
        self.assertCountEqual([w["item"] for w in self.writes], ["card", "other"])

    def test_non_closing_or_ambiguous_text_cannot_move_cards(self):
        self.stack()
        for body in ["    Closes #7", "Refs #7", "Example\nCloses #7", "`Closes #7`", "Closes other/repo#7",
                     "Closes #7, Refs #8", "Closes #7 extra", "> Closes #7", "Closes #7; echo oops"]:
            with self.subTest(body=body):
                self.pr["body"] = body
                self.sync("OPEN")
                self.assertEqual(self.writes, [])

    def test_fallback_requires_a_local_stack_and_an_open_local_issue(self):
        self.stack()
        for fields, change in [(self.pr, dict(baseRef=None)), (self.pr, dict(baseRefName="trunk")),
                               (self.parent, dict(headRefName="wrong")),
                               (self.parent, dict(headRepository={"id": "fork"})),
                               (self.issue, dict(repository={"id": "other"})), (self.issue, dict(state="CLOSED"))]:
            with self.subTest(change=change), patch.dict(fields, change):
                self.sync("OPEN")
                self.assertEqual(self.writes, [])
        self.run_data["head_repository"]["node_id"] = "fork"
        self.pr["headRepository"] = {"id": "fork"}
        self.sync("OPEN")
        self.assertEqual(self.writes, [])

    def test_retargeted_merge_uses_github_links_even_when_the_body_mentions_another_task(self):
        self.stack()
        self.pr.update(baseRefName="trunk", body="Closes #8")
        self.sync("OPEN")
        self.assertEqual(self.writes, [])
        self.pr["closingIssuesReferences"]["nodes"] = [{"id": "linked", "number": 7}]
        self.sync("MERGED")
        self.assertEqual([(w["item"], w["option"]) for w in self.writes], [("card", "98236657")])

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
