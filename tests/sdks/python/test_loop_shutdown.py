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
import contextlib
import errno
import gc
import logging
import os
import select
import signal
import sys
import threading
import time
import types
import unittest
import uuid
import warnings
import weakref
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core
from _scenarios import install_sidecar, read_observations, workspace_directory, allowing
from agent_subprocess import Client, Prompt, RunRequest, Session, _client
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import (
    core_transport as _core_transport,
    deciding as _deciding,
    decision as _decision,
    exit_watch as _exit_watch,
    locate as _locate,
    core_process as _process,
    spawn as _spawn,
)
from agent_subprocess._codec.check import Checked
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
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.core = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        override = patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.core)})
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

    def install(self, run_id: str, steps: list[dict], *, asked: bool = True) -> None:
        """The core's scenario; the transport starts it only once the loop runs.
        A run's core is `asked` first; an operation built by hand here asks nothing."""
        if asked:
            steps = allowing({"steps": steps}, run_id)["steps"]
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
        # `start` returns after the core allowed the run, so the scenario names the run first.
        run_id = uuid.uuid4()
        self.install(
            run_id.hex,
            [
                HELLO,
                {"read_stdin": {"lines": 1}},
                {"emit": {"type": "finished", "result": READY}},
                {"sleep_ms": 500},
            ],
        )

        async def main():
            with patch.object(_client.uuid, "uuid4", return_value=run_id):
                # The core stays alive after `finished`, so `asyncio.run`
                # cancels a lifecycle that still waits for the exit.
                async with Client().start(self.request) as session:
                    return await session.wait()

        result = self.run_to_shutdown(main)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
        self.assert_core_ended_on_its_own()

    def test_shutdown_cancels_a_running_session_nobody_awaited_and_publishes_its_result(self):
        async def main():
            # A direct `Session` asks a core of its own before the scenario can name its run.
            with patch.object(_client, "check_now", return_value=Checked(None, False)):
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
            # A direct `Session` asks a core of its own before the scenario can name its run.
            with patch.object(_client, "check_now", return_value=Checked(None, False)):
                session = Session(self.request, self.executable)
            self.install(session.run_id, [HELLO, {"read_stdin": {}}])
            return session

        prepare = _process._CoreProcess._prepare_and_spawn
        held = []

        def until_cancelled(process):
            # The owner thread may otherwise commit the start before the loop cancels it.
            held.append(process._changed.wait(READY_BOUND))
            return prepare(process)

        with (
            patch.object(_process._CoreProcess, "_prepare_and_spawn", until_cancelled),
            patch.object(_process, "_spawn_core", wraps=_spawn._spawn_core) as spawn,
        ):
            session = self.run_to_shutdown(main)
        self.assertEqual(held, [True], "the loop never stopped the start")
        spawn.assert_not_called()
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
            asked=False,
        )
        operation = _requests.RunOperation(run_id, self.request, self.executable, tags_fit=None)

        late_calls = []

        async def main():
            loop = asyncio.get_running_loop()
            call = loop.call_soon_threadsafe

            def recorded(*args, **kwargs):
                if loop.is_closed():
                    late_calls.append(args)
                return call(*args, **kwargs)

            loop.call_soon_threadsafe = recorded
            transport = _core_transport.CoreTransport(self.core, operation, lambda value: None, watchdog_seconds=1)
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
        with warnings.catch_warnings(record=True) as caught, self.assertNoLogs(level=logging.DEBUG):
            warnings.simplefilter("always", ResourceWarning)
            self.assert_collected(transport)
            self.assertIsNone(process.returncode, "the SDK ended the core")
            self.assertTrue(all(_closed(process.pipe(fd)) for fd in (0, 1, 2)), "a pipe stayed open")
            (self.root / "release").touch()
            self.assert_reaped(process)
            gc.collect()
        self.assertEqual(process.returncode, 0, "the core timed out before it was released")
        self.assertEqual([str(warning.message) for warning in caught], [])
        self.assertEqual(late_calls, [], "a callback targeted the closed loop")

    def assert_collected(self, transport) -> None:
        """Nothing keeps the transport once the core's owner thread let go of it.

        That thread holds it for a moment after the loop closed: while it
        queues `_kill_failed`, and at each look for a closed loop, when it
        releases the lifecycle. The caller checks the core's exit status, so a
        transport freed only because the core timed out still fails.
        """
        give_up = time.monotonic() + READY_BOUND
        while True:
            gc.collect()
            if transport() is None:
                return
            self.assertLess(time.monotonic(), give_up, "the core kept the transport and its result alive")
            time.sleep(0.01)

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
            patch.object(_deciding, "_KILL_AT_EXPIRY", True),
            patch.object(_process._CoreProcess, "kill", side_effect=PermissionError("refused")),
        ):
            transport, result, process, confirmed, late_calls = self.expire("Ready.")
        self.assertEqual(result.status, "succeeded", result.error)
        self.assertFalse(confirmed, "the core exited although the kill was refused")
        del result
        self.assert_left_to_its_owner(transport, process, late_calls)

    def test_shutdown_after_a_kill_at_expiry_waits_for_the_exit_and_the_pipes(self):
        kill = _process._CoreProcess.kill

        def slow_kill(process):
            # The exit is reported well after the kill, as a busy host may.
            time.sleep(0.3)
            kill(process)

        with (
            patch.object(_deciding, "_KILL_AT_EXPIRY", True),
            patch.object(_process._CoreProcess, "kill", slow_kill),
        ):
            transport, result, process, confirmed, late_calls = self.expire("Ready.")
        self.assertEqual(result.status, "succeeded", result.error)
        self.assertTrue(confirmed, "the lifecycle ended before the kill was confirmed")
        events = [entry["event"] for entry in read_observations(self.root / OBSERVATIONS)]
        self.assertNotIn("exit", events, "the core was not killed")
        self.assert_reaped(process)
        self.assertEqual(late_calls, [])

    def start_then_close_the_loop(self, steps: list[dict], before_close=lambda transport: None):
        """Start an operation on a loop the caller then closes with it still active.

        Returns the core's process owner and the lifecycle task.
        """
        run_id = uuid.uuid4().hex
        self.install(run_id, steps, asked=False)
        operation = _requests.RunOperation(run_id, self.request, self.executable, tags_fit=None)
        loop = asyncio.new_event_loop()

        async def start():
            transport = _core_transport.CoreTransport(self.core, operation, lambda value: None)
            await self.ready()
            return transport

        transport = loop.run_until_complete(start())
        process, task = transport._process, transport._task
        before_close(transport)
        loop.close()
        return transport, process, task

    def assert_released_by_the_owner(self, process, task) -> None:
        """Once the loop closed, the owner closed every pipe end and let the lifecycle go."""
        give_up = time.monotonic() + READY_BOUND
        while not (all(_closed(process.pipe(fd)) for fd in (0, 1, 2)) and task not in _process._LIVE):
            self.assertLess(time.monotonic(), give_up, "the closed loop kept the pipes or the lifecycle")
            time.sleep(0.01)

    def test_a_loop_closed_under_a_live_core_leaves_the_cleanup_to_its_owner(self):
        # The core runs until stdin ends, which only the owner can close now.
        steps = [HELLO, {"read_stdin": {"lines": 1}}, {"touch": "ready"}, {"read_stdin": {}}]
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", ResourceWarning)  # the abandoned loop's own objects
            _, process, task = self.start_then_close_the_loop(steps)
            self.assert_released_by_the_owner(process, task)
            self.assert_reaped(process)
            del task
            gc.collect()  # the abandoned loop's transports and task warn here, not in a later test
        events = [entry["event"] for entry in read_observations(self.root / OBSERVATIONS)]
        self.assertIn("exit", events, "the core never saw stdin end")

    def test_an_exit_report_queued_in_a_loop_closed_before_it_ran_leaves_the_cleanup_to_its_owner(self):
        steps = [HELLO, {"read_stdin": {"lines": 1}}, {"touch": "ready"}, {"wait_for_file": "release", "timeout_ms": 20000}]

        def exit_while_the_loop_stands_still(transport):
            # The owner reaps the core and queues its report; nothing runs the loop.
            (self.root / "release").touch()
            process = transport._process
            give_up = time.monotonic() + READY_BOUND
            while process.returncode is None:
                self.assertLess(time.monotonic(), give_up, "the core was never reaped")
                time.sleep(0.01)
            time.sleep(0.2)

        with warnings.catch_warnings():
            warnings.simplefilter("ignore", ResourceWarning)
            transport, process, task = self.start_then_close_the_loop(steps, exit_while_the_loop_stands_still)
            self.assertIsNone(transport._facts.exited_at, "the queued report ran")
            self.assert_released_by_the_owner(process, task)
            self.assert_reaped(process)
            del transport, task
            gc.collect()

    def test_a_loop_closed_after_the_exit_report_ran_leaves_the_open_pipes_to_their_owner(self):
        steps = [HELLO, {"read_stdin": {"lines": 1}}, {"touch": "ready"}, {"wait_for_file": "release", "timeout_ms": 20000}]

        def report_the_exit_with_reading_paused(transport):
            # The loop takes the exit report but never sees stdout or stderr end.
            transport._pipes[1].pause_reading()
            transport._pipes[2].pause_reading()
            (self.root / "release").touch()
            transport._loop.run_until_complete(asyncio.wait_for(asyncio.shield(transport._exited), READY_BOUND))

        with warnings.catch_warnings():
            warnings.simplefilter("ignore", ResourceWarning)
            transport, process, task = self.start_then_close_the_loop(steps, report_the_exit_with_reading_paused)
            self.assertIsNotNone(transport._facts.exited_at, "the exit report never ran")
            self.assert_released_by_the_owner(process, task)
            self.assert_reaped(process)
            del transport, task
            gc.collect()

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


