"""Backpressure conformance through the session queue and the debug core."""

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
from _repository import REPOSITORY
from _scenarios import install_fake, wait_for_path
from _session_cases import ADAPTER_HOOK, adapter_handoff
from test_conformance import confined_environment

from agent_subprocess import Client, SessionRequest, _session_api
from agent_subprocess._session_queue import SessionQueue
from agent_subprocess import _protocol_tables


_PROVIDER = "codex"
_BUDGET = 20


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

        class PressureQueue(SessionQueue):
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
                _session_api, "SessionQueue", PressureQueue,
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

    async def remove_fixture(self, root):
        lock = root / "provider.lock"
        # The provider must have seen the release marker and exited before
        # teardown removes it. Keep the fixture if that wait fails.
        released = await asyncio.to_thread(eventually, lambda: not lock_held(lock), RELEASE_BOUND)
        self.assertTrue(released, f"provider still holds its lock in {root}")
        shutil.rmtree(root)
