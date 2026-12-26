"""Opt-in live qualification for refusals in fresh ephemeral sessions."""

import asyncio
import json
import os
from pathlib import Path
import unittest
from uuid import uuid4

from agent_subprocess import ApprovalRequest, ApprovalResolved, Client, SessionRequest


class SessionPolicyQualification(unittest.IsolatedAsyncioTestCase):
    async def test_claude_manual(self):
        await self.qualify("claude", automatic=False)

    async def test_claude_auto_deny(self):
        await self.qualify("claude", automatic=True)

    async def test_codex_manual(self):
        await self.qualify("codex", automatic=False)

    async def test_codex_auto_deny(self):
        await self.qualify("codex", automatic=True)

    async def qualify(self, provider, *, automatic):
        binary = os.environ.get(f"AGENT_SUBPROCESS_LIVE_SESSION_{provider.upper()}")
        directory = os.environ.get("AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE")
        if not binary or not directory:
            self.skipTest("requires a live CLI and a pre-trusted scratch workspace")
        cwd = Path(directory)
        self.assertTrue(cwd.is_absolute() and cwd.is_dir(), "scratch workspace invalid")
        self.assertTrue(Path(binary).is_absolute() and Path(binary).is_file(), "CLI path invalid")
        marker = cwd / f"session-policy-{uuid4().hex}.txt"
        self.assertFalse(marker.exists())
        selection = {"model": "haiku"} if provider == "claude" else {"model": "gpt-6-luna", "effort": "low"}
        request = SessionRequest(
            provider, cwd, workspace_trusted=True, session="ephemeral", approval_mode="ask",
            approval_policy="auto_deny" if automatic else None, **selection,
        )
        client = Client(executables={provider: binary})
        phase = "open"
        try:
            async with asyncio.timeout(180):
                async with await client.open_session(request) as session:
                    events = session.events()
                    phase = "first_turn"
                    self.assertTrue((await session.send(self.prompt(provider, marker))).outcome == "accepted")
                    first, cards, resolutions = await self.turn(events, session, provider, marker, automatic)
                    self.assertEqual((len(cards), len(resolutions)), (1, 1))
                    self.assertEqual(resolutions[0].reason, "answered")
                    self.assertTrue(resolutions[0].request_id == cards[0].request_id)
                    refusal = None
                    if automatic:
                        refusal = next((choice for choice in ("deny", "decline", "cancel")
                                        if choice in cards[0].decisions), None)
                        self.assertIsNotNone(refusal)
                    expected = refusal if automatic else ("allow" if provider == "claude" else "accept")
                    self.assertTrue(resolutions[0].decision == expected)
                    self.assertEqual(first.outcome, "interrupted" if refusal == "cancel" else "completed")
                    self.check_effect(marker, provider, automatic)
                    phase = "second_turn"
                    self.assertTrue((await session.send("Reply briefly with READY. Do not use tools.")).outcome == "accepted")
                    second, cards, resolutions = await self.turn(events, session, provider, None, automatic)
                    self.assertEqual(second.outcome, "completed")
                    self.assertNotEqual(first.turn_id, second.turn_id)
                    self.assertEqual((len(cards), len(resolutions)), (0, 0))
                    self.check_effect(marker, provider, automatic)
                    phase = "close"
                terminal = [event async for event in events if event.kind == "finished"]
                self.assertEqual(len(terminal), 1)
                self.assertTrue(terminal[0].result.status == "closed")
                self.check_effect(marker, provider, automatic)
        except Exception:
            raise AssertionError(f"{phase}_passed=false") from None
        finally:
            marker.unlink(missing_ok=True)
        row = f"{provider}_{'auto_deny' if automatic else 'manual'}"
        print(json.dumps({row: {
            "cards": 1, "resolutions": 1, "file_written": not automatic, "next_turn": True,
            "refusal": refusal, "first_turn_outcome": first.outcome,
        }}))

    @classmethod
    def prompt(cls, provider, marker):
        """Request one file operation and stop after the approval outcome."""
        if provider == "claude":
            action = f"Use the Write tool once to create {marker.name} with the text QUALIFIED."
        else:
            action = (f"Run this shell command in the current workspace: {cls.command(marker)}. "
                      "Request explicit approval for that command using sandbox_permissions=require_escalated.")
        return f"{action} If approval is refused, stop without retrying or using another tool."

    @staticmethod
    def command(marker):
        return (f"New-Item -ItemType File -Path {marker.name}" if os.name == "nt"
                else f"touch {marker.name}")

    def check_effect(self, marker, provider, automatic):
        """Confirm the file itself reflects the approval outcome."""
        self.assertEqual(marker.exists() or marker.is_symlink(), not automatic)
        if not automatic:
            self.assertTrue(marker.is_file() and not marker.is_symlink())
            expected = "QUALIFIED" if provider == "claude" else ""
            self.assertTrue(marker.read_text(encoding="utf-8").strip() == expected)

    async def turn(self, events, session, provider, marker, automatic):
        cards, resolutions = [], []
        async for event in events:
            if isinstance(event, ApprovalRequest):
                self.assertIsNotNone(marker)
                self.assertFalse(cards)
                cards.append(event)
                if provider == "claude":
                    self.assertTrue(event.approval_kind == "tool" and event.action.get("tool") == "Write")
                    path = Path(event.action["input"]["file_path"])
                    self.assertTrue(path in (marker, Path(marker.name)))
                    self.assertTrue(event.action["input"]["content"].strip() == "QUALIFIED")
                    grant = "allow"
                else:
                    self.assertTrue(event.approval_kind == "command")
                    self.assertTrue(Path(event.action["cwd"]).resolve() == marker.parent)
                    command = self.command(marker)
                    actions = event.action.get("command_actions", [])
                    self.assertTrue(event.action["command"] == command or (
                        len(actions) == 1 and actions[0].get("command") == command
                    ))
                    grant = "accept"
                if not automatic:
                    self.assertIn(grant, event.decisions)
                    self.assertTrue((await session.reply(event.request_id, grant)).outcome == "accepted")
            elif isinstance(event, ApprovalResolved):
                resolutions.append(event)
            elif event.kind == "turn_finished":
                return event, cards, resolutions
            elif event.kind == "finished":
                break
        self.fail("turn_finished=false")