@unittest.skipIf(os.name == "nt", "the exit wait without reaping is POSIX only")
class CoreProcessTest(unittest.TestCase):
    """The core's owner reaps it exactly once, whatever wait the host offers.

    macOS Python before 3.13 has no `waitid` and Linux has pidfds; the owner
    waits for the exit without reaping through whichever exists and reaps
    only under its lock, so the status is the core's own, no zombie is left
    and the exit is reported once. It also owns cleanup for a loop the
    caller closed under it.
    """

    # How the exit watch fails; the owner must then poll under its lock.
    VARIANTS = {
        "native": lambda: contextlib.nullcontext(),
        "watch setup fails": lambda: _failing_watch_setup(),
        "watch fails while waiting": lambda: patch.object(
            _exit_watch._ExitWatch, "wait", side_effect=OSError(errno.EBADF, "watch lost")
        ),
        "watch fails while waiting and closing": lambda: _failing_watch(),
    }

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def script(self, body: str) -> Path:
        path = self.root / "core"
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)
        return path

    def transport(self, core: Path, report=lambda *args, **kwargs: None):
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=READY_BOUND)
        operation = _requests.RunOperation("run-owner", request, tags_fit=None)
        return _core_transport.CoreTransport(core, operation, lambda _: None, trace=types.SimpleNamespace(record=report))

    def run_owned(self, core: Path, kill: bool):
        """Start `core` under its owner on a loop and wait for the exit report."""
        exits = []

        async def main():
            spawned = asyncio.Event()

            def report(event, **details):
                if event == "spawn":
                    spawned.set()
                elif event == "exit":
                    exits.append(details["code"])

            transport = self.transport(core, report)
            await asyncio.wait_for(spawned.wait(), READY_BOUND)
            if kill:
                transport._kill("test")
            await asyncio.wait_for(transport.closed(), READY_BOUND)
            return transport._process

        process = asyncio.run(main())
        process._thread.join(READY_BOUND)
        self.assertFalse(process._thread.is_alive())
        return process, exits

    def check_every_wait(self, body: str, expected: int, kill: bool = False) -> None:
        for variant, removed in self.VARIANTS.items():
            with self.subTest(wait=variant), removed():
                process, exits = self.run_owned(self.script(body), kill)
                self.assertEqual(exits, [expected], "the exit was not reported once with the core's status")
                with self.assertRaises(ChildProcessError, msg="the core was left unreaped"):
                    os.waitpid(process.pid, os.WNOHANG)
                self.assertIsNone(process._popen, "the Popen outlived the reaping")

    def test_an_exiting_core_is_reaped_once_with_its_status(self):
        self.check_every_wait("exit 3", 3)

    def test_a_killed_core_is_reaped_once_with_its_signal(self):
        self.check_every_wait("exec sleep 30", -signal.SIGKILL, kill=True)

    def test_a_core_exiting_before_its_owner_is_published_is_reaped_once(self):
        spawn = _spawn._spawn_core

        def slow_spawn(core):
            launched = spawn(core)
            time.sleep(0.3)  # the core exits before the constructor finishes
            return launched

        with patch.object(_process, "_spawn_core", slow_spawn):
            _, exits = self.run_owned(self.script("exit 4"), kill=False)
        self.assertEqual(exits, [4])

    def test_a_poll_error_on_the_pidfd_is_no_exit(self):
        for flag in (select.POLLNVAL, select.POLLERR):
            with self.subTest(flag=flag):
                watch = _exit_watch._ExitWatch()
                watch._poll = types.SimpleNamespace(poll=lambda timeout, flag=flag: [(7, flag)])
                with self.assertRaises(OSError):
                    watch.wait(0.01)
                self.assertFalse(watch._exited)

    def test_a_loop_closed_after_every_pipe_closed_still_releases_the_operation(self):
        loop = asyncio.new_event_loop()
        allow_exit = threading.Event()
        await_exit = _process._CoreProcess._await_exit

        def held_exit(owner, **options):
            if not allow_exit.wait(READY_BOUND):
                raise AssertionError("the loop did not close")
            await_exit(owner, **options)

        async def main():
            spawned = asyncio.Event()

            def record(event, **details):
                if event == "spawn":
                    spawned.set()

            transport = self.transport(self.script("exec sleep 30"), record)
            await asyncio.wait_for(spawned.wait(), READY_BOUND)
            for fd in range(3):
                transport._close_pipe(fd)
            while transport._open_pipes:
                await asyncio.sleep(0)
            transport._kill("test")
            return transport

        with patch.object(_process._CoreProcess, "_await_exit", held_exit):
            try:
                transport = loop.run_until_complete(asyncio.wait_for(main(), READY_BOUND))
            finally:
                loop.close()
                allow_exit.set()
            process = transport._process
            process._thread.join(READY_BOUND)
        self.assertFalse(process._thread.is_alive())
        self.assertNotIn(transport._task, _process._LIVE)
        self.assertIsNone(transport._facts.exited_at)
        self.assertEqual(process.returncode, -signal.SIGKILL)
        transport._task._log_destroy_pending = False

    def test_an_owner_that_cannot_start_spawns_no_core(self):
        async def main():
            transport = self.transport(self.script("exit 0"))
            error = (await asyncio.wait_for(transport.result(), READY_BOUND)).result.error
            await asyncio.wait_for(transport.closed(), READY_BOUND)
            self.assertEqual((error.code, error.message), ("core_error", _decision._INTERNAL))

        with (
            patch.object(_process, "_spawn_core") as spawn,
            patch.object(threading.Thread, "start", side_effect=RuntimeError("can't start new thread")),
            self.assertLogs("agent_subprocess", "ERROR"),
        ):
            asyncio.run(main())
        spawn.assert_not_called()


