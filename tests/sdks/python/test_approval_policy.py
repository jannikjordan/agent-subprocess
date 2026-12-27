"""Policy selection, automatic scope and reader-independent receipt controls."""

import asyncio
import dataclasses
import json
import pickle
import tempfile
from itertools import product
from pathlib import Path
import unittest
from unittest.mock import patch

from _asking import chat_refusal
from _refused import refused_run
from _asking import preflight
from agent_subprocess import Prompt, RunRequest, RunSettingError, SessionRequest
from agent_subprocess import _approval_policy as policy, _protocol_tables as tables, _run_rules
from agent_subprocess._session_api import AssistantSession
from agent_subprocess._session_events import SessionError
from agent_subprocess._session_api import _CLOSING
from agent_subprocess._session_wire import SessionFrames, encode_open_session
from agent_subprocess._wire import WireError
from _policy_cells import CODEX_REASON, codex_closed
from _repository import CURRENT
from test_session_conformance import _BUDGET


def card(kind="command", **overrides):
    data = dict(request_id="a1", kind=kind, preview_complete=True,
                decisions=["accept", "decline"], action={"command": "echo test", "cwd": str(Path(tempfile.gettempdir()).resolve())})
    if kind == "tool":
        data.update(decisions=["allow", "deny"], action={"tool": "Read", "input": {"path": "a"}, "paths": ["a"]})
    elif kind == "file_change":
        data["action"] = {"changes": [{"path": "a", "kind": "update", "diff": "patch"}], "grant_root": None}
    data.update(overrides)
    return data


def decoded(members: str) -> dict:
    """A card as the real decoder returns it, its JSON ending with `members`."""
    decoder = SessionFrames("s", "codex")
    decoder.accept(json.dumps({"type": "hello", "protocol": 1, "core_version": "0.18.0",
                               "features": list(CURRENT)}).encode())
    data = json.dumps(card())[:-1] + members + "}"
    head = json.dumps(dict(type="session_event", session_ref="s", provider="codex", sequence=1, turn_id="t1",
                           kind="approval_request"))[:-1]
    return decoder.accept(f'{head}, "data": {data}}}'.encode())


def answered(policy_name, data):
    """The card of a current core under a policy: it names the answer."""
    return {**data, "policy_decision": data["decisions"][0 if policy_name == "auto_approve" else -1]}


HOST = _run_rules.host_os()


