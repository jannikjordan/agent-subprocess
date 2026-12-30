"""`open_session` against the check: the request is written only after the core
allowed it, and a chat that ends before leaves nothing behind.

The transport's state table is in test_core_check; these are the rows as a chat
meets them, through the public entry.
"""

import asyncio
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _binaries import fake_core
from _scenarios import install_sidecar, wait_until
from agent_subprocess import Client, RunSettingError, SessionRequest, _session_api
from agent_subprocess._transport import (
    core_transport as _core_transport,
    launch as _launch,
    locate as _locate,
    core_process as _process,
)
from test_core_check import _EOF, _HELLO, _LINE, checked, core_is_gone, frames_read, frames_sent, refusal

_BOUND = 15
_REF = "chat-check"
_OBSERVED = "core.observations.jsonl"


def answer(**changes) -> dict:
    return checked(**{"id": _REF, **changes})


class ChatFixture(unittest.TestCase):
    """A scripted core behind `Client.open_session`. Also for a test with a loop
    of its own: an `IsolatedAsyncioTestCase` cannot undo its patches outside a run."""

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

        self.watchdog = _core_transport.WATCHDOG_SECONDS
        for patched in (patch.object(_session_api, "CoreTransport", keep),
                        patch.object(_session_api, "uuid4", return_value=SimpleNamespace(hex=_REF)),
                        patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.core)})):
            self.enterContext(patched)

    def script(self, *steps, hello=_HELLO):
        # A file of its own: Windows keeps the last one while its core exits.
        self.core = Path(tempfile.mkdtemp(dir=self.root)) / self.core.name
        os.environ[_locate.CORE_PATH_VARIABLE] = str(self.core)
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [{"emit": hello}, *steps]},
                        _OBSERVED)
        self.transports.clear()

    def request(self, **settings) -> SessionRequest:
        return SessionRequest(**{"provider": "codex", "cwd": self.root, "workspace_trusted": True, **settings})

    def opening(self, request=None):
        return Client().open_session(request or self.request())

    def frames(self) -> list:
        return frames_read(self.core.with_name(_OBSERVED))

    def sent(self) -> list:
        return frames_sent(self.core.with_name(_OBSERVED))



