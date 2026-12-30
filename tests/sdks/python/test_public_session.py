"""Public interactive calls through the SDK transport and a scripted core."""

import asyncio
import json
import os
import tempfile
import unittest
from dataclasses import FrozenInstanceError, fields
from functools import partial
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _repository import CURRENT
from _binaries import fake_core
from _scenarios import ScopedCoreTestMixin, checked_steps, install_sidecar, read_observations, wait_for_path, workspace_directory
from agent_subprocess import (
    AppToolsConfig,
    AppToolsServers,
    ApprovalRequest,
    ApprovalReviewCompleted,
    ApprovalReviewStarted,
    AssistantSession,
    Client,
    SessionError,
    SessionFinished,
    SessionNotice,
    SessionRequest,
    UsageUpdate,
)
from agent_subprocess import _protocol_tables, _session_api
from agent_subprocess._transport import (
    core_transport as _core_transport,
    flow as _flow,
    launch as _launch,
    locate as _locate,
)
from agent_subprocess._session_events import _EVENT_TYPES, public_event
from agent_subprocess._session_queue import SessionQueue
from agent_subprocess._codec.session import _DATA, SessionFrames

_READ = {"read_stdin": {"lines": 1}}
_EOF = {"read_stdin": {}}
_REF = "session-synthetic"
_NATIVE = "00000000-0000-4000-8000-000000000001"
_PRIVATE = "synthetic-private-content"
_RECORDS = "records.jsonl"
_BUDGET = 15


class Script:
    """A fake core's ordered protocol writes and stdin barriers."""

    def __init__(self, provider="claude", *, features=(), lacking=()):
        self.provider = provider
        self.sequence = 0
        self.steps = [{"emit": {
            "type": "hello", "protocol": 1, "core_version": "0.5.0", "features": [*(name for name in CURRENT if name not in lacking),
                         *(name for name in features if name not in CURRENT)],
        }}]

    def event(self, event_kind, turn_id=None, **data):
        self.sequence += 1
        self.steps.append({"emit": {
            "type": "session_event", "session_ref": _REF, "provider": self.provider,
            "sequence": self.sequence, "kind": event_kind, "turn_id": turn_id, "data": data,
        }})

    def state(self):
        self.event(
            "session", state="attested", approval_mode="ask", model="selected-model",
            cwd=_PRIVATE, title=_PRIVATE, title_source="set", native_session_id=_NATIVE,
        )

    def result(self, command_id, *, error=None):
        self.event("command_result", command_id=command_id,
                   outcome="accepted" if error is None else "rejected", error=error)

    def finish(self, *, status="closed", error=None):
        self.steps.extend([{"emit": {"type": "finished", "session": {
            "session_ref": _REF, "provider": self.provider, "status": status,
            "error": error, "native_session_id": _NATIVE,
        }}}, _EOF])


class PublicEventTest(unittest.TestCase):
    def test_public_event_fields_match_the_validated_wire_and_hide_content(self):
        self.assertEqual(set(_EVENT_TYPES), _protocol_tables.SESSION_EVENT_KINDS)
        sensitive = {
            "action", "call_id", "command", "command_id", "cwd", "diff", "entries", "input",
            "method", "model", "native_session_id", "output", "parent_call_id", "paths",
            "request_id", "review_id", "session_ref", "text", "title", "tool", "turn_id", "usage",
        }
        for kind, cls in _EVENT_TYPES.items():
            with self.subTest(kind=kind):
                model = {item.name: item for item in fields(cls)}
                specified = set(_DATA[kind])
                if kind == "approval_request":
                    specified.remove("kind")
                    specified.remove("policy_decision")  # the SDK's own, never public
                    specified.add("approval_kind")
                if kind == "notice":
                    # What the SDK's own stream_truncated notice adds.
                    specified.update(("core_count", "sdk_count", "agent_id", "execution"))
                self.assertEqual(
                    set(model) - {"session_ref", "provider", "sequence", "kind", "turn_id", "tags"},
                    specified,
                )
                self.assertTrue(cls.__dataclass_params__.frozen)
                self.assertTrue(all(not model[key].repr for key in sensitive & model.keys()))

    def test_usage_keeps_opaque_counter_keys_out_of_repr(self):
        script = Script()
        counters = {"/synthetic/usage/path": 12, "opaque-counter-id": 25}
        script.event("usage", usage=counters)
        decoder = SessionFrames(_REF, script.provider)
        for step in script.steps:
            frame = decoder.accept(json.dumps(step["emit"]).encode())
        event = public_event(frame)
        self.assertIsInstance(event, UsageUpdate)
        self.assertEqual(event.usage, counters)
        for key in counters:
            self.assertNotIn(key, repr(event))


class PublicSessionTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.binary = fake_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()

    async def open(self, script, *ids, _checked=True, **settings):
        self.case = Path(tempfile.mkdtemp(dir=self.root))
        executable = self.case / ("test-core.exe" if os.name == "nt" else "test-core")
        steps = script.steps
        if _checked:  # the core is asked right after its hello
            at = next(index for index, step in enumerate(steps) if step.get("emit", {}).get("type") == "hello") + 1
            steps = [*steps[:at], *checked_steps(_REF), *steps[at:]]
        install_sidecar(self.binary, executable, {"stdin": "on_demand", "steps": steps}, _RECORDS)
        request = SessionRequest(script.provider, self.root, **{"workspace_trusted": True, **settings})
        ids = iter([_REF, *ids])
        self.enterContext(patch.object(_session_api, "uuid4", side_effect=lambda: SimpleNamespace(hex=next(ids))))
        with patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(executable)}):
            session = await Client().open_session(request)
        self.addAsyncCleanup(self.stop, session)
        return session

    async def stop(self, session):
        session._transport.cancel()
        await asyncio.wait_for(session._transport.closed(), _BUDGET)

    async def events(self, session):
        async with asyncio.timeout(_BUDGET):
            return [event async for event in session.events()]

    async def writes(self, session):
        await asyncio.wait_for(session._transport.closed(), _BUDGET)
        records = read_observations(self.case / _RECORDS)
        self.assertFalse(any(entry["event"] == "assertion_failed" for entry in records))
        received = b"".join(bytes.fromhex(entry["hex"]) for entry in records if entry["event"] == "read")
        frames = [json.loads(line) for line in received.splitlines()]
        if frames:
            self.assertEqual(frames.pop(0)["type"], "check")
        return frames

    def observe_reader_wait(self):
        """Signal the transport entering cancellation-aware reader backpressure."""
        waiting = asyncio.Event()
        original = _core_transport.CoreTransport._wait_flow

        async def observe_wait(transport, ready, *, reading=False):
            def observed():
                available = ready()
                if reading and not available:
                    waiting.set()
                return available
            return await original(transport, observed, reading=reading)

        self.enterContext(patch.object(_core_transport.CoreTransport, "_wait_flow", observe_wait))
        return waiting

    def use_credited_queue(self, frames=1):
        """Use a small credited FIFO to expose deterministic reader pressure."""
        from agent_subprocess._session_queue import CreditedSessionQueue
        class Queue(CreditedSessionQueue):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, frames=frames, **kwargs)
        self.enterContext(patch.object(_session_api, "CreditedSessionQueue", Queue))

    async def test_old_core_refuses_open_without_writing(self):
        for lacking, mode, retention in (
            ("interactive", "ask", "persistent"), ("interactive_permission_modes", "auto_review", "persistent"),
            ("interactive_permission_modes", "full_access", "persistent"),
            ("interactive_ephemeral", "ask", "ephemeral"),
        ):
            with self.subTest(lacking=lacking, mode=mode):
                script = Script(lacking=(lacking,))
                script.steps.append(_EOF)
                with patch.object(_core_transport.CoreTransport, "_write", autospec=True) as write:
                    session = await self.open(script, approval_mode=mode, session=retention)
                    event, = await self.events(session)
                    write.assert_not_called()
                self.assertIsInstance(event, SessionFinished)
                self.assertEqual((event.result.status, event.result.error.code), ("failed", "core_error"))

    async def test_open_frame_that_cannot_flush_times_out_before_returning(self):
        script = Script()
        script.steps.extend([{"wait_for_file": "release", "timeout_ms": 15000}, _EOF])
        aborting = asyncio.Event()
        original = _core_transport.CoreTransport._give_up_stdin

        def observe_abort(transport):
            if transport._request_pending:
                aborting.set()
            return original(transport)

        with patch.object(_launch, "_SESSION_HANDSHAKE_SECONDS", 2.0), patch.object(
            _core_transport.CoreTransport, "_give_up_stdin", observe_abort,
        ):
            async with asyncio.timeout(_BUDGET):
                # The fake does not read until the SDK aborts a buffered write.
                opening = asyncio.create_task(self.open(script, title="x" * (4 << 20)))
                aborted = asyncio.create_task(aborting.wait())
                try:
                    await asyncio.wait((opening, aborted), return_when=asyncio.FIRST_COMPLETED)
                    self.assertFalse(opening.done())
                    self.assertTrue(aborting.is_set())
                finally:
                    (self.case / "release").touch()
                    aborted.cancel()
                    await asyncio.gather(aborted, return_exceptions=True)
                    session = await opening
                event, = await self.events(session)
                self.assertEqual((event.result.status, event.result.error.code), ("timed_out", "timeout"))
                with self.assertRaises(SessionError) as error:
                    await session.interrupt()
                self.assertEqual(error.exception.code, "timeout")

    async def test_closed_stdin_before_hello_waits_for_failed_startup(self):
        script = Script()
        script.steps.insert(0, {"close_stdin": True})
        script.steps.append({"wait_for_file": "release", "timeout_ms": 15000})
        greeted = asyncio.Event()
        original = _core_transport.CoreTransport._on_hello

        def observe_hello(transport, hello):
            # Some loops observe a closed peer only on write. Present the
            # observed pipe loss first to exercise the same race on all hosts.
            transport._stdin.close()
            original(transport, hello)
            transport._loop.call_soon(greeted.set)

        async with asyncio.timeout(_BUDGET):
            with patch.object(_core_transport.CoreTransport, "_on_hello", observe_hello), patch.object(
                _core_transport.CoreTransport, "_write", autospec=True,
            ) as write:
                opening = asyncio.create_task(self.open(script, _checked=False))
                try:
                    await greeted.wait()
                    self.assertFalse(opening.done(), "startup returned while the fake core was held")
                finally:
                    (self.case / "release").touch()
                    session = await opening
                write.assert_not_called()
            event, = await self.events(session)
            self.assertEqual((event.result.status, event.result.error.code), ("failed", "core_error"))
            self.assertEqual(event.result.error.message, "The core closed stdin before session startup.")

    async def test_failed_open_write_waits_for_terminal_result(self):
        script = Script()
        script.steps.append({"wait_for_file": "release", "timeout_ms": 15000})
        observed = asyncio.Event()

        original = _core_transport.CoreTransport._write

        def fail_write(transport, frame):
            if b'"type":"open_session"' not in bytes(frame[:64]):
                return original(transport, frame)
            loop = asyncio.get_running_loop()
            # An immediate Proactor failure is delivered on the loop even
            # though the buffer reports zero bytes as soon as write returns.
            def finish_io():
                transport._stdin.close()
                loop.call_soon(observed.set)

            loop.call_soon(finish_io)

        async with asyncio.timeout(_BUDGET):
            with patch.object(_flow, "_DEFER_SESSION_OPEN_FLUSH", True), patch.object(
                _core_transport.CoreTransport, "_write", fail_write,
            ):
                opening = asyncio.create_task(self.open(script))
                try:
                    await observed.wait()
                    self.assertFalse(opening.done(), "failed write returned an unfinished session")
                finally:
                    (self.case / "release").touch()
                    session = await opening
            event, = await self.events(session)
            self.assertEqual((event.kind, event.result.status, event.result.error.code), (
                "finished", "failed", "core_error",
            ))

    async def test_a_refused_mode_change_leaves_the_session_usable_and_sends_no_consent(self):
        script = Script()
        script.steps.extend([_READ, _READ])  # the open request, then the mode change
        script.result("mode", error={
            "code": "permission_denied", "reason": "unrestricted_ack_required", "message": "Synthetic.",
        })
        script.steps.append(_READ)
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        script.event("turn_finished", "t1", outcome="completed", error=None)
        script.steps.append(_READ)
        script.result("close")
        script.finish()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "mode", "send", "close")
            async with session:
                refused = await session.set_approval_mode("full_access")
                self.assertEqual((refused.outcome, refused.error.reason), ("rejected", "unrestricted_ack_required"))
                self.assertEqual((await session.send("Synthetic.")).command_id, "send")
            events = await self.events(session)
            self.assertEqual([event.kind for event in events], [
                "command_result", "command_result", "turn_started", "turn_finished", "command_result", "finished",
            ])
            sent = await self.writes(session)
        self.assertEqual([frame["type"] for frame in sent], ["open_session", "set_mode", "send", "close"])
        self.assertIs(sent[1]["acknowledge_unrestricted"], False)

    async def test_tool_call_of_a_named_app_server_reaches_the_app(self):
        script = Script()
        script.steps.extend([_READ, _READ])  # the open request, then the message
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        for status in ("started", "completed"):
            script.event("tool_call", "t1", call_id="call", tool="lookup", category="mcp", status=status, server="catalog")
        script.event("turn_finished", "t1", outcome="completed", error=None)
        script.steps.append(_READ)
        script.result("close")
        script.finish()
        server = AppToolsConfig(self.root / "server", allowed_tools=["lookup"])
        async with asyncio.timeout(_BUDGET):
            session = await self.open(
                script, "send", "close", workspace_trusted=False, session="ephemeral", permissions="app_tools",
                app_tools=AppToolsServers({"catalog": server}))
            async with session:
                await session.send("Synthetic.")
            events = await self.events(session)
        self.assertEqual([(event.tool, event.server, event.status) for event in events if event.kind == "tool_call"],
                         [("lookup", "catalog", "started"), ("lookup", "catalog", "completed")])
        self.assertEqual((events[-1].kind, events[-1].result.status), ("finished", "closed"))

    async def test_shared_api_round_trip_preserves_ids_model_and_core_rejection(self):
        for provider in _protocol_tables.PROVIDERS:
            with self.subTest(provider=provider):
                await self.round_trip(provider)

    async def round_trip(self, provider):
        script = Script(provider, features=("interactive", "interactive_permission_modes"))
        script.steps.extend([_READ, _READ])  # Wait for send before reporting readiness.
        script.state()
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        script.event("approval_review_started", "t1", review_id="review:r1", call_id="call-private")
        script.event("approval_review_completed", "t1", review_id="review:r1", status="denied")
        script.event(
            "approval_request", "t1", request_id="request-private", kind="tool",
            decisions=["allow", "deny"], preview_complete=True,
            action={"tool": "Write", "input": {"value": _PRIVATE}, "paths": [_PRIVATE]},
        )
        script.steps.append(_READ)
        script.result("reply", error={
            "code": "invalid_request", "reason": "request_not_pending", "message": _PRIVATE,
        })
        script.event("turn_finished", "t1", outcome="completed", error=None)
        script.steps.append(_READ)
        script.result("mode", error={
            "code": "permission_denied", "reason": "unrestricted_ack_required", "message": _PRIVATE,
        })
        script.steps.append(_READ)
        script.result("title")
        script.steps.append(_READ)
        script.result("close")
        script.finish()

        async with asyncio.timeout(_BUDGET):
            session = await self.open(
                script, "send", "review", "reply", "mode", "title", "close",
                model="selected-model", effort="selected-effort",
                approval_mode="full_access", acknowledge_unrestricted=True,
            )
            self.assertIsInstance(session, AssistantSession)
            async with session:
                stream = session.events()
                self.assertEqual((await session.send(_PRIVATE)).command_id, "send")
                seen = [await anext(stream) for _ in range(6)]
                started, reviewed, approval = seen[3:]
                self.assertIsInstance(started, ApprovalReviewStarted)
                self.assertIsInstance(reviewed, ApprovalReviewCompleted)
                self.assertEqual((started.review_id, reviewed.review_id, reviewed.status), ("review:r1", "review:r1", "denied"))
                self.assertIsInstance(approval, ApprovalRequest)
                self.assertEqual((approval.approval_kind, approval.action["input"]["value"]), ("tool", _PRIVATE))
                with self.assertRaises(FrozenInstanceError):
                    approval.request_id = "other"
                with self.assertRaises(SessionError) as error:
                    await session.reply(reviewed.review_id, "allow")
                self.assertEqual(error.exception.code, "invalid_request")
                reply = await session.reply(approval.request_id, "deny", message=_PRIVATE)
                self.assertEqual((reply.outcome, reply.error.reason), ("rejected", "request_not_pending"))
                mode = await session.set_approval_mode("full_access")
                self.assertEqual(mode.error.reason, "unrestricted_ack_required")
                self.assertEqual((await session.set_title(_PRIVATE)).outcome, "accepted")
            with self.assertRaises(SessionError) as closing:
                await session.send("too late")
            self.assertEqual(closing.exception.code, "session_closing")
            seen.extend([event async for event in stream])
            self.assertEqual(seen[-1].result.native_session_id, _NATIVE)
            self.assertEqual(sum(event.kind == "finished" for event in seen), 1)
            for hidden in (_PRIVATE, _REF, _NATIVE, "request-private", "review:r1", "call-private"):
                self.assertNotIn(hidden, repr(seen))
            sent = await self.writes(session)

        opened, send, reply, mode, title, close = sent
        self.assertEqual((opened["provider"], opened["model"], opened["effort"]), (
            provider, "selected-model", "selected-effort",
        ))
        self.assertIs(opened["acknowledge_unrestricted"], True)
        self.assertEqual((send["text"], reply["request_id"], reply["message"]), (
            _PRIVATE, approval.request_id, _PRIVATE,
        ))
        self.assertIs(mode["acknowledge_unrestricted"], False)
        self.assertEqual((title["title"], close["type"]), (_PRIVATE, "close"))

    async def test_question_and_plan_exit_replies_write_the_exact_core_request_ids(self):
        script = Script()
        script.steps.extend([_READ, _READ])
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        script.event(
            "approval_request", "t1", request_id="question-a1", kind="question",
            decisions=["answer", "deny"], preview_complete=True,
            action={"questions": [{
                "id": "q1", "question": "Which option?", "multi_select": False,
                "options": [{"label": "Synthetic option"}],
            }]},
        )
        script.steps.append(_READ)
        script.result("answer")
        script.event(
            "approval_request", "t1", request_id="plan-a2", kind="plan_exit",
            decisions=["accept", "deny"], preview_complete=True,
            action={"plan": "Synthetic plan", "next_modes": ["ask", "accept_edits"]},
        )
        script.steps.append(_READ)
        script.result("accept")
        script.event("turn_finished", "t1", outcome="plan_accepted", error=None, next_mode="ask")
        script.steps.append(_READ)
        script.result("close")
        script.finish()

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "send", "answer", "accept", "close", approval_mode="plan")
            await session.send("Plan a synthetic task.")
            async for event in session.events():
                if isinstance(event, ApprovalRequest):
                    if event.approval_kind == "question":
                        result = await session.reply(
                            event.request_id, "answer", answers={event.action["questions"][0]["id"]: "Synthetic option"},
                        )
                    else:
                        result = await session.reply(event.request_id, "accept", next_mode="ask")
                    self.assertEqual(result.outcome, "accepted")
                elif event.kind == "turn_finished":
                    await session.close()
            frames = await self.writes(session)
        self.assertEqual([frame for frame in frames if frame["type"] == "approval_reply"], [
            {"type": "approval_reply", "command_id": "answer", "request_id": "question-a1",
             "decision": "answer", "answers": {"q1": "Synthetic option"}},
            {"type": "approval_reply", "command_id": "accept", "request_id": "plan-a2",
             "decision": "accept", "next_mode": "ask"},
        ])

    async def test_interrupt_without_consumer_reads_ack_and_preserves_final_snapshot(self):
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=2)))
        script = Script()
        script.steps.extend([_READ, _READ])
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        script.event("answer_snapshot", "t1", text="retained")
        script.steps.extend([{"touch": "filled"}, _READ])
        script.result("interrupt")
        script.event("turn_finished", "t1", outcome="interrupted", error=None)
        script.finish()

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "send", "interrupt")
            await session.send("begin")
            self.assertTrue(await wait_for_path(self.case / "filled", _BUDGET))
            self.assertEqual((await session.interrupt()).outcome, "accepted")
            events = await self.events(session)

        self.assertEqual([event.kind for event in events], [
            "command_result", "turn_started", "answer_snapshot", "command_result", "turn_finished", "finished",
        ])
        self.assertEqual(events[2].text, "retained")
        self.assertEqual(events[4].outcome, "interrupted")

    async def test_close_without_consumer_drains_and_merges_discard_counts(self):
        self.enterContext(patch.object(
            _session_api, "SessionQueue", partial(SessionQueue, frames=3, reserve_bytes=4096),
        ))
        script = Script()
        script.steps.extend([_READ, _READ])
        script.state()
        script.result("send")
        script.event("turn_started", "t1", command_id="send")
        for i in range(5):
            script.event("answer_snapshot", "t1", text=f"snapshot {i}")
        script.steps.extend([{"touch": "filled"}, _READ])
        script.result("close")
        script.event("turn_finished", "t1", outcome="interrupted", error=None)
        script.event("notice", reason="events_discarded", count=7)
        script.finish()

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "send", "close")
            await session.send("begin")
            self.assertTrue(await wait_for_path(self.case / "filled", _BUDGET))
            first, second = await asyncio.gather(session.close(), session.close())
            self.assertIs(first, second)
            self.assertEqual(first.outcome, "accepted")
            with self.assertRaises(SessionError) as closed:
                await session.close()
            self.assertEqual(closed.exception.code, "session_closing")
            events = await self.events(session)
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "send", "close",
            ])
        self.assertEqual([event.kind for event in events], [
            "session", "command_result", "turn_started", "answer_snapshot", "answer_snapshot",
            "answer_snapshot", "notice", "finished",
        ])
        self.assertEqual([event.text for event in events[3:6]], ["snapshot 0", "snapshot 1", "snapshot 2"])
        notice = events[-2]
        self.assertIsInstance(notice, SessionNotice)
        self.assertEqual((notice.reason, notice.count, notice.core_count, notice.sdk_count), (
            "events_discarded", 11, 7, 4,
        ))
        self.assertEqual(events[-1].result.status, "closed")

    async def test_reserve_breach_fails_interrupt_and_closes_core_stdin(self):
        self.enterContext(patch.object(
            _session_api, "SessionQueue", partial(SessionQueue, frames=1, reserve_bytes=1024),
        ))
        for hold in (False, True):
            with self.subTest(held_past_watchdog=hold):
                await self.reserve_breach(hold)

    async def reserve_breach(self, hold):
        self.enterContext(patch.object(
            _session_api, "CoreTransport", partial(_core_transport.CoreTransport, watchdog_seconds=1.0),
        ))
        script = Script()
        script.steps.append(_READ)
        script.state()
        script.steps.extend([{"touch": "filled"}, _READ])
        for _ in range(3):
            script.event("answer_snapshot", "t1", text="x" * 2048)
        script.steps.extend([_EOF, {"touch": "saw-eof"}])
        if hold:
            script.steps.append({"wait_for_file": "release", "timeout_ms": 15000})

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "interrupt")
            try:
                self.assertTrue(await wait_for_path(self.case / "filled", _BUDGET))
                with self.assertRaises(SessionError) as error:
                    await session.interrupt()
                self.assertEqual(error.exception.code, "consumer_stalled")
                self.assertTrue(await wait_for_path(self.case / "saw-eof", _BUDGET))
                events = await self.events(session)
                self.assertEqual(events[-1].result.error.code, "core_error" if hold else "consumer_stalled")
            finally:
                (self.case / "release").touch()

    async def test_out_of_order_command_results_settle_only_the_matching_call(self):
        script = Script()
        script.steps.extend([_READ, _READ, {"touch": "send-read"}, _READ])
        script.result("interrupt")
        script.steps.append({"wait_for_file": "release", "timeout_ms": 15000})
        script.result("send", error={"code": "cancelled", "message": "Interrupted before startup."})
        script.steps.append(_READ)
        script.result("close")
        script.finish()

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "send", "interrupt", "close")
            async with asyncio.TaskGroup() as tasks:
                send = tasks.create_task(session.send("begin"))
                try:
                    self.assertTrue(await wait_for_path(self.case / "send-read", _BUDGET))
                    self.assertEqual((await session.interrupt()).command_id, "interrupt")
                    self.assertFalse(send.done())
                finally:
                    (self.case / "release").touch()
            self.assertEqual((send.result().command_id, send.result().error.code), ("send", "cancelled"))
            await session.close()
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "send", "interrupt", "close",
            ])

    async def test_context_task_cancellation_before_readiness_writes_cancel(self):
        script = Script()
        script.steps.extend([_READ, _READ])
        script.finish(status="cancelled", error={"code": "cancelled", "message": "Cancelled."})

        entered = asyncio.Event()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script)

            async def hold():
                async with session:
                    entered.set()
                    await asyncio.Future()

            task = asyncio.create_task(hold())
            await entered.wait()
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            frames = await self.writes(session)
            self.assertEqual((await self.events(session))[-1].result.status, "cancelled")
        self.assertEqual([frame["type"] for frame in frames], ["open_session", "cancel"])

    async def test_cancellation_during_context_exit_waits_for_terminal_settlement(self):
        script = Script()
        script.steps.extend([_READ, _READ, {"touch": "close-read"}])
        script.result("close")
        script.steps.extend([_READ, {"touch": "cancel-read"}, {"wait_for_file": "release", "timeout_ms": 15000}])
        script.finish(status="cancelled", error={"code": "cancelled", "message": "Cancelled."})

        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "close")

            async def close_on_exit():
                async with session:
                    pass

            task = asyncio.create_task(close_on_exit())
            try:
                self.assertTrue(await wait_for_path(self.case / "close-read", _BUDGET))
                task.cancel()
                observed = asyncio.create_task(wait_for_path(self.case / "cancel-read", _BUDGET))
                try:
                    await asyncio.wait((task, observed), return_when=asyncio.FIRST_COMPLETED)
                    self.assertFalse(task.done())
                    self.assertTrue(observed.result())
                    self.assertIsNone(session._finished)
                finally:
                    observed.cancel()
                    await asyncio.gather(observed, return_exceptions=True)
            finally:
                (self.case / "release").touch()
                with self.assertRaises(asyncio.CancelledError):
                    await task
            self.assertEqual(session._finished.status, "cancelled")
            self.assertEqual((await self.events(session))[-1].result.status, "cancelled")
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "close", "cancel",
            ])

    async def test_manual_reply_without_iterator_preserves_receipt_and_one_resolution(self):
        for provider in _protocol_tables.PROVIDERS:
            for delayed in (False, True):
                with self.subTest(provider=provider, delayed=delayed):
                    script = Script(provider)
                    script.steps.append(_READ)
                    script.event(
                        "approval_request", "t1", request_id="manual", kind="command",
                        decisions=["accept", "decline"], preview_complete=True,
                        action={"command": "synthetic", "cwd": "/synthetic"},
                    )
                    script.steps.append(_READ)
                    if delayed:
                        script.steps.extend([{"touch": "submitted"}, {
                            "wait_for_file": "release", "timeout_ms": 15000,
                        }])
                    script.result("reply")
                    script.event("approval_resolved", "t1", request_id="manual",
                                 reason="answered", decision="accept")
                    script.finish()
                    async with asyncio.timeout(_BUDGET):
                        session = await self.open(script, "reply")
                        reply = asyncio.create_task(session.reply("manual", "accept"))
                        if delayed:
                            try:
                                self.assertTrue(await wait_for_path(self.case / "submitted", _BUDGET))
                                self.assertFalse(reply.done())
                            finally:
                                (self.case / "release").touch()
                        self.assertEqual((await reply).outcome, "accepted")
                        await session._transport.result()
                        self.assertFalse(session._receipts)
                        self.assertFalse(session._approvals)
                        events = await self.events(session)
                        self.assertEqual([event.kind for event in events], [
                            "approval_request", "command_result", "approval_resolved", "finished",
                        ])
                        self.assertEqual(sum(event.kind == "approval_resolved" for event in events), 1)
                        writes = await self.writes(session)
                        self.assertEqual([frame["type"] for frame in writes], ["open_session", "approval_reply"])
                        self.assertEqual(writes[-1]["decision"], "accept")

    async def test_last_receipt_at_hard_capacity_fails_without_waiting_for_iterator(self):
        self.enterContext(patch.object(
            _session_api, "CoreTransport", partial(_core_transport.CoreTransport, watchdog_seconds=1.0),
        ))
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=1)))
        script = Script()
        script.steps.extend([_READ, _READ])
        script.state()
        script.event("answer_snapshot", "t1", text="reserve full")
        script.result("reply")
        script.steps.append(_EOF)
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply")
            # Even the receipt which exhausts public capacity is consumed first.
            self.assertEqual((await session.reply("manual", "deny")).outcome, "accepted")
            finished = await session._transport.result()
            self.assertEqual(finished.result.error.code, "consumer_stalled")
            self.assertFalse(session._receipts)
            events = await self.events(session)
            self.assertEqual(events[-1].result.error.code, "consumer_stalled")
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "approval_reply",
            ])

    async def test_eof_without_receipt_settles_reply_without_iterator(self):
        script = Script()
        script.steps.extend([_READ, _READ])
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply")
            with self.assertRaises(SessionError) as error:
                await session.reply("manual", "deny")
            self.assertEqual(error.exception.code, "core_error")
            self.assertFalse(session._receipts)
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "approval_reply",
            ])

    async def test_unanswered_cards_protect_control_flow_until_bounded_overflow(self):
        self.enterContext(patch.object(
            _session_api, "CoreTransport", partial(_core_transport.CoreTransport, watchdog_seconds=1.0),
        ))
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=2)))
        waiting = self.observe_reader_wait()
        script = Script()
        script.steps.extend([_READ, {"touch": "ready"}, {"wait_for_file": "release", "timeout_ms": 15000}])
        for request_id in ("manual-1", "manual-2"):
            script.event(
                "approval_request", "t1", request_id=request_id, kind="command",
                decisions=["accept", "decline"], preview_complete=True,
                action={"command": "synthetic", "cwd": "/synthetic"},
            )
        for i in range(3):
            script.event("answer_snapshot", "t1", text=f"snapshot {i}")
        script.steps.append(_EOF)
        session = await self.open(script)
        self.assertTrue(await wait_for_path(self.case / "ready", _BUDGET))
        (self.case / "release").touch()
        async with asyncio.timeout(_BUDGET):
            await waiting.wait()
            result = await session._transport.result()
            self.assertEqual(result.result.error.code, "consumer_stalled")
            self.assertFalse(session._approvals)
            events = await self.events(session)
            self.assertEqual([event.kind for event in events], [
                "approval_request", "approval_request", "answer_snapshot", "answer_snapshot", "finished",
            ])
            self.assertEqual([frame["type"] for frame in await self.writes(session)], ["open_session"])

    async def test_unresolved_request_ids_have_a_bound_independent_of_public_reads(self):
        self.enterContext(patch.object(_session_api, "SESSION_QUEUE_FRAMES", 2))
        script = Script()
        script.steps.append(_READ)
        for request_id in ("manual-1", "manual-2", "manual-3"):
            script.event(
                "approval_request", "t1", request_id=request_id, kind="command",
                decisions=["accept", "decline"], preview_complete=True,
                action={"command": "synthetic", "cwd": "/synthetic"},
            )
        script.steps.append(_EOF)
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script)
            result = await session._transport.result()
            self.assertEqual(result.result.error.code, "consumer_stalled")
            self.assertFalse(session._approvals)
            self.assertEqual([frame["type"] for frame in await self.writes(session)], ["open_session"])


    async def test_active_iterator_truncates_updates_and_drains_buffered_bursts(self):
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=4)))
        script = Script()
        script.steps.extend([_READ, {"touch": "ready"}, {
            "wait_for_file": "release", "timeout_ms": 15000,
        }])
        start = len(script.steps)
        script.event("approval_request", "t1", request_id="manual", kind="command",
                     decisions=["accept", "decline"], preview_complete=True,
                     action={"command": "synthetic", "cwd": "/synthetic"})
        for _ in range(1024):
            script.event("answer_delta", "t1", text="x")
        for _ in range(1024):
            script.event("answer_snapshot", "t1", text="synthetic snapshot")
        script.event("approval_resolved", "t1", request_id="manual",
                     reason="provider_withdrawn", decision=None)
        script.event("turn_finished", "t1", outcome="completed", error=None)
        burst = "".join(json.dumps(step["emit"]) + "\n" for step in script.steps[start:])
        script.steps[start:] = [{"stdout": burst}]
        script.steps.append(_READ)
        script.result("title")
        script.finish()
        session = await self.open(script, "title")
        consumer = asyncio.create_task(self.events(session))
        try:
            self.assertTrue(await wait_for_path(self.case / "ready", _BUDGET))
            (self.case / "release").touch()
            async with asyncio.timeout(_BUDGET):
                self.assertEqual((await session.set_title("synthetic")).outcome, "accepted")
                events = await consumer
                self.assertEqual(events[-1].result.status, "closed")
                self.assertTrue(any(event.kind == "notice" and event.reason == "stream_truncated" for event in events))
                self.assertEqual([event.kind for event in events if event.kind in (
                    "approval_request", "approval_resolved", "command_result",
                )], ["approval_request", "approval_resolved", "command_result"])
        finally:
            consumer.cancel()
            await asyncio.gather(consumer, return_exceptions=True)

    async def test_concurrent_command_burst_waits_for_admission_with_active_iterator(self):
        count = _protocol_tables.SESSION_QUEUE_FRAMES + 20
        ids = [f"command-{i}" for i in range(count)]
        script = Script()
        script.steps.extend([_READ, {"touch": "ready"}, {
            "wait_for_file": "release", "timeout_ms": 15000,
        }])
        for command_id in ids:
            script.steps.append(_READ)
            script.result(command_id)
        script.finish()
        session = await self.open(script, *ids)
        consumer = asyncio.create_task(self.events(session))
        calls = []
        try:
            self.assertTrue(await wait_for_path(self.case / "ready", _BUDGET))
            calls = [asyncio.create_task(session.set_title("synthetic")) for _ in ids]
            # Queue the caller burst before allowing the fake to return receipts.
            await asyncio.sleep(0)
            (self.case / "release").touch()
            async with asyncio.timeout(_BUDGET):
                results = await asyncio.gather(*calls)
                self.assertEqual([result.command_id for result in results], ids)
                self.assertTrue(all(result.outcome == "accepted" for result in results))
                events = await consumer
                self.assertEqual(events[-1].result.status, "closed")
                self.assertEqual(sum(event.kind == "command_result" for event in events), count)
                writes = await self.writes(session)
                self.assertEqual([frame["command_id"] for frame in writes[1:]], ids)
        finally:
            for call in calls:
                call.cancel()
            consumer.cancel()
            await asyncio.gather(*calls, consumer, return_exceptions=True)


    async def test_reply_inside_iteration_waits_for_progress_at_full_control_capacity(self):
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=1)))
        script = Script()
        script.steps.append(_READ)
        script.event("approval_request", "t1", request_id="manual", kind="command",
                     decisions=["accept", "decline"], preview_complete=True,
                     action={"command": "synthetic", "cwd": "/synthetic"})
        script.steps.append(_READ)
        for _ in range(2):
            script.event("answer_snapshot", "t1", text="retained")
        script.result("reply")
        script.event("approval_resolved", "t1", request_id="manual", reason="answered", decision="accept")
        script.finish()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply")
            events = []
            async for event in session.events():
                events.append(event)
                if event.kind == "approval_request":
                    result = await session.reply(event.request_id, "accept")
                    self.assertEqual(result.outcome, "accepted")
            self.assertEqual([event.kind for event in events], [
                "approval_request", "answer_snapshot", "answer_snapshot", "command_result",
                "approval_resolved", "finished",
            ])
            self.assertEqual(events[-1].result.status, "closed")
            self.assertFalse(session._receipts)
            self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                "open_session", "approval_reply",
            ])

    async def test_lifecycle_cancellation_during_control_wait_settles_receipts_and_admission(self):
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=1)))
        self.enterContext(patch.object(_session_api, "SESSION_QUEUE_FRAMES", 1))
        waiting = self.observe_reader_wait()
        script = Script()
        script.steps.extend([_READ, _READ])
        script.event("answer_snapshot", "t1", text="one")
        script.event("answer_snapshot", "t1", text="two")
        script.event("answer_snapshot", "t1", text="held")
        script.steps.extend([_READ, {"touch": "saw-cancel"}])
        script.finish(status="cancelled", error={"code": "cancelled", "message": "Cancelled."})
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply", "waiting")
            calls = [asyncio.create_task(session.reply("manual", "deny")) for _ in range(2)]
            completions = [0, 0]
            for i, call in enumerate(calls):
                def completed(task, index=i):
                    completions[index] += 1
                call.add_done_callback(completed)
            try:
                await waiting.wait()
                self.assertEqual(len(session._receipts._pending), 1)
                self.assertTrue(all(not call.done() for call in calls))
                session._transport._task.cancel()
                results = await asyncio.gather(*calls, return_exceptions=True)
                self.assertTrue(all(isinstance(result, SessionError) and result.code == "cancelled" for result in results))
                self.assertEqual(completions, [1, 1])
                await session._transport.closed()
                await session._transport._task
                self.assertIsNotNone(session._transport._facts.exited_at)
                self.assertTrue(await wait_for_path(self.case / "saw-cancel", _BUDGET))
                self.assertFalse(session._receipts)
                self.assertFalse(session._receipts._queued)
                self.assertEqual((await self.events(session))[-1].result.status, "cancelled")
                self.assertEqual([frame["type"] for frame in await self.writes(session)], [
                    "open_session", "approval_reply", "cancel",
                ])
            finally:
                for call in calls:
                    call.cancel()
                await asyncio.gather(*calls, return_exceptions=True)


    async def test_negotiated_reply_receipts_bypass_lossless_backlog(self):
        self.use_credited_queue()
        script = Script(features=("interactive", "interactive_event_credit"))
        script.steps.append(_READ)
        script.event("approval_request", "t1", request_id="manual", kind="command",
                     decisions=["accept", "decline"], preview_complete=True,
                     action={"command":"synthetic", "cwd":"/synthetic"})
        script.steps.extend([_READ, _READ, _READ])  # credit, reply, interrupt
        script.event("answer_snapshot", "t1", text="lossless message 0")
        script.result("reply")
        script.result("interrupt")
        script.steps.append({"emit": {
            "type":"commands_done", "session_ref":_REF, "provider":script.provider,
            "last_sequence":script.sequence, "ordinary_count":2, "close_id":None,
            "status":"closed", "error_code":None,
        }})
        for i in (1, 2):
            script.event("answer_snapshot", "t1", text=f"lossless message {i}")
        script.event("approval_resolved", "t1", request_id="manual", reason="answered", decision="decline")
        script.finish()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply", "interrupt")
            events = []
            async for event in session.events():
                events.append(event)
                if event.kind == "approval_request":
                    reply = asyncio.create_task(session.reply(event.request_id, "decline"))
                    interrupt = asyncio.create_task(session.interrupt())
                    results = await asyncio.gather(reply, interrupt)
                    self.assertEqual([result.outcome for result in results], ["accepted", "accepted"])
            self.assertEqual([event.sequence for event in events[:-1]], list(range(1,8)))
            self.assertEqual([event.text for event in events if event.kind == "answer_snapshot"],
                             [f"lossless message {i}" for i in range(3)])
            self.assertEqual(sum(event.kind == "approval_resolved" for event in events), 1)
            self.assertEqual(events[-1].result.status, "closed")

    async def test_close_and_cancel_wake_a_terminal_reader_wait(self):
        self.use_credited_queue()
        waiting = self.observe_reader_wait()
        for action in ("close", "cancel"):
            with self.subTest(action=action):
                waiting.clear()
                script = Script(features=("interactive", "interactive_event_credit"))
                script.steps.append(_READ)
                script.event("answer_snapshot", "t1", text="first")
                script.steps.append({"emit": {
                    "type":"commands_done", "session_ref":_REF, "provider":script.provider,
                    "last_sequence":1, "ordinary_count":0, "close_id":None,
                    "status":"closed", "error_code":None,
                }})
                script.event("answer_snapshot", "t1", text="second")
                script.finish()
                async with asyncio.timeout(_BUDGET):
                    session = await self.open(script)
                    await waiting.wait()
                    if action == "close":
                        with self.assertRaises(SessionError) as error:
                            await session.close()
                        self.assertEqual(error.exception.code, "session_closing")
                    else:
                        session._transport.cancel()
                        await session._transport.result()
                    events = await self.events(session)
                    self.assertEqual([event.text for event in events if event.kind == "answer_snapshot"], ["first"])
                    notices = [event for event in events if event.kind == "notice"]
                    self.assertEqual(len(notices), 1)
                    self.assertEqual((notices[0].reason, notices[0].count), ("events_discarded", 1))
                    self.assertEqual(events[-1].kind, "finished")

    async def test_terminal_policy_approval_backlog_preserves_lossless_output(self):
        self.use_credited_queue()
        script = Script(features=("interactive", "interactive_event_credit", "approval_policy"))
        script.steps.append(_READ)
        script.event("answer_snapshot", "t1", text="first")
        script.steps.append({"emit": {
            "type":"commands_done", "session_ref":_REF, "provider":script.provider,
            "last_sequence":1, "ordinary_count":0, "close_id":None,
            "status":"failed", "error_code":"provider_error",
        }})
        script.event("approval_request", "t1", request_id="late", kind="command",
                     decisions=["accept", "decline"], preview_complete=True,
                     action={"command":"synthetic", "cwd":"/synthetic"})
        script.event("answer_snapshot", "t1", text="last")
        script.event("approval_resolved", "t1", request_id="late", reason="draining", decision="decline")
        script.finish(status="failed", error={"code":"provider_error", "message":"Synthetic exit."})
        waiting = self.observe_reader_wait()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, approval_policy="auto_approve")
            with patch.object(session._transport, "cancel", wraps=session._transport.cancel) as cancel:
                await waiting.wait()
                events = await self.events(session)
                self.assertEqual([event.sequence for event in events[:-1]], [1,2,3,4])
                self.assertEqual(events[-1].result.error.code, "provider_error")
                self.assertFalse(any(event.kind == "notice" for event in events))
                self.assertFalse(session._policy_tasks)
                cancel.assert_not_called()
                self.assertEqual([frame["type"] for frame in await self.writes(session)], ["open_session"])

    async def test_lossless_backlog_before_reply_receipt_fails_bounded_without_grant(self):
        self.enterContext(patch.object(_session_api, "SessionQueue", partial(SessionQueue, frames=1)))
        self.enterContext(patch.object(
            _session_api, "CoreTransport", partial(_core_transport.CoreTransport, watchdog_seconds=1.0),
        ))
        script = Script()
        script.steps.append(_READ)
        script.event("approval_request", "t1", request_id="manual", kind="command",
                     decisions=["accept", "decline"], preview_complete=True,
                     action={"command": "synthetic", "cwd": "/synthetic"})
        script.steps.extend([_READ, _READ])
        for i in range(3):
            script.event("answer_snapshot", "t1", text=f"lossless message {i}")
        script.result("reply")
        script.result("interrupt")
        script.event("approval_resolved", "t1", request_id="manual", reason="answered", decision="decline")
        script.finish()
        async with asyncio.timeout(_BUDGET):
            session = await self.open(script, "reply", "interrupt")
            calls = []
            completions = [0, 0]
            events = []
            try:
                async for event in session.events():
                    events.append(event)
                    if event.kind == "approval_request":
                        calls = [asyncio.create_task(session.reply(event.request_id, "decline")),
                                 asyncio.create_task(session.interrupt())]
                        for i, call in enumerate(calls):
                            def completed(task, index=i):
                                completions[index] += 1
                            call.add_done_callback(completed)
                        # Deliberately pause consumption before three lossless messages.
                        with self.assertRaises(SessionError) as error:
                            await calls[0]
                        self.assertEqual(error.exception.code, "consumer_stalled")
                results = await asyncio.gather(*calls, return_exceptions=True)
                self.assertTrue(all(isinstance(result, SessionError) and result.code == "consumer_stalled"
                                    for result in results))
                self.assertEqual(completions, [1, 1])
                self.assertEqual(events[-1].result.error.code, "consumer_stalled")
                self.assertFalse(any(event.kind == "command_result" for event in events))
                writes = await self.writes(session)
                self.assertEqual([frame["type"] for frame in writes], [
                    "open_session", "approval_reply", "interrupt",
                ])
                self.assertEqual([frame["decision"] for frame in writes if frame["type"] == "approval_reply"],
                                 ["decline"])
                self.assertIsNotNone(session._transport._facts.exited_at)
            finally:
                for call in calls:
                    call.cancel()
                await asyncio.gather(*calls, return_exceptions=True)
