"""`open_session` against the check: the request is written only after the core
allowed it, and a chat that ends before leaves nothing behind.

The transport's state table is in test_core_check; these are the rows as a chat
meets them, through the public entry.
"""

import asyncio
import os
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _binaries import fake_core
from _scenarios import install_sidecar, wait_until
from agent_subprocess import Client, RunSettingError, SessionRequest, _core, _session_api
from test_core_check import _EOF, _HELLO, _LINE, checked, frames_read, refusal

_BOUND = 15
_REF = "chat-check"
_OBSERVED = "core.observations.jsonl"


def answer(**changes) -> dict:
    return checked(**{"id": _REF, **changes})


class ChatCheckTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.core = self.root / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
        self.transports = []
        create = _session_api.CoreTransport

        def keep(*args, **kwargs):
            kwargs.setdefault("watchdog_seconds", self.watchdog)
            self.transports.append(create(*args, **kwargs))
            return self.transports[-1]

        self.watchdog = _core.WATCHDOG_SECONDS
        for patched in (patch.object(_session_api, "CoreTransport", keep),
                        patch.object(_session_api, "uuid4", return_value=SimpleNamespace(hex=_REF)),
                        patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(self.core)})):
            self.enterContext(patched)

    def script(self, *steps):
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [{"emit": _HELLO}, *steps]},
                        _OBSERVED)
        for name in (_OBSERVED, "asked"):
            self.core.with_name(name).unlink(missing_ok=True)
        self.transports.clear()

    def opening(self):
        return Client().open_session(SessionRequest("codex", self.root, workspace_trusted=True))

    def frames(self) -> list:
        return frames_read(self.core.with_name(_OBSERVED))

    async def ended(self):
        """The failed result on the event stream of a chat that did not open."""
        async with asyncio.timeout(_BOUND):
            session = await self.opening()
            event, = [event async for event in session.events()]
            await self.transports[0].closed()
        return event.result

    async def nothing_stays(self):
        transport, = self.transports
        await asyncio.wait_for(transport.closed(), _BOUND)
        self.assertIsNotNone(transport._process.returncode)

        def quiet():
            return not [thread for thread in threading.enumerate() if thread.name == "agent-subprocess-payload"]

        self.assertTrue(await wait_until(quiet, _BOUND), "a payload thread stayed")
        others = [task for task in asyncio.all_tasks() if task is not asyncio.current_task() and not task.done()]
        self.assertEqual(others, [])

    async def test_the_request_follows_only_an_answer_that_allows_it(self):
        self.script(_LINE, answer(), _LINE)
        await self.ended()
        self.assertEqual(self.frames(), ["check", "open_session"])

    async def test_a_bad_answer_or_an_early_end_writes_no_request(self):
        rows = {
            "wrong id": [_LINE, answer(id="other"), _EOF],
            "a run's answer": [_LINE, {"emit": {"type": "commands_done"}}, _EOF],
            "exit": [_LINE],
            "closed output": [_LINE, {"close_stdout": True}, _EOF],
        }
        for name, steps in rows.items():
            with self.subTest(name):
                self.script(*steps)
                result = await self.ended()
                self.assertEqual((result.status, result.error.code), ("failed", "core_error"))
                self.assertEqual(self.frames(), ["check"])
                await self.nothing_stays()

    async def test_a_second_answer_fails_the_chat(self):
        self.script(_LINE, answer(), _LINE, answer(), _EOF)
        result = await self.ended()
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))

    async def test_a_late_answer_changes_nothing(self):
        self.script(_LINE, _EOF, answer())
        with patch.object(_core, "_SESSION_HANDSHAKE_SECONDS", 5.0):
            result = await self.ended()
        self.assertEqual((result.status, result.error.code), ("timed_out", "timeout"))
        self.assertEqual(self.frames(), ["check"])
        await self.nothing_stays()

    async def test_a_core_that_never_answers_is_let_go_at_the_watchdog(self):
        self.script(_LINE, {"sleep_ms": 30000})
        self.watchdog = 0.5
        with patch.object(_core, "_SESSION_HANDSHAKE_SECONDS", 5.0):
            result = await self.ended()
        self.assertEqual(result.error.code, "core_error")
        await self.nothing_stays()

    async def test_cancel_once_or_twice_while_checking_writes_no_request(self):
        for times in (1, 2):
            with self.subTest(times=times):
                self.script(_LINE, {"touch": "asked"}, _EOF, answer())
                opening = asyncio.create_task(self.opening())
                self.assertTrue(await wait_until((self.root / "asked").exists, _BOUND))
                for _ in range(times):
                    opening.cancel()
                    await asyncio.sleep(0)
                with self.assertRaises(asyncio.CancelledError):
                    async with asyncio.timeout(_BOUND):
                        await opening
                self.assertEqual(self.frames(), ["check"])
                await self.nothing_stays()

    async def test_a_refusal_does_not_wait_for_a_core_the_system_will_not_kill(self):
        self.script(_LINE, answer(refusal=refusal("setting")), {"sleep_ms": 8000})
        self.watchdog = 0.5
        with patch.object(_core._CoreProcess, "kill", side_effect=PermissionError):
            with self.assertRaises(RunSettingError):
                async with asyncio.timeout(5):
                    await self.opening()
        await asyncio.wait_for(self.transports[0].closed(), _BOUND)


class ChatLoopShutdownTest(unittest.TestCase):
    def test_a_loop_that_closes_while_checking_ends_the_core(self):
        case = ChatCheckTest("setUp")
        case.setUp()
        self.addCleanup(case.doCleanups)
        case.script(_LINE, {"touch": "asked"}, _EOF)

        async def abandon():
            opening = asyncio.create_task(case.opening())
            await wait_until((case.root / "asked").exists, _BOUND)
            return opening

        opening = asyncio.run(asyncio.wait_for(abandon(), _BOUND))
        self.assertTrue(opening.cancelled())
        transport, = case.transports
        self.assertTrue(asyncio.run(wait_until(lambda: transport._process.returncode is not None, _BOUND)))
        self.assertEqual(case.frames(), ["check"])


if __name__ == "__main__":
    unittest.main()