@unittest.skipUnless(os.name == "nt", "overlapped pipes are a Windows launch")
class OverlappedSpawnTest(unittest.TestCase):
    """A Windows launch that fails part way leaves no pipe handle open."""

    def test_a_pipe_or_launch_failing_part_way_closes_every_handle_made_before_it(self):
        import _winapi
        import msvcrt
        from asyncio import windows_utils

        pipe, pipe_handle, close_handle, open_handle, close_fd = (
            windows_utils.pipe, windows_utils.PipeHandle, _winapi.CloseHandle, msvcrt.open_osfhandle, os.close
        )
        for failing in ("second pipe", "third pipe", "launch"):
            with self.subTest(failing=failing):
                made: list[int] = []
                closed: set[int] = set()
                wrapped: dict[int, windows_utils.PipeHandle] = {}
                descriptor_of: dict[int, int] = {}
                closed_descriptors: set[int] = set()

                def counted(*args, **kwargs):
                    if failing.endswith("pipe") and len(made) == (2 if failing == "second pipe" else 4):
                        raise OSError(f"no {failing}")
                    pair = pipe(*args, **kwargs)
                    made.extend(pair)
                    return pair

                def closing(handle):
                    close_handle(handle)
                    closed.add(handle)

                def wrapping(handle):
                    wrapped[handle] = pipe_handle(handle)
                    return wrapped[handle]

                def adopting(handle, flags):
                    descriptor_of[handle] = open_handle(handle, flags)
                    return descriptor_of[handle]

                def closing_descriptor(descriptor):
                    close_fd(descriptor)
                    closed_descriptors.add(descriptor)

                argv = [str(self.missing())] if failing == "launch" else [sys.executable, "-c", "pass"]
                with (
                    patch.object(windows_utils, "pipe", counted),
                    patch.object(windows_utils, "PipeHandle", wrapping),
                    patch.object(_winapi, "CloseHandle", closing),
                    patch.object(msvcrt, "open_osfhandle", adopting),
                    patch.object(os, "close", closing_descriptor),
                ):
                    with self.assertRaises(OSError):
                        _spawn._spawn_overlapped(argv)
                self.assertTrue(made, "no pipe was made before the failure")
                # PipeHandle.close uses the CloseHandle bound at import time.
                closed.update(handle for handle, wrapper in wrapped.items() if wrapper.handle is None)
                leaked = [
                    handle
                    for handle in made
                    if handle not in closed and descriptor_of.get(handle) not in closed_descriptors
                ]
                self.assertEqual(leaked, [], "a handle made before the failure stayed open")

    def missing(self) -> Path:
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        return Path(temporary.name) / "missing-core.exe"


