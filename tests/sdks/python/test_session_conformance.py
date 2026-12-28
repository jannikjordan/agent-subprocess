"""Backpressure conformance through the private session queue and the debug core."""

import asyncio
import json
import os
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import debug_core, needs_debug_core
from _process_fixture import RELEASE_BOUND, eventually, lock_held
from _repository import REPOSITORY, CURRENT
from _scenarios import install_fake, wait_for_path
from _session_cases import ADAPTER_HOOK, adapter_handoff
from test_conformance import confined_environment

from agent_subprocess import Client, SessionRequest, _session_api
from agent_subprocess._session_queue import SessionQueue, CreditedSessionQueue
from agent_subprocess import _protocol_tables
from agent_subprocess._codec.session import SessionFrames, encode_command, encode_open_session
from agent_subprocess._codec.errors import WireError


_SESSION = "s1"
_PROVIDER = "codex"
_LINE_BYTES = 256
_BUDGET = 20


class UnreadTurnsTest(unittest.TestCase):
    def test_unread_turns_do_not_pile_up(self):
        for bound, frames, reserve_bytes in (("frames", 4, 2048), ("bytes", 5, 1024)):
            for overflow in ("answer_snapshot", "turn_finished", "command_result"):
                with self.subTest(bound=bound, overflow=overflow):
                    self.check_unread_turns(frames, reserve_bytes, overflow)

    def check_unread_turns(self, frames, reserve_bytes, overflow):
        decoder = SessionFrames(_SESSION, _PROVIDER)
        decoder.accept(json.dumps({"type": "hello", "protocol": 1, "core_version": "0.5.0", "features": CURRENT}).encode())
        queue = SessionQueue(_SESSION, _PROVIDER, frames=frames, reserve_bytes=reserve_bytes)
        sequence = 0

        def encode(kind, turn_id, data):
            nonlocal sequence
            sequence += 1
            frame = json.dumps({
                "type": "session_event", "session_ref": _SESSION, "provider": _PROVIDER,
                "sequence": sequence, "kind": kind, "turn_id": turn_id, "data": data,
            }).encode()
            return frame.ljust(_LINE_BYTES - 1) + b"\n"

        def result(command):
            return encode("command_result", None, {
                "command_id": command, "outcome": "accepted", "error": None,
            })

        def snapshot(turn):
            return encode("answer_snapshot", turn, {"text": "synthetic"})

        def terminal(turn):
            return encode("turn_finished", turn, {"outcome": "completed", "error": None})

        retained = []

        def offer(frame, **options):
            event = decoder.accept(frame[:-1])
            self.assertTrue(queue.offer(event, len(frame), **options))
            retained.append(event)

        offer(result("c1"), settled_result=True)
        offer(encode("turn_started", "t1", {"command_id": "c1"}))
        for _ in range(frames - 3):
            offer(snapshot("t1"))
        offer(terminal("t1"))
        self.assertFalse(queue.can_read())

        # A second accepted turn uses the reserve while the next send is
        # awaiting its result. The application has yet to consume any event.
        offer(result("c2"), settled_result=True)
        offer(encode("turn_started", "t2", {"command_id": "c2"}), awaiting_result=True)
        offer(snapshot("t2"), awaiting_result=True)
        last_reserved = terminal("t2") if overflow == "command_result" else snapshot("t2")
        offer(last_reserved, awaiting_result=True)
        self.assertTrue(queue.can_read(awaiting_result=True))
        if overflow == "command_result":
            wire = result("c3")
            with self.assertRaises(WireError) as error:
                queue.offer(decoder.accept(wire[:-1]), len(wire), settled_result=True)
            self.assertEqual(error.exception.code, "consumer_stalled")
        else:
            wire = terminal("t2") if overflow == "turn_finished" else snapshot("t2")
            with self.assertRaises(WireError) as error:
                queue.offer(decoder.accept(wire[:-1]), len(wire), awaiting_result=True)
            self.assertEqual(error.exception.code, "consumer_stalled")
        self.assertEqual([queue.pop() for _ in retained], retained)
        self.assertIsNone(queue.pop())