class PolicyTest(unittest.TestCase):
    @codex_closed()
    def test_disabled_run_messages_match_discovery_and_typed_errors_per_cell(self):
        from agent_subprocess import ProviderInfo
        for provider, label, reason in (("codex", "Codex", CODEX_REASON),):
            for os_name, os_label in (("darwin", "macOS"), ("linux", "Linux"), ("win32", "Windows")):
                expected = (f"auto_approve is unavailable for configured {label} runs on {os_label}: {reason}. "
                            'Omit approval_policy and handle approvals with events() and reply(), or use approval_policy="auto_deny" on a qualified worker.')
                with self.subTest(provider=provider, os=os_name), patch.object(_run_rules, "host_os", return_value=os_name):
                    self.assertEqual(policy.check("auto_approve", operation="run", provider=provider,
                        mode="ask", retention="ephemeral"), ("unsupported_setting", expected))
                    status = next(s for s in ProviderInfo(provider).feature_status(operation="run", permissions="user_cli")
                                  if s.name == "auto_approve")
                    self.assertFalse(status.available)
                    self.assertEqual((status.code, status.message), ("unsupported_setting", expected))

    def test_core_choices_are_the_only_action_authority(self):
        # Which answer a card gets is the core's rule and is tested there. The
        # SDK takes that answer, whatever the card says otherwise.
        for kind, positive in (("command", "accept"), ("file_change", "accept"), ("tool", "allow")):
            data = card(kind)
            for name, expected in (("auto_approve", positive), ("auto_deny", data["decisions"][-1])):
                self.assertEqual(policy.offered_decision(answered(name, data)), expected)
            # Python does not reinterpret an action the core already qualified.
            changed = {**answered("auto_approve", data), "action": {"opaque": True}}
            self.assertEqual(policy.offered_decision(changed), positive)
            refusal = data["decisions"][-1]
            changed = {**data, "decisions": [refusal], "policy_decision": refusal}
            self.assertEqual(policy.offered_decision(changed), refusal)
        for choices in (["allow_for_session", "deny"], ["accept_for_session", "decline"],
                        ["answer", "deny"], ["grant", "deny"], ["allow", "accept", "deny"]):
            # Without an offered answer from the core there is none: not for null,
            # a missing member or a decision the card does not offer.
            data = card(decisions=choices)
            for unanswered in (data, {**data, "policy_decision": None}, {**data, "policy_decision": "cancel"}):
                self.assertIsNone(policy.offered_decision(unanswered))
        self.assertEqual(policy.offered_decision(card(decisions=["cancel"], policy_decision="cancel")), "cancel")

    def test_disabled_cells_and_invalid_policy_before_transport(self):
        systems = ("darwin", "linux", "win32")
        for os_name, provider, mode, retention, choice in product(
            (*systems, "unknown"), ("codex", "claude"), sorted(tables.APPROVAL_MODES),
            ("ephemeral", "persistent"), ("auto_approve", "auto_deny"),
        ):
            with (
                self.subTest(os=os_name, provider=provider, mode=mode, retention=retention, policy=choice),
                patch.object(_run_rules, "host_os", return_value=os_name),
            ):
                if os_name == HOST:  # the core decides for its own system
                    with self.assertRaises(RunSettingError):
                        preflight(RunRequest(provider, ".", Prompt.text("test"), approval_policy=choice))
                if os_name != HOST:
                    continue
                request = SessionRequest(provider, ".", workspace_trusted=True, approval_mode=mode,
                                         session=retention, approval_policy=choice)
                refused = chat_refusal(request)
                if (mode, retention, choice) == ("ask", "ephemeral", "auto_deny"):
                    self.assertIsNone(refused)
                    self.assertEqual(json.loads(encode_open_session("s", request))["approval_policy"], choice)
                    continue
                self.assertEqual(refused.code, "unsupported_setting")
        for value in (False, "allow", [], 4):
            failed = policy.check(value, operation="interactive", provider="codex", mode="ask", retention="persistent")
            self.assertEqual(failed, ("invalid_request", tables.APPROVAL_POLICY["invalid"]))

    def test_run_discovery_matches_preflight_policy_precedence(self):
        from agent_subprocess import ProviderInfo
        for provider in ("claude", "codex"):
            for profile in ("prompt_only", "workspace_read", "user_cli"):
                for retention in ("ephemeral", "persistent", "resume"):
                    for selected in ((), ("output_schema",), ("answer_deltas",)):
                        statuses = ProviderInfo(provider).feature_status(operation="run", permissions=profile,
                            session="persistent" if retention == "resume" else retention,
                            resume=retention == "resume", selected=selected)
                        for status in (x for x in statuses if x.name in ("auto_approve", "auto_deny")):
                            request = RunRequest(provider, ".", Prompt.text("test"), permissions=profile,
                                session="persistent" if retention == "resume" else retention,
                                resume_session_id="00000000-0000-0000-0000-000000000001" if retention == "resume" else None,
                                workspace_trusted=profile == "user_cli",
                                approval_policy=status.name, output_schema={} if "output_schema" in selected else None,
                                answer_deltas="answer_deltas" in selected)
                            try:
                                preflight(request)
                            except RunSettingError as error:
                                self.assertEqual((status.code, status.message), (error.code, error.message))
                            else:
                                # Preflight passes, but this unprobed ProviderInfo
                                # has no hello proving the core's policy support.
                                self.assertFalse(status.available)
                                self.assertEqual((status.code, status.message), (
                                    "core_error", "The core does not support approval_policy. Upgrade the SDK and bundled core together."))

    def test_run_bound_rejects_nonfinite_boolean_and_oversized_values(self):
        for value in (False, 0, -1, float("nan"), float("inf"), 10 ** 400):
            with self.assertRaises(RunSettingError) as caught:
                preflight(RunRequest("codex", ".", Prompt.text("test"), approval_timeout_seconds=value))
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
            SessionFrames("s", "codex").accept(hello)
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
                                data = answered(choice, card("tool" if provider == "claude" else "command"))
                                await session._on_frame(dict(type="session_event", session_ref="s", provider=provider,
                                    sequence=300, turn_id="t1", kind="approval_request", data=data), 100)
                                await transport.ready.wait()
                                if delayed:
                                    await transport.receipt(transport.frames[0])
                                await asyncio.gather(*session._policy_tasks)
                                self.assertEqual(len(transport.frames), 1)
                                self.assertEqual(transport.frames[0]["decision"], data["policy_decision"])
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
                    sequence=1, turn_id="t1", kind="approval_request", data=answered(choice, card())), 100)
                await transport.ready.wait()
                await asyncio.gather(*session._policy_tasks)
                self.assertEqual([x["type"] for x in transport.frames], ["approval_reply", "interrupt"])
                self.assertTrue(transport.session_cancelled)
                self.assertFalse(session._receipts)
            session._fail_pending(_CLOSING)

    async def test_a_card_without_an_offered_answer_interrupts_the_turn(self):
        for choice in ("auto_approve", "auto_deny"):
            for answer in ({}, {"policy_decision": None}, {"policy_decision": "cancel"}):
                with self.subTest(choice=choice, answer=answer):
                    row = ("interactive", "codex", _run_rules.host_os(), "ask", "persistent", choice)
                    with patch.object(tables, "POLICY_EVIDENCE", (row,)), patch(
                        "agent_subprocess._session_api.CoreTransport", ScriptedTransport
                    ):
                        session = AssistantSession(None, SessionRequest("codex", ".", workspace_trusted=True,
                                                   approval_policy=choice), None)
                    transport = session._transport
                    async with asyncio.timeout(_BUDGET):
                        await session._on_frame(dict(type="session_event", session_ref="s", provider="codex",
                            sequence=1, turn_id="t1", kind="approval_request", data=card(**answer)), 100)
                        await asyncio.gather(*session._policy_tasks)
                    self.assertEqual([x["type"] for x in transport.frames], ["interrupt"])
                    self.assertFalse(transport.session_cancelled)
                    session._fail_pending(_CLOSING)

    async def test_a_decision_the_sdk_does_not_know_counts_as_not_offered(self):
        for choice in ("auto_approve", "auto_deny"):
            with self.subTest(choice=choice):
                row = ("interactive", "codex", _run_rules.host_os(), "ask", "persistent", choice)
                with patch.object(tables, "POLICY_EVIDENCE", (row,)), patch(
                    "agent_subprocess._session_api.CoreTransport", ScriptedTransport
                ):
                    session = AssistantSession(None, SessionRequest("codex", ".", workspace_trusted=True,
                                               approval_policy=choice), None)
                transport = session._transport
                async with asyncio.timeout(_BUDGET):
                    await session._on_frame(decoded(', "policy_decision": "allow_forever"'), 100)
                    await asyncio.gather(*session._policy_tasks)
                self.assertEqual([x["type"] for x in transport.frames], ["interrupt"])
                session._fail_pending(_CLOSING)

    def test_a_decision_that_comes_twice_is_ambiguous(self):
        for first, second in (('"decline"', '"accept"'), ('null', '"accept"'), ('"accept"', '"accept"')):
            with self.subTest(first=first, second=second), self.assertRaises(WireError):
                decoded(f', "policy_decision": {first}, "policy_decision": {second}')

    def test_a_decision_that_is_no_text_is_a_bad_frame(self):
        for value in ("5", "true", '["accept"]', '{"decision": "accept"}'):
            with self.subTest(value), self.assertRaises(WireError):
                decoded(f', "policy_decision": {value}')

    async def test_public_entry_refuses_policy_before_core_allocation(self):
        from agent_subprocess import Client
        for choice in ("auto_approve", "auto_deny"):
            with refused_run(self) as executables, self.assertRaises(RunSettingError):
                await Client(executables=executables).run(
                    RunRequest("codex", ".", Prompt.text("test"), approval_policy=choice))
            with refused_run(self) as executables, self.assertRaises(SessionError):
                await Client(executables=executables).open_session(
                    SessionRequest("codex", ".", workspace_trusted=True, approval_policy=choice))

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
                            data=answered(choice, card(request_id=f"a{number}"))), 100)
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

