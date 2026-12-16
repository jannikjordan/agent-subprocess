"""Policy selection, automatic scope and reader-independent receipt controls."""

import asyncio
import dataclasses
import json
import pickle
import unittest
from unittest.mock import patch

from agent_subprocess import Prompt, RunRequest, RunSettingError, SessionRequest
from agent_subprocess import _approval_policy as policy, _protocol_tables as tables, _run_rules
from agent_subprocess._session_api import AssistantSession
from agent_subprocess._session_events import SessionError
from agent_subprocess._session_api import _CLOSING
from agent_subprocess._session_wire import SessionFrames, encode_open_session
from agent_subprocess._wire import WireError
from test_session_conformance import _BUDGET


def card(kind="command", **overrides):
    data = dict(request_id="a1", kind=kind, preview_complete=True,
                decisions=["accept", "decline"], action={"command": "echo test", "cwd": "/tmp"})
    if kind == "tool":
        data.update(decisions=["allow", "deny"], action={"tool": "Read", "input": {"path": "a"}, "paths": ["a"]})
    elif kind == "file_change":
        data["action"] = {"changes": [{"path": "a", "kind": "update", "diff": "patch"}], "grant_root": None}
    data.update(overrides)
    return data


class PolicyTest(unittest.TestCase):
    def test_complete_single_actions_and_closed_scope(self):
        for kind, positive in (("command", "accept"), ("file_change", "accept"), ("tool", "allow")):
            data = card(kind)
            self.assertEqual(policy.decision("auto_approve", data), positive)
            self.assertEqual(policy.decision("auto_deny", data), data["decisions"][-1])
            for field, value in (("network", {}), ("permissions", {}), ("rule", {}), ("grant_root", "/tmp"), ("unknown", True)):
                changed = {**data, "action": {**data["action"], field: value}}
                self.assertEqual(policy.decision("auto_approve", changed), data["decisions"][-1])
            for changed in ({**data, "preview_complete": False}, {**data, "truncated": True},
                            {**data, "decisions": [positive]}):
                self.assertNotEqual(policy.decision("auto_approve", changed), positive)
        self.assertIsNone(policy.eligible(card(action={"command": "x", "cwd": "relative"})))
        self.assertIsNone(policy.eligible(card("file_change", action={"changes": [{}]})))
        self.assertEqual(policy.decision("auto_deny", card(decisions=["cancel"])), "cancel")
        self.assertIsNone(policy.decision("auto_deny", card(decisions=["accept"])))

    def test_disabled_cells_and_invalid_policy_before_transport(self):
        for provider in ("codex", "claude"):
            for mode in tables.APPROVAL_MODES:
                for retention in ("ephemeral", "persistent"):
                    for choice in ("auto_approve", "auto_deny"):
                        request = SessionRequest(provider, ".", workspace_trusted=True, approval_mode=mode,
                                                 session=retention, approval_policy=choice)
                        with patch("agent_subprocess._session_api.CoreTransport") as transport:
                            with self.assertRaises(SessionError) as caught:
                                AssistantSession(None, request, None)
                            self.assertEqual(caught.exception.code, "unsupported_setting")
                            transport.assert_not_called()
                        with self.assertRaises(WireError):
                            encode_open_session("s", request)
                        with self.assertRaises(RunSettingError):
                            _run_rules.preflight(RunRequest(provider, ".", Prompt.text("test"), approval_policy=choice))
        for value in (False, "allow", [], 4):
            failed = policy.check(value, operation="interactive", provider="codex", mode="ask", retention="persistent")
            self.assertEqual(failed, ("invalid_request", tables.APPROVAL_POLICY["invalid"]))

    def test_run_bound_rejects_nonfinite_boolean_and_oversized_values(self):
        for value in (False, 0, -1, float("nan"), float("inf"), 10 ** 400):
            with self.assertRaises(RunSettingError) as caught:
                _run_rules.preflight(RunRequest("codex", ".", Prompt.text("test"), approval_timeout_seconds=value))
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_discovery_uses_the_same_unqualified_cells(self):
        from agent_subprocess import ProviderInfo
        for provider in ("codex", "claude"):
            info = ProviderInfo(provider)
            for mode in tables.APPROVAL_MODES:
                checks = info.feature_status(operation="interactive", approval_mode=mode)
                for status in (x for x in checks if x.name in ("auto_approve", "auto_deny")):
                    expected = policy.check(status.name, operation="interactive", provider=provider,
                                            mode=mode, retention="persistent")
                    self.assertFalse(status.available)
                    self.assertEqual((status.code, status.message), expected)
            self.assertTrue(all(not x.available for x in info.feature_status(operation="run")
                                if x.name in ("auto_approve", "auto_deny")))

    def test_omission_pickle_and_negotiation(self):
        request = SessionRequest("codex", ".", workspace_trusted=True)
        self.assertNotIn("approval_policy", json.loads(encode_open_session("s", request)))
        self.assertIsNone(pickle.loads(pickle.dumps(request)).approval_policy)
        fields = dataclasses.fields(RunRequest)
        self.assertTrue(next(x for x in fields if x.name == "approval_policy").kw_only)
        hello = json.dumps({"type": "hello", "protocol": 1, "core_version": "0.6.0", "features": ["interactive"]}).encode()
        with self.assertRaises(WireError) as caught:
            SessionFrames("s", "codex", policy=True).accept(hello)
        self.assertEqual(caught.exception.code, "core_error")
        from agent_subprocess._wire import InboundFrames, prepare_run
        frame, options = prepare_run("r", RunRequest("codex", ".", Prompt.text("test"), approval_policy="auto_deny"), None)
        self.assertEqual(json.loads(frame)["approval_policy"], "auto_deny")
        self.assertEqual(options, frozenset({"approval_policy"}))
        with self.assertRaises(WireError) as caught:
            InboundFrames("r", "codex", options).accept(hello)
        self.assertEqual(caught.exception.code, "core_error")


