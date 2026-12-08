"""Loop shutdown through the public API: `asyncio.run` ends while a core still runs.

fake-core is the deployment's core. When `asyncio.run` cancels the tasks it
leaves behind, the SDK cancels the operation and stays the owner of the core
until it exits, and a session nobody awaited still publishes its result, so
a later loop can read it. A core that outlives the watchdog is killed and
awaited (Windows), or left to its own process owner, which reaps it after
the loop closed and never calls back into that loop (POSIX, and a Windows
core the OS refused to kill).
"""

import asyncio
import gc
import logging
import os
import tempfile
import threading
import time
import unittest
import uuid
import warnings
import weakref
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

    def expire(self, answer: str):
        """`asyncio.run` until the watchdog gave up a core that answered and stays alive.

        Returns a weak reference to the transport, the result, the core's
        process owner, whether the exit and the closed pipes were seen when
        the lifecycle ended, and the loop's thread-safe calls made after it
        closed.
        """
        run_id = uuid.uuid4().hex
        result = {**READY, "text": answer}
        self.install(
            run_id,
            [
                HELLO,
                {"read_stdin": {"lines": 1}},
                {"emit": {"type": "finished", "result": result}},
                {"wait_for_file": "release", "timeout_ms": 30000},
            ],
        )
        operation = _core.RunOperation(run_id, self.request, self.executable)

        late_calls = []

        async def main():
            loop = asyncio.get_running_loop()
            call = loop.call_soon_threadsafe

            def recorded(*args, **kwargs):
                if loop.is_closed():
                    late_calls.append(args)
                return call(*args, **kwargs)

            loop.call_soon_threadsafe = recorded
            transport = _core.CoreTransport(self.core, operation, lambda value: None, watchdog_seconds=1)
            finished = await transport.result()
            for _ in range(int(READY_BOUND / 0.01)):  # the lifecycle ends at expiry or exit
                if transport._task.done():
                    break
                await asyncio.sleep(0.01)
            confirmed = transport._exited.done() and transport._cleaned.done()
            return weakref.ref(transport), finished.result, transport._process, confirmed

        self.addCleanup((self.root / "release").touch)
        return (*self.run_to_shutdown(main), late_calls)

    def assert_left_to_its_owner(self, transport, process, late_calls) -> None:
        """The loop closed with the core alive; its owner reaps it once released.

        Nothing calls back into the closed loop, nothing logs, no handle is
        left open, and the operation's state is gone while the core runs.
        """
        gc.collect()
        self.assertIsNone(transport(), "the core kept the transport and its result alive")
        self.assertIsNone(process.returncode, "the SDK ended the core")
        self.assertTrue(all(_closed(process.pipe(fd)) for fd in (0, 1, 2)), "a pipe stayed open")
        with warnings.catch_warnings(record=True) as caught, self.assertNoLogs(level=logging.DEBUG):
            warnings.simplefilter("always", ResourceWarning)
            (self.root / "release").touch()
            self.assert_reaped(process)
            gc.collect()
        self.assertEqual([str(warning.message) for warning in caught], [])
        self.assertEqual(late_calls, [], "a callback targeted the closed loop")

    @unittest.skipIf(os.name == "nt", "Windows kills the core at expiry")
    def test_shutdown_after_expiry_leaves_a_live_core_to_its_owner_and_drops_the_operation(self):
        transport, result, process, confirmed, late_calls = self.expire("x" * 1_000_000)
        self.assertEqual(len(result.text), 1_000_000)
        self.assertFalse(confirmed)
        del result
        self.assert_left_to_its_owner(transport, process, late_calls)
        events = [entry["event"] for entry in read_observations(self.root / OBSERVATIONS)]
        self.assertIn("exit", events, "the core did not end on its own")

    def test_shutdown_after_a_refused_kill_at_expiry_leaves_the_core_to_its_owner(self):
        # Windows kills at expiry; when the OS refuses, the core must still be
        # reaped after the loop closed, with every handle closed.
        with (
            patch.object(_core, "_KILL_AT_EXPIRY", True),
            patch.object(_core._CoreProcess, "kill", side_effect=PermissionError("refused")),
        ):
            transport, result, process, confirmed, late_calls = self.expire("Ready.")
        self.assertEqual(result.status, "succeeded")
        self.assertFalse(confirmed, "the core exited although the kill was refused")
        del result
        self.assert_left_to_its_owner(transport, process, late_calls)

    def test_shutdown_after_a_kill_at_expiry_waits_for_the_exit_and_the_pipes(self):
        kill = _core._CoreProcess.kill

        def slow_kill(process):
            # The exit is reported well after the kill, as a busy host may.
            asyncio.get_running_loop().call_later(0.3, kill, process)

        with (
            patch.object(_core, "_KILL_AT_EXPIRY", True),
            patch.object(_core._CoreProcess, "kill", slow_kill),
        ):
            transport, result, process, confirmed, late_calls = self.expire("Ready.")
        self.assertEqual(result.status, "succeeded")
        self.assertTrue(confirmed, "the lifecycle ended before the kill was confirmed")
        events = [entry["event"] for entry in read_observations(self.root / OBSERVATIONS)]
        self.assertNotIn("exit", events, "the core was not killed")
        self.assert_reaped(process)
        self.assertEqual(late_calls, [])

    def assert_reaped(self, process) -> None:
        """The core's owner recorded its exit and let go; on POSIX the PID is gone, not a zombie."""
        give_up = time.monotonic() + READY_BOUND
        owner = f"agent-subprocess-core-{process.pid}"
        while process.returncode is None or any(thread.name == owner for thread in threading.enumerate()):
            self.assertLess(time.monotonic(), give_up, "the core was never reaped")
            time.sleep(0.01)
        if os.name != "nt":
            with self.assertRaises(ProcessLookupError, msg="the core was left unreaped"):
                os.kill(process.pid, 0)

    def assert_published(self, session: Session, code: str) -> None:
        """A fresh loop reads the full stream and the result the closed loop published."""

        async def read():
            return [event async for event in session.events()], await session.wait()

        events, result = asyncio.run(asyncio.wait_for(read(), READY_BOUND))
        self.assertEqual((result.status, result.error.code), (code, code))
        self.assertEqual(events[-1].kind, "finished")
        self.assertIs(events[-1].result, result)


def _closed(pipe) -> bool:
    """A file object, or on Windows an asyncio `PipeHandle`, was closed."""
    return pipe.handle is None if hasattr(pipe, "handle") else pipe.closed


if __name__ == "__main__":
    unittest.main()