class ChatCheckTest(ChatFixture, unittest.IsolatedAsyncioTestCase):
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

    async def test_a_second_answer_that_is_already_there_writes_no_request(self):
        """Both answers arrive in one write, before anything can be sent."""
        both = (json.dumps(answer()["emit"]) + "\n") * 2
        self.script(_LINE, {"stdout_hex": both.encode().hex()}, _EOF)
        result = await self.ended()
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))
        self.assertEqual(self.frames(), ["check"])
        await self.nothing_stays()

    async def test_a_refusal_with_a_second_answer_stays_the_refusal(self):
        both = json.dumps(answer(refusal=refusal("setting"))["emit"]) + "\n" + json.dumps(answer()["emit"]) + "\n"
        self.script(_LINE, {"stdout_hex": both.encode().hex()}, _EOF)
        with self.assertRaisesRegex(RunSettingError, "Synthetic refusal."):
            await self.opening()
        self.assertEqual(self.frames(), ["check"])
        await self.nothing_stays()

    async def test_a_late_answer_changes_nothing(self):
        self.script(_LINE, _EOF, answer())
        with patch.object(_launch, "_SESSION_HANDSHAKE_SECONDS", 5.0):
            result = await self.ended()
        self.assertEqual((result.status, result.error.code), ("timed_out", "timeout"))
        self.assertEqual(self.frames(), ["check"])
        await self.nothing_stays()

    async def test_a_core_that_never_answers_is_let_go_at_the_watchdog(self):
        self.script(_LINE, {"sleep_ms": 30000})
        self.watchdog = 0.5
        with patch.object(_launch, "_SESSION_HANDSHAKE_SECONDS", 5.0):
            result = await self.ended()
        self.assertEqual(result.error.code, "core_error")
        await self.nothing_stays()

    async def test_cancel_once_or_twice_while_checking_writes_no_request(self):
        for times in (1, 2):
            with self.subTest(times=times):
                self.script(_LINE, {"touch": "asked"}, _EOF, answer())
                opening = asyncio.create_task(self.opening())
                self.assertTrue(await wait_until(self.core.with_name("asked").exists, _BOUND))
                for _ in range(times):
                    opening.cancel()
                    await asyncio.sleep(0)
                with self.assertRaises(asyncio.CancelledError):
                    async with asyncio.timeout(_BOUND):
                        await opening
                self.assertEqual(self.frames(), ["check"])
                await self.nothing_stays()

    async def test_a_caller_cancelled_while_a_refusal_ends_the_core_waits_for_it(self):
        self.script(_LINE, answer(refusal=refusal("setting")), {"sleep_ms": 60000})
        self.watchdog = 1.0
        opening = asyncio.create_task(self.opening())
        self.assertTrue(await wait_until(lambda: self.transports and self.transports[0].answer, _BOUND))
        for _ in range(2):
            await asyncio.sleep(0.05)
            opening.cancel()
        with self.assertRaises(asyncio.CancelledError):
            async with asyncio.timeout(_BOUND):
                await opening
        self.assertIsNotNone(self.transports[0]._process.returncode)

    async def test_an_unhashable_provider_fails_as_it_always_did(self):
        consent = 'Set workspace_trusted=True to acknowledge the workspace for a user_cli session.'
        rows = (({"workspace_trusted": False}, answer(refusal=refusal("setting", message=consent)), RunSettingError),
                ({}, answer(refusal=refusal(code="unsupported_setting")), TypeError))
        for provider in (["codex"], ("codex", [])):  # the second claims to be hashable
            for settings, step, error in rows:
                with self.subTest(provider=provider, error=error.__name__):
                    self.script(_LINE, step, _EOF)
                    with self.assertRaises(error):
                        await self.opening(self.request(provider=provider, **settings))
                    self.assertEqual(self.frames(), ["check"])
                    await self.nothing_stays()

    async def test_a_refusal_does_not_wait_for_a_core_the_system_will_not_kill(self):
        self.script(_LINE, answer(refusal=refusal("setting")), {"sleep_ms": 8000})
        self.watchdog = 0.5
        with patch.object(_process._CoreProcess, "kill", side_effect=PermissionError):
            with self.assertRaises(RunSettingError):
                async with asyncio.timeout(5):
                    await self.opening()
        await asyncio.wait_for(self.transports[0].closed(), _BOUND)


class ChatLoopShutdownTest(ChatFixture):
    async def asked(self) -> asyncio.Task:
        opening = asyncio.create_task(self.opening())
        await wait_until(self.core.with_name("asked").exists, _BOUND)
        return opening

    def test_a_loop_that_closes_while_checking_ends_the_core(self):
        self.script(_LINE, {"touch": "asked"}, _EOF)
        opening = asyncio.run(asyncio.wait_for(self.asked(), _BOUND))
        self.assertTrue(opening.cancelled())
        transport, = self.transports
        self.assertTrue(asyncio.run(wait_until(lambda: transport._process.returncode is not None, _BOUND)))
        self.assertEqual(self.frames(), ["check"])

    def test_a_loop_closed_hard_leaves_no_core_behind_that_got_no_request(self):
        """The core ignores the end of its input, and nothing of the loop runs again."""
        self.script(_LINE, {"touch": "asked"}, {"sleep_ms": 60000})
        self.watchdog = 0.5
        loop = asyncio.new_event_loop()
        loop.run_until_complete(asyncio.wait_for(self.asked(), _BOUND))
        loop.close()
        transport, = self.transports
        transport._process._thread.join(_BOUND)
        core_is_gone(self, transport)


if __name__ == "__main__":
    unittest.main()