class CloseWithoutConsumerTest(unittest.IsolatedAsyncioTestCase):
    def fixture(self):
        path = REPOSITORY / "tests/conformance/cases/session/close_without_consumer.json"
        case = json.loads(path.read_text("utf-8"))
        root = Path(tempfile.mkdtemp())
        self.addAsyncCleanup(self.remove_fixture, root)
        workspace = root / "workspace"
        workspace.mkdir()
        (root / "elsewhere" / ".codex").mkdir(parents=True)
        adapter = case["adapter"]
        executable = install_fake(root, _PROVIDER, adapter["contain_fake_process"])
        environment = confined_environment(dict(os.environ), {}, root, "")
        environment[ADAPTER_HOOK] = adapter_handoff(root, adapter)
        return case, root, workspace, executable, environment

    @needs_debug_core
    async def test_public_close_without_consumer_releases_the_provider(self):
        case, root, workspace, executable, environment = self.fixture()
        environment["AGENT_SUBPROCESS_CORE_PATH"] = str(debug_core())
        saturated = asyncio.Event()

        class PressureQueue(CreditedSessionQueue):
            def __init__(self, session_ref, provider):
                super().__init__(session_ref, provider, frames=3)

            def offer(self, event, wire_bytes, **options):
                accepted = super().offer(event, wire_bytes, **options)
                if len(self._fifo) == 3:
                    saturated.set()
                return accepted

        session = None
        try:
            with patch.dict(os.environ, environment, clear=True), patch.object(
                _session_api, "CreditedSessionQueue", PressureQueue,
            ), patch.object(_protocol_tables, "EVENT_WINDOW_FRAMES", 3):
                async with asyncio.timeout(_BUDGET):
                    session = await Client(executables={_PROVIDER: executable}).open_session(
                        SessionRequest(_PROVIDER, workspace, workspace_trusted=True),
                    )
                    self.assertEqual((await session.send(case["script"][1]["send"])).outcome, "accepted")
                    for name in ("holding-lock", "filled"):
                        self.assertTrue(await wait_for_path(root / name, _BUDGET), name)
                    await saturated.wait()
                    self.assertTrue(lock_held(root / "provider.lock"))
                    self.assertEqual((await session.close()).outcome, "accepted")
                    self.assertTrue((root / "interrupt-observed").is_file())
                    self.assertFalse(lock_held(root / "provider.lock"))
                    events = [event async for event in session.events()]
        finally:
            (root / "release-provider").touch()
            if session is not None:
                session._transport.cancel()
                await asyncio.wait_for(session._transport.closed(), _BUDGET)
        notices = [event for event in events if event.kind == "notice"]
        notice, = notices
        self.assertEqual((notice.reason, events[-1].result.status), ("events_discarded", "closed"))
        self.assertEqual(sum(event.kind == "turn_finished" for event in events), 1)
        self.assertEqual(
            sum(event.kind == "answer_snapshot" for event in events) + notice.count,
            case["adapter"]["turns"][0][0]["snapshots"]["count"],
        )

    @needs_debug_core
    async def test_close_without_consumer_discards_exactly_once(self):
        case, root, workspace, executable, environment = self.fixture()
        core = await asyncio.create_subprocess_exec(
            debug_core(), env=environment, cwd=root,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            limit=65536,
        )
        try:
            async with asyncio.timeout(_BUDGET):
                await self.check_close(core, case, root, workspace, executable)
        finally:
            # Let the fixture exit even if a cleanup regression left it alive.
            (root / "release-provider").touch()
            if core.returncode is None:
                # Resume the pipe before reaping so a failed assertion
                # with pending output cannot hold the transport open.
                core._transport.get_pipe_transport(1).resume_reading()
                try:
                    core.kill()
                except ProcessLookupError:
                    pass
                await asyncio.wait_for(core.communicate(), _BUDGET)

    async def remove_fixture(self, root):
        lock = root / "provider.lock"
        # The provider must have seen the release marker and exited before
        # teardown removes it. Keep the fixture if that wait fails.
        released = await asyncio.to_thread(eventually, lambda: not lock_held(lock), RELEASE_BOUND)
        self.assertTrue(released, f"provider still holds its lock in {root}")
        shutil.rmtree(root)

    async def check_close(self, core, case, root, workspace, executable):
        async def read():
            wire = await core.stdout.readline()
            self.assertTrue(wire.endswith(b"\n"), "the core ended before the terminal frame")
            return json.loads(wire), len(wire)

        async def write(wire):
            core.stdin.write(wire)
            await core.stdin.drain()

        hello, _ = await read()
        self.assertIn("x_test_interactive_control", hello["features"])
        request = SessionRequest(_PROVIDER, workspace, workspace_trusted=True)
        await write(encode_open_session(_SESSION, request, executable))
        # Two public slots hold the initial attestation and send result.
        # Only the small turn-start and close result can fit the reserve.
        queue = SessionQueue(_SESSION, _PROVIDER, frames=2, reserve_bytes=512)
        frame, size = await read()
        self.assertEqual(frame["kind"], "session")
        self.assertTrue(queue.offer(frame, size))
        await write(encode_command("send", "work", text=case["script"][1]["send"]))
        frame, size = await read()
        self.assert_command_result(frame, "work")
        self.assertTrue(queue.offer(frame, size, settled_result=True))
        self.assertFalse(queue.can_read())

        reader = core._transport.get_pipe_transport(1)
        reader.pause_reading()
        for name in ("holding-lock", "filled"):
            self.assertTrue(await wait_for_path(root / name, _BUDGET), name)
        lock = root / "provider.lock"
        self.assertTrue(lock_held(lock), "the provider never held the lock")
        queue.begin_close("close")
        await write(encode_command("close", "close"))
        self.assertTrue(await wait_for_path(root / "interrupt-observed", _BUDGET))
        self.assertTrue(await wait_for_path(root / "cleanup-started", _BUDGET))
        reader.resume_reading()

        close_seen = False
        snapshots = 0
        notices = []
        reserved = []
        while True:
            frame, size = await read()
            if frame["type"] == "finished":
                self.assertTrue(close_seen, "finished preceded the close result")
                self.assertTrue(notices, "finished preceded the core discard notice")
                self.assertIs(
                    frame.get("x_test_cleanup_complete"), True,
                    "finished was published before adapter cleanup completed",
                )
                self.assertFalse(lock_held(lock), "provider still alive at finished")
                self.assertEqual(frame["session"]["status"], "closed")
                queue.finish()
                break
            if frame["kind"] == "answer_snapshot":
                self.assertFalse(close_seen, "a snapshot overtook shutdown after the cutoff")
                snapshots += 1
            if frame["kind"] == "command_result":
                self.assert_command_result(frame, "close")
                self.assertFalse(close_seen, "close settled twice")
                close_seen = True
            if frame["kind"] in ("turn_started", "command_result"):
                reserved.append(frame)
            if frame["kind"] == "notice":
                notices.append(frame["data"])
            self.assertTrue(queue.offer(frame, size))

        offered = case["adapter"]["turns"][0][0]["snapshots"]["count"]
        core_count = offered - snapshots
        self.assertGreater(core_count, 0)
        self.assertEqual(notices, [{"reason": "events_discarded", "count": core_count}])
        self.assertCountEqual([frame["kind"] for frame in reserved], ["turn_started", "command_result"])
        self.assertEqual([queue.pop()["kind"] for _ in range(2)], ["session", "command_result"])
        self.assertEqual([queue.pop() for _ in reserved], reserved)
        self.assertEqual(queue.pop()["data"], {
            "reason": "events_discarded", "count": offered + 1,
            "core_count": core_count, "sdk_count": snapshots + 1,
        })
        self.assertIsNone(queue.pop())
        self.assertEqual(await core.stdout.read(), b"", "frames followed finished")
        self.assertEqual(await core.wait(), 0)

    def assert_command_result(self, frame, command):
        self.assertEqual(frame["kind"], "command_result")
        self.assertEqual(frame["data"], {"command_id": command, "outcome": "accepted", "error": None})
