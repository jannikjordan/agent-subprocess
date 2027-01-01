"""Check configured selections, control cards and denial without a handler."""

import asyncio
import io
import json
import os
import shutil
import subprocess
import sys
from types import SimpleNamespace
import unittest
from contextlib import redirect_stdout
from dataclasses import asdict, replace
from pathlib import Path
from tempfile import TemporaryDirectory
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

    def test_fixture_control_frames_validate_against_protocol_schema(self):
        # Reuse the Rust conformance validator, without adding a Python dependency.
        # message.schema.json selects session-event.schema.json for these frames.
        configured = os.environ.get("AGENT_SUBPROCESS_FAKE_CORE")
        binary = Path(configured) if configured else None
        self.assertTrue(
            binary is not None and binary.is_absolute() and binary.is_file(),
            "Schema checks require AGENT_SUBPROCESS_FAKE_CORE. "
            "Run scripts/checks/check_examples.py to resolve or build it offline.",
        )

        async def frames(provider, decision):
            from agent_subprocess import SessionEvent
            client = ConfiguredDemo(replace(self.request(), provider=provider))
            encoded = []
            async for event in client.events():
                if not isinstance(event, SessionEvent):
                    continue
                data = asdict(event)
                frame = {key: data.pop(key) for key in (
                    "session_ref", "provider", "sequence", "turn_id", "kind",
                )}
                # The protocol leaves out what only a sub-agent has instead of sending null.
                for name in ("agent_id", "execution"):
                    if data.get(name) is None:
                        data.pop(name, None)
                if "approval_kind" in data:
                    data["kind"] = data.pop("approval_kind")
                frame.update(type="session_event", data=data)
                encoded.append(json.dumps(frame) + "\n")
                if isinstance(event, ApprovalRequest):
                    await client.reply(event.request_id, decision)
            return encoded

        with TemporaryDirectory() as temporary:
            root = Path(temporary)
            # A copied binary cannot pick up a sidecar from another fixture run.
            validator = root / binary.name
            shutil.copy2(binary, validator)
            scenario = root / "validate.json"
            scenario.write_text(json.dumps({
                "stdin": "on_demand", "observe": "observed.jsonl",
                "steps": [{"read_stdin": {"lines": 1}}, {"check_frame": True}],
            }), encoding="utf-8")

            def valid(wire):
                observed = root / "observed.jsonl"
                if observed.exists():
                    observed.unlink()
                result = subprocess.run(
                    [str(validator), str(scenario)], input=wire,
                    capture_output=True, text=True, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                records = map(json.loads, observed.read_text(encoding="utf-8").splitlines())
                checks = [record for record in records if record.get("event") == "frame_checked"]
                self.assertEqual(len(checks), 1)
                return checks[0]["valid"]

            for provider in ("claude", "codex"):
                for decision in ("allow", "deny"):
                    with self.subTest(provider=provider, decision=decision):
                        wire_frames = asyncio.run(frames(provider, decision))
                        self.assertEqual(len(wire_frames), 3)
                        for wire in wire_frames:
                            self.assertTrue(valid(wire), wire)
                        card, _, receipt = map(json.loads, wire_frames)
                        self.assertEqual(card["data"]["action"]["paths"], ["notes.txt"])
                        self.assertIsNone(receipt["turn_id"])
                        # Prove the validator catches each original defect in wire form.
                        del card["data"]["action"]["paths"]
                        self.assertFalse(valid(json.dumps(card) + "\n"))
                        receipt["turn_id"] = "demo-turn"
                        self.assertFalse(valid(json.dumps(receipt) + "\n"))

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
        statuses = ProviderInfo("codex").feature_status(permissions="workspace_read",
                                                       selected=("answer_deltas",))
        check = next(c for c in statuses if c.name == "answer_deltas")
        self.assertFalse(check.available)
        # Windows has no restricted stream evidence, so the core names the configured run there.
        route = "user_cli" if sys.platform == "win32" else "prompt_only"
        self.assertIn(f'permissions="{route}"', check.message)


if __name__ == "__main__":
    unittest.main()