def _failing_watch_setup():
    """No pidfd, and a kqueue that cannot be had (EMFILE); asyncio keeps its own."""

    def kqueue():
        raise OSError(errno.EMFILE, "too many open files")

    stack = contextlib.ExitStack()
    stack.enter_context(_removed((os, "pidfd_open")))
    stack.enter_context(patch.object(_exit_watch, "select", types.SimpleNamespace(kqueue=kqueue)))
    return stack


def _failing_watch():
    """A watch that fails while waiting and again while being closed."""
    stack = contextlib.ExitStack()
    stack.enter_context(patch.object(_exit_watch._ExitWatch, "wait", side_effect=OSError(errno.EBADF, "watch lost")))
    stack.enter_context(patch.object(_exit_watch._ExitWatch, "close", side_effect=OSError(errno.EBADF, "already closed")))
    return stack


@contextlib.contextmanager
def _removed(*places):
    """Each (object, attribute) removed while the block runs, as on a host without it."""
    saved = [(owner, name, getattr(owner, name)) for owner, name in places if hasattr(owner, name)]
    for owner, name, _ in saved:
        delattr(owner, name)
    try:
        yield
    finally:
        for owner, name, value in saved:
            setattr(owner, name, value)


def _closed(pipe) -> bool:
    """A file object, or on Windows an asyncio `PipeHandle`, was closed."""
    return pipe.handle is None if hasattr(pipe, "handle") else pipe.closed


if __name__ == "__main__":
    unittest.main()