class ScriptedTransport:
    """Echo command receipts immediately or when the fixture releases them."""

    session_cancelled = False

    def __init__(self, core, operation, sink, **callbacks):
        self.sink = callbacks["session_sink"]
        self.frames = []
        self.ready = asyncio.Event()
        self.delay = False
        self.reject = False
        self.sequence = 0

    def flow_changed(self):
        pass

    async def session_writable(self):
        return True

    def write_frame(self, frame):
        self.frames.append(json.loads(frame))
        self.ready.set()
        if not self.delay:
            asyncio.create_task(self.receipt(self.frames[-1]))

    async def receipt(self, frame):
        self.sequence += 1
        data = dict(command_id=frame["command_id"], outcome="rejected" if self.reject else "accepted",
                    error={"code": "invalid_request", "message": "Rejected."} if self.reject else None)
        await self.sink(dict(type="session_event", session_ref="s", provider="codex", sequence=self.sequence,
                             turn_id=None, kind="command_result", data=data), 100)

    def session_progress(self):
        pass

    async def session_offer(self, offer):
        if not offer():
            raise AssertionError("Policy reader blocked on public consumption")

    def cancel(self):
        self.session_cancelled = True


class PolicyDispatcherTest(unittest.IsolatedAsyncioTestCase):
    async def test_no_iterator_full_queue_and_receipts(self):
        for provider in ("codex", "claude"):
            for mode in ("ask", "accept_edits", "plan"):
                for choice in ("auto_approve", "auto_deny"):
                    for delayed in (False, True):
                        with self.subTest(provider=provider, mode=mode, choice=choice, delayed=delayed):
                            row = ("interactive", provider, _run_rules.host_os(), mode, "persistent", choice)
                            with patch.object(tables, "POLICY_EVIDENCE", (row,)), patch(
                                "agent_subprocess._session_api.CoreTransport", ScriptedTransport
                            ):
                                session = AssistantSession(None, SessionRequest(provider, ".", workspace_trusted=True,
                                                           approval_mode=mode, approval_policy=choice), None)
                            transport = session._transport
                            transport.delay = delayed
                            async with asyncio.timeout(_BUDGET):
                                for sequence in range(tables.SESSION_QUEUE_FRAMES + 1):
                                    await session._on_frame(dict(type="session_event", session_ref="s", provider=provider,
                                        sequence=sequence + 1, turn_id="t1", kind="answer_delta", data={"text": "x"}), 100)
                                data = card("tool" if provider == "claude" else "command")
                                await session._on_frame(dict(type="session_event", session_ref="s", provider=provider,
                                    sequence=300, turn_id="t1", kind="approval_request", data=data), 100)
                                await transport.ready.wait()
                                if delayed:
                                    await transport.receipt(transport.frames[0])
                                await asyncio.gather(*session._policy_tasks)
                                self.assertEqual(len(transport.frames), 1)
                                self.assertEqual(transport.frames[0]["decision"], policy.decision(choice, data))
                                self.assertFalse(session._receipts)
                                self.assertFalse(transport.session_cancelled)
                                with self.assertRaises(SessionError):
                                    await session.reply("a1", "accept")
                                session._fail_pending(_CLOSING)

    async def test_rejected_receipt_interrupts_and_loss_settles_without_iterator(self):
        for choice in ("auto_approve", "auto_deny"):
            row = ("interactive", "codex", _run_rules.host_os(), "ask", "persistent", choice)
            with patch.object(tables, "POLICY_EVIDENCE", (row,)), patch(
                "agent_subprocess._session_api.CoreTransport", ScriptedTransport
            ):
                session = AssistantSession(None, SessionRequest("codex", ".", workspace_trusted=True,
                                           approval_policy=choice), None)
            transport = session._transport
            transport.reject = True
            async with asyncio.timeout(_BUDGET):
                await session._on_frame(dict(type="session_event", session_ref="s", provider="codex",
                    sequence=1, turn_id="t1", kind="approval_request", data=card()), 100)
                await transport.ready.wait()
                await asyncio.gather(*session._policy_tasks)
                self.assertEqual([x["type"] for x in transport.frames], ["approval_reply", "interrupt"])
                self.assertTrue(transport.session_cancelled)
                self.assertFalse(session._receipts)
            session._fail_pending(_CLOSING)

    async def test_public_entry_refuses_policy_before_core_allocation(self):
        from agent_subprocess import Client
        for choice in ("auto_approve", "auto_deny"):
            with patch("agent_subprocess._core.CoreTransport.__init__", side_effect=AssertionError("allocated")):
                with self.assertRaises(RunSettingError):
                    await Client().run(RunRequest("codex", ".", Prompt.text("test"), approval_policy=choice))
                with self.assertRaises(SessionError):
                    await Client().open_session(SessionRequest("codex", ".", workspace_trusted=True,
                                                               approval_policy=choice))

    async def test_multiple_policy_cards_settle_or_lose_receipts_without_reader(self):
        from agent_subprocess._session_events import SessionFailure
        for choice in ("auto_approve", "auto_deny"):
            for lost in (False, True):
                row = ("interactive", "codex", _run_rules.host_os(), "ask", "persistent", choice)
                with patch.object(tables, "POLICY_EVIDENCE", (row,)), patch(
                    "agent_subprocess._session_api.CoreTransport", ScriptedTransport
                ):
                    session = AssistantSession(None, SessionRequest("codex", ".", workspace_trusted=True,
                                               approval_policy=choice), None)
                transport = session._transport
                transport.delay = True
                async with asyncio.timeout(_BUDGET):
                    for number in range(4):
                        await session._on_frame(dict(type="session_event", session_ref="s", provider="codex",
                            sequence=number + 1, turn_id="t1", kind="approval_request",
                            data=card(request_id=f"a{number}")), 100)
                    await transport.ready.wait()
                    tasks = tuple(session._policy_tasks)
                    self.assertEqual(len(transport.frames), 4)
                    if lost:
                        session._fail_pending(SessionFailure("core_error", "Synthetic EOF."))
                    else:
                        for frame in transport.frames:
                            await transport.receipt(frame)
                    await asyncio.gather(*tasks, return_exceptions=lost)
                    self.assertFalse(session._receipts)
                    self.assertEqual(len({x["command_id"] for x in transport.frames}), 4)
                session._fail_pending(_CLOSING)
