"""Loop shutdown through the public API: `asyncio.run` ends while a core still runs.

fake-core is the deployment's core. When `asyncio.run` cancels the tasks it
leaves behind, the SDK cancels the operation and stays the owner of the core
until it exits, and a session nobody awaited still publishes its result, so
a later loop can read it.
"""

import asyncio
import gc
import logging
import os
import tempfile
import unittest
import warnings
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core
from _scenarios import install_sidecar, read_observations
from agent_subprocess import Client, Prompt, RunRequest, Session, _core
from test_sdk_conformance import HELLO, READY, with_run_id

OBSERVATIONS = "core.observations.jsonl"
CANCELLED = {
    **READY,
    "status": "cancelled",
    "text": None,
    "error": {"code": "cancelled", "message": "The run was cancelled."},
}
READY_BOUND = 20.0


class _PidLog(logging.Handler):
    """Collects the core PID the transport logs at the handshake."""

    def __init__(self):
        super().__init__(logging.DEBUG)
        self.pids: list[int] = []

    def emit(self, record: logging.LogRecord) -> None:
        if hasattr(record, "core_pid"):
            self.pids.append(record.core_pid)


class LoopShutdownTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.core = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        override = patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(self.core)})
        override.start()
        self.addCleanup(override.stop)
        self.request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=20)
        self.executable = str(self.root / "missing-codex")
        self.log = _PidLog()
        logger = logging.getLogger("agent_subprocess")
        logger.addHandler(self.log)
        self.addCleanup(logger.setLevel, logger.level)
        logger.setLevel(logging.DEBUG)
        self.addCleanup(logger.removeHandler, self.log)

    def install(self, run_id: str, steps: list[dict]) -> None:
        """The core's scenario; the transport starts it only once the loop runs."""
        scenario = {"stdin": "on_demand", "steps": with_run_id(steps, run_id)}
        install_sidecar(fake_core(), self.core, scenario, OBSERVATIONS)

    async def ready(self) -> None:
        for _ in range(int(READY_BOUND / 0.01)):
            if (self.root / "ready").exists():
                return
            await asyncio.sleep(0.01)
        self.fail("the core never got the request")

    def run_to_shutdown(self, main):
        """`asyncio.run(main())`, failing on any warning about an unclosed resource."""
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", ResourceWarning)
            value = asyncio.run(main())
            gc.collect()
        unclosed = [str(warning.message) for warning in caught if warning.category is ResourceWarning]
        self.assertEqual(unclosed, [], "the loop closed with a live core handle")
        return value

    def assert_core_ended_on_its_own(self) -> None:
        """The core recorded its own clean exit and nothing is left to reap."""
        events = [entry["event"] for entry in read_observations(self.root / OBSERVATIONS)]
        self.assertIn("exit", events, "the core was killed or never ended")
        self.assertEqual(len(self.log.pids), 1)
        if os.name != "nt":
            with self.assertRaises(ChildProcessError, msg="the core was left unreaped"):
                os.waitpid(self.log.pids[0], os.WNOHANG)

    def test_shutdown_right_after_a_result_waits_for_the_core_to_exit(self):
        async def main():
            async with Client().start(self.request) as session:
                # The core stays alive after `finished`, so `asyncio.run`
                # cancels a lifecycle that still waits for the exit.
                self.install(
                    session.run_id,
                    [
                        HELLO,
                        {"read_stdin": {"lines": 1}},
                        {"emit": {"type": "finished", "result": READY}},
                        {"sleep_ms": 500},
                    ],
                )
                return await session.wait()

        result = self.run_to_shutdown(main)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
        self.assert_core_ended_on_its_own()

    def test_shutdown_cancels_a_running_session_nobody_awaited_and_publishes_its_result(self):
        async def main():
            session = Session(self.request, self.executable)
            self.install(
                session.run_id,
                [
                    HELLO,
                    {"read_stdin": {"lines": 1}},
                    {"touch": "ready"},
                    {"read_stdin": {"lines": 1}},  # the cancel frame shutdown sends
                    {"emit": {"type": "finished", "result": CANCELLED}},
                ],
            )
            await self.ready()
            return session

        session = self.run_to_shutdown(main)
        self.assert_published(session, "cancelled")
        self.assert_core_ended_on_its_own()

    def test_shutdown_before_the_core_started_publishes_a_cancelled_result(self):
        async def main():
            session = Session(self.request, self.executable)
            self.install(session.run_id, [HELLO, {"read_stdin": {}}])
            return session

        session = self.run_to_shutdown(main)
        self.assert_published(session, "cancelled")
        self.assertFalse((self.root / OBSERVATIONS).exists(), "a core was started")

    def assert_published(self, session: Session, code: str) -> None:
        """A fresh loop reads the full stream and the result the closed loop published."""

        async def read():
            return [event async for event in session.events()], await session.wait()

        events, result = asyncio.run(asyncio.wait_for(read(), READY_BOUND))
        self.assertEqual((result.status, result.error.code), (code, code))
        self.assertEqual(events[-1].kind, "finished")
        self.assertIs(events[-1].result, result)


if __name__ == "__main__":
    unittest.main()
