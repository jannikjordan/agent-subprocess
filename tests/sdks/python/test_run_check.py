"""What the application sees of a run's check: `Session`, `Client.start` and `Client.run`.

The core is fake-core where a case needs an answer no real core gives, and the
real core with a fake CLI where the case is about what gets started.
"""

import asyncio
import os
import tempfile
import time
import types
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, real_core
from _scenarios import install_fake, install_sidecar, observations, read_observations
from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, Session, SessionError, _client
from agent_subprocess._transport import locate as _locate
from test_core_check import _EOF, _HELLO, _LINE, _OBSERVED, BOUND, RUN_ID, checked, refusal


def request(**settings) -> RunRequest:
    return RunRequest("codex", ".", Prompt.text("Synthetic."), **{"deadline_seconds": 30, **settings})


class CheckedRunTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.core = self.root / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
        self.real = real_core()
        for patcher in (patch.object(_client.uuid, "uuid4", return_value=types.SimpleNamespace(hex=RUN_ID)),
                        patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.core)})):
            patcher.start()
            self.addCleanup(patcher.stop)

    def script(self, *steps) -> None:
        # A file of its own: Windows keeps the last one while its core exits.
        self.core = Path(tempfile.mkdtemp(dir=self.root)) / self.core.name
        os.environ[_locate.CORE_PATH_VARIABLE] = str(self.core)
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [{"emit": _HELLO}, *steps]},
                        _OBSERVED)

    def records(self) -> list:
        log = self.core.with_name(_OBSERVED)
        return read_observations(log) if log.exists() else []

    def cores_started(self) -> int:
        records = self.records()
        return sum(record["seq"] == records[0]["seq"] for record in records)

    async def outcomes(self, entry: str, selection: RunRequest):
        """The events and the result of one run through `entry`."""
        client = Client()
        if entry == "run":
            return None, await client.run(selection)
        if entry == "session":
            session = Session(selection, None)
            return [event async for event in session.events()], await session.wait()
        async with client.start(selection) as session:
            return [event async for event in session.events()], await session.wait()

    async def test_a_refusal_raises_its_class_or_fails_the_run(self):
        for entry in ("session", "start", "run"):
            for raise_as, raised in (("setting", RunSettingError), ("session", SessionError)):
                with self.subTest(entry=entry, raise_as=raise_as):
                    self.script(_LINE, checked(refusal=refusal(raise_as)), _EOF)
                    with self.assertRaises(raised) as caught:
                        await self.outcomes(entry, request())
                    self.assertIs(type(caught.exception), raised)
                    self.assertEqual(getattr(caught.exception, "failure", caught.exception).message, "Synthetic refusal.")
            with self.subTest(entry=entry, raise_as="result"):
                self.script(_LINE, checked(refusal=refusal()), _EOF)
                events, result = await self.outcomes(entry, request())
                self.assertEqual((result.status, result.error.code, result.error.message),
                                 ("failed", "invalid_request", "Synthetic refusal."))
                if events is not None:
                    self.assertEqual([event.kind for event in events], ["finished"])

    async def test_a_caller_cancelled_while_the_core_checks_gets_no_handle(self):
        for times in (1, 2):
            with self.subTest(times=times):
                self.script(_LINE, {"touch": "asked"}, _EOF, checked())
                asked = self.core.with_name("asked")
                asked.unlink(missing_ok=True)

                async def start():
                    async with Client().start(request()):
                        self.fail("a cancelled caller got a handle")

                task = asyncio.create_task(start())
                while not asked.exists():
                    await asyncio.sleep(0.01)
                for _ in range(times):
                    task.cancel()
                    await asyncio.sleep(0)
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, BOUND)

    async def test_a_direct_session_asks_one_core_and_reports_what_went_wrong(self):
        rows = {
            "silent": ([_LINE, {"sleep_ms": 20000}], 5, ("timed_out", "timeout")),
            "chatty": ([_LINE, checked(), checked(), _EOF], 30, ("failed", "core_error")),
            "dying": ([_LINE], 30, ("failed", "core_error")),
            "no answer before the end": ([_LINE, {"close_stdout": True}, _EOF], 30, ("failed", "core_error")),
        }
        for name, (steps, deadline, expected) in rows.items():
            with self.subTest(name):
                self.script(*steps)
                self.core.with_name(_OBSERVED).unlink(missing_ok=True)
                began = time.monotonic()
                session = Session(request(deadline_seconds=deadline), None)
                self.assertLess(time.monotonic() - began, BOUND)
                result = await asyncio.wait_for(session.wait(), BOUND)
                self.assertEqual((result.status, result.error.code), expected, result.error)
                self.assertEqual([event.kind async for event in session.events()], ["finished"])
                await session.cancel()
                self.assertEqual(self.cores_started(), 1)

    async def test_a_missing_core_fails_a_direct_session(self):
        result = await Session(request(), None).wait()
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))

    async def test_a_refused_run_starts_no_cli_from_any_thread(self):
        confine = patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.real)})
        confine.start()
        self.addCleanup(confine.stop)
        executables = {"codex": install_fake(self.root, "codex", {"run": {"steps": []}})}
        selection = request(session="persistent", reports={})

        def direct():
            async def build():
                Session(selection, executables["codex"])
            asyncio.run(build())

        for name, call in (("in the running loop", lambda: Session(selection, executables["codex"])),
                           ("start", lambda: Client(executables=executables).run(selection))):
            with self.subTest(name), self.assertRaises(RunSettingError):
                outcome = call()
                await outcome
        with self.subTest("another thread"), self.assertRaises(RunSettingError):
            await asyncio.to_thread(direct)
        self.assertEqual(observations(self.root, "codex"), [], "a provider was launched")


if __name__ == "__main__":
    unittest.main()
