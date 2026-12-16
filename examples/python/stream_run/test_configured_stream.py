"""Check configured selections, control cards and denial without a handler."""

import asyncio
import io
import subprocess
import sys
from types import SimpleNamespace
import unittest
from contextlib import redirect_stdout
from dataclasses import replace
from pathlib import Path
from unittest.mock import AsyncMock

from agent_subprocess import ApprovalRequest, Prompt, RunRequest, RunSettingError
from stream import EXAMPLE_DIR
from _configured import approval_event, configured_run
from _test_support import ConfiguredDemo


class ConfiguredStreamTest(unittest.TestCase):
    def request(self):
        """Use synthetic consent only for the in-memory fixture."""
        return RunRequest("claude", EXAMPLE_DIR, Prompt.text("Synthetic"),
                          permissions="user_cli", workspace_trusted=True)

    def test_default_denial_displays_resolution_and_both_receipts(self):
        output = io.StringIO()
        client = ConfiguredDemo(self.request())
        with redirect_stdout(output):
            result = asyncio.run(configured_run(
                client, client.request, lambda event: None, print, simulated=True,
            ))
        self.assertEqual(client.decision, "deny")
        self.assertEqual(result.status, "succeeded")
        for text in ("[Offline fixture]", "[Approval] demo-approval: tool",
                     "[Reply] deny", "[Reply receipt] accepted",
                     "[Stream receipt] accepted", "[Approval resolved] demo-approval: deny"):
            self.assertIn(text, output.getvalue())

    def test_unavailable_live_selection_does_not_start(self):
        client = ConfiguredDemo(self.request())
        client.start = unittest.mock.Mock(side_effect=AssertionError("must not launch"))
        with self.assertRaises(RunSettingError):
            asyncio.run(configured_run(client, client.request, lambda event: None, lambda text: None))
        client.start.assert_not_called()

    def test_only_offered_complete_action_can_be_approved(self):
        card = ApprovalRequest(
            session_ref="demo-run", provider="claude", sequence=1, turn_id="t1",
            request_id="demo-approval", approval_kind="tool", decisions=("allow", "deny"),
            preview_complete=True, action={"tool": "Write"},
        )
        for changes, answer, expected in (
            ({}, "allow", "allow"), ({}, None, "deny"), ({}, "invented", "deny"),
            ({"preview_complete": False}, "allow", "deny"),
            ({"truncated": True}, "allow", "deny"),
            ({"approval_kind": "question"}, "allow", "deny"),
            ({"action": {"grant_root": "/synthetic"}}, "allow", "deny"),
        ):
            with self.subTest(changes=changes, answer=answer):
                client = ConfiguredDemo(self.request())
                handler = AsyncMock(return_value=answer)
                asyncio.run(approval_event(client, replace(card, **changes), lambda text: None, handler))
                self.assertEqual(client.decision, expected)
                if changes:
                    handler.assert_not_called()

    def test_no_refusal_cancels_and_timeout_denies(self):
        card = ApprovalRequest(
            session_ref="demo-run", provider="claude", sequence=1, turn_id="t1",
            request_id="demo-approval", approval_kind="tool", decisions=("allow",),
            preview_complete=True, action={},
        )
        client = ConfiguredDemo(self.request())
        asyncio.run(approval_event(client, card, lambda text: None))
        self.assertTrue(client.cancelled)
        client = ConfiguredDemo(self.request())
        handler = AsyncMock(side_effect=TimeoutError)
        asyncio.run(approval_event(client, replace(card, decisions=("allow", "deny")), lambda text: None, handler))
        self.assertEqual(client.decision, "deny")

    def test_command_offline_and_live_consent_validation(self):
        script = str(EXAMPLE_DIR / "stream.py")
        offline = subprocess.run([sys.executable, script, "--configured"],
                                 capture_output=True, text=True, timeout=15)
        self.assertEqual(offline.returncode, 0, offline.stdout + offline.stderr)
        self.assertIn("[Reply] deny", offline.stdout)
        self.assertIn("status: succeeded", offline.stdout)
        missing_consent = subprocess.run([sys.executable, script, "--configured", "--live"],
                                         capture_output=True, text=True, timeout=15)
        self.assertEqual(missing_consent.returncode, 2)
        self.assertIn("requires --cwd and --workspace-trusted", missing_consent.stderr)

    def test_rejected_receipt_cancels(self):
        from agent_subprocess import SessionFailure
        client = ConfiguredDemo(self.request())
        client.reply = AsyncMock(return_value=SimpleNamespace(
            outcome="rejected", error=SessionFailure("invalid_request", "Synthetic rejection"),
        ))
        card = ApprovalRequest(
            session_ref="demo-run", provider="claude", sequence=1, turn_id="t1",
            request_id="demo-approval", approval_kind="tool", decisions=("allow", "deny"),
            preview_complete=True, action={},
        )
        lines = []
        asyncio.run(approval_event(client, card, lines.append))
        self.assertTrue(client.cancelled)
        self.assertIn("[Reply receipt] rejected (invalid_request)", lines)

    def test_fixture_refuses_explicit_deltas(self):
        request = replace(self.request(), answer_deltas=True)
        with self.assertRaises(RunSettingError):
            asyncio.run(configured_run(ConfiguredDemo(request), request,
                                       lambda event: None, lambda text: None, simulated=True))

    def test_feature_message_names_enabling_switch(self):
        from agent_subprocess import ProviderInfo
        check = next(c for c in ProviderInfo("codex").feature_status(selected=("answer_deltas",))
                     if c.name == "answer_deltas")
        self.assertFalse(check.available)
        self.assertIn('permissions="user_cli"', check.message)
        self.assertIn("workspace_trusted=True", check.message)


if __name__ == "__main__":
    unittest.main()