class PolicyCoreQueueTest(unittest.IsolatedAsyncioTestCase):
    async def test_legacy_core_policy_with_paused_reader_and_exhausted_reserve(self):
        import os
        from functools import partial
        from agent_subprocess._core import CoreTransport
        from test_session_conformance import CloseWithoutConsumerTest
        from _binaries import debug_core
        from _session_cases import ADAPTER_HOOK, adapter_handoff
        from _scenarios import wait_for_path
        from agent_subprocess import Client, _session_api
        from agent_subprocess._session_queue import SessionQueue
        from _session_cases import legacy_event_stream
        self.enterContext(legacy_event_stream())
        for choice in ("auto_approve", "auto_deny"):
            for overflow in (False, True):
                owner = CloseWithoutConsumerTest()
                case, root, workspace, executable, environment = owner.fixture()
                self.addAsyncCleanup(owner.remove_fixture, root)
                environment.update(AGENT_SUBPROCESS_CORE_PATH=str(debug_core()),
                                   AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI=executable[0])
                adapter = case["adapter"]
                adapter["turns"] = [[{"approval": card("tool", decisions=["deny"]), "as": "pending"},
                    {"await_reply": "pending"}, {"touch": "replied"},
                    {"snapshots": {"count": 30 if overflow else 4, "text_bytes": 1024}},
                    {"touch": "filled"}, {"await_interrupt_request": {}},
                    {"touch": "interrupt-observed"}, {"stop_reading": {}}]]
                adapter["turns"][0][0]["approval"].pop("request_id")
                environment[ADAPTER_HOOK] = adapter_handoff(root, adapter)
                row = ("interactive", "codex", _run_rules.host_os(), "ask", "persistent", choice)
                class Queue(SessionQueue):
                    def __init__(self, ref, provider):
                        super().__init__(ref, provider, frames=3, reserve_bytes=4096 if overflow else 65536)
                session = None
                try:
                    with patch.dict(os.environ, environment, clear=True), patch.object(tables, "POLICY_EVIDENCE", (row,)), patch.object(_session_api, "SessionQueue", Queue), patch.object(_session_api, "CoreTransport", partial(CoreTransport, watchdog_seconds=_BUDGET / 4 if overflow else _BUDGET)):
                        async with asyncio.timeout(_BUDGET):
                            session = await Client(executables={"codex": executable}).open_session(
                                SessionRequest("codex", workspace, workspace_trusted=True, approval_policy=choice))
                            await session.send("Synthetic task.")
                            self.assertTrue(await wait_for_path(root / "replied", _BUDGET))
                            if overflow:
                                await session._transport.closed()
                            else:
                                self.assertTrue(await wait_for_path(root / "filled", _BUDGET))
                                await session.close()
                            events = [event async for event in session.events()]
                            self.assertEqual(sum(event.kind == "approval_resolved" for event in events), 1)
                            receipts = [event for event in events if event.kind == "command_result"]
                            self.assertGreaterEqual(len(receipts), 2)
                            observed = json.loads((root / "adapter-observed.json").read_text())
                            self.assertEqual([x["decision"] for x in observed["replies"]], ["deny"])
                            self.assertFalse(session._receipts)
                            self.assertEqual(events[-1].result.status, "failed" if overflow else "closed")
                finally:
                    (root / "release-provider").touch()
                    if session is not None:
                        session._transport.cancel()
                        await asyncio.wait_for(session._transport.closed(), _BUDGET)
