"""Startup ownership through public and transport entry points and gated fakes."""

import asyncio
import math
import os
import signal
import subprocess
import sys
import threading
import time
import unittest
from contextlib import contextmanager
from contextvars import ContextVar
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _windows_console import run_consoleless_worker

from agent_subprocess import Client, Prompt, RunRequest, Session
from agent_subprocess._codec import outbound as _outbound
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import (
    core_transport as _core_transport,
    decision as _decision,
    locate as _locate,
    core_process as _process,
    spawn as _spawn,
)

BOUND = 10
BUDGET = 180
CORE = Path(sys.executable)
KILLED = 1 if os.name == "nt" else -signal.SIGKILL


class Clock:
    """Advance loop timers only after the relevant gate was reached."""

    def __init__(self, loop):
        self.real_time = loop.time
        now = self.real_time()
        self._anchor = (now, now)

    def time(self):
        instant, reference = self._anchor
        return instant + (self.real_time() - reference)

    def advance_to(self, instant):
        # A coarse timer may not tick between advancing and evaluating. In
        # that case the clock must return the target instant exactly.
        self._anchor = (instant, self.real_time())


class ClockTest(unittest.TestCase):
    def test_advancing_reaches_the_deadline_without_a_real_tick(self):
        deadline = math.nextafter(180, math.inf)
        clock = Clock(SimpleNamespace(time=lambda: 1 + math.ulp(deadline) / 2))
        clock.advance_to(deadline)
        self.assertEqual(clock.time(), deadline)


class WindowsCoreConsoleTest(unittest.TestCase):
    def test_creation_flags_inherit_an_existing_console_or_detach(self):
        new_group = 0x00000200
        detached = 0x00000008
        self.assertEqual(_spawn._windows_creation_flags(True, new_group, detached), new_group)
        self.assertEqual(_spawn._windows_creation_flags(False, new_group, detached), new_group | detached)

    @unittest.skipUnless(os.name == "nt", "Windows console creation flags require Windows")
    def test_core_spawn_from_consoleless_caller_has_no_console(self):
        # Launch the base interpreter directly. The Windows venv executable
        # can launch a second process with a console of its own.
        script = """
from pathlib import Path
import sys
from unittest.mock import patch

from agent_subprocess._transport import spawn as _spawn

assert not _spawn._windows_has_console(), "caller unexpectedly has a console"
spawn = _spawn._spawn_overlapped
probe = (
    "import ctypes, sys; "
    "pid = ctypes.c_uint32(); "
    "sys.exit(1 if ctypes.windll.kernel32.GetConsoleProcessList(ctypes.byref(pid), 1) else 0)"
)
with patch.object(_spawn, "_spawn_overlapped",
                  side_effect=lambda argv, **options: spawn([*argv, "-c", probe], **options)):
    core, pipes = _spawn._spawn_core(Path(sys._base_executable))
try:
    assert core.wait(10) == 0, "core started attached to a console"
finally:
    if core.poll() is None:
        core.kill()
        core.wait(10)
    for pipe in pipes:
        pipe.close()
"""
        worker = run_consoleless_worker(script, timeout=2 * BOUND)
        self.assertEqual(worker.returncode, 0, worker.stderr.decode(errors="replace"))


def request(cwd=CORE.parent, prompt="Synthetic.", **fields):
    return RunRequest("codex", cwd, Prompt.text(prompt), **{"deadline_seconds": BUDGET, **fields})


def start(run=None, trace=None):
    return _core_transport.CoreTransport(CORE, run or _requests.RunOperation("run-startup", request(), tags_fit=None), lambda _: None, trace=trace)


async def result(transport):
    return (await asyncio.wait_for(transport.result(), BOUND)).result


class PipeFault:
    """Inject a close failure while exposing the underlying handle state."""

    def __init__(self, fixture, pipe, failure):
        self.fixture, self.pipe, self.failure = fixture, pipe, failure
        self.attempts = []

    def __getattr__(self, name):
        return getattr(self.pipe, name)

    def close(self):
        self.attempts.append(self.fixture.owner.returncode)
        if self.failure == "permanent" or self.failure == "before" and len(self.attempts) == 1:
            raise OSError("injected before close")
        self.pipe.close()
        if self.failure == "after":
            raise OSError("injected after close")


class Child:
    """Hold Popen entry and use the platform's real handles for a synthetic core."""

    def __init__(self, loop, close_failure=None):
        self.loop = loop
        self.loop_thread = threading.current_thread()
        self.entered, self.stopping = asyncio.Event(), asyncio.Event()
        self.release = threading.Event()
        self.spawn_thread = None
        self.owner = self.child = self.fault = None
        self.pipes = ()
        self.arm = None
        self.close_failure = close_failure

    def record(self, event, **details):
        if event == "armed":
            self.arm = details["at"]
            self.stopping.set()

    @contextmanager
    def gated(self, script="import time; time.sleep(120)"):
        spawn, popen = _spawn._spawn_core, subprocess.Popen

        def held(core):
            self.spawn_thread = threading.current_thread()
            self.loop.call_soon_threadsafe(self.entered.set)
            if self.spawn_thread is self.loop_thread:
                raise AssertionError("spawn ran on the loop")
            if not self.release.wait(BOUND):
                raise AssertionError("the test did not release spawn")
            self.child, self.pipes = spawn(core)
            if self.close_failure is None:
                return self.child, self.pipes
            self.fault = PipeFault(self, self.pipes[0], self.close_failure)
            return self.child, (self.fault, *self.pipes[1:])

        def fake_popen(argv, **kwargs):
            # A venv launcher can leave a grandchild holding the pipes after kill.
            return popen([sys._base_executable, "-c", script], **kwargs)

        with patch.object(_process, "_spawn_core", held), patch.object(_spawn.subprocess, "Popen", fake_popen):
            try:
                yield self
            finally:
                self.release.set()
                if self.owner is not None:
                    self.owner._thread.join(BOUND)
                if self.child is not None and self.child.returncode is None:
                    self.child.kill()
                    self.child.wait(BOUND)
                for pipe in self.pipes:
                    pipe.close()

    def assert_reaped(self, test, *, code=KILLED, stdin_closed=True):
        self.owner._thread.join(BOUND)
        test.assertFalse(self.owner._thread.is_alive(), "the owner did not exit")
        test.assertEqual(self.owner.returncode, code)
        test.assertEqual([_spawn._pipe_closed(pipe) for pipe in self.pipes], [stdin_closed, True, True])
        test.assertIsNone(self.owner._popen)
        if os.name != "nt":
            with test.assertRaises(ChildProcessError):
                os.waitpid(self.child.pid, os.WNOHANG)


class SlowStartupTest(unittest.IsolatedAsyncioTestCase):
    async def test_gated_core_is_the_process_that_runs_the_script(self):
        python = sys._base_executable
        launcher = str(CORE.with_name("synthetic-venv-launcher"))
        popen = subprocess.Popen

        def launch(argv, **kwargs):
            if argv[0] == launcher:
                # Model a venv launcher that starts a second interpreter with
                # the same standard handles before the SDK can kill the launcher.
                redirect = "import subprocess, sys; subprocess.run(sys.argv[1:], check=True)"
                argv = [python, "-c", redirect, python, *argv[1:]]
            return popen(argv, **kwargs)

        with (
            patch.object(subprocess, "Popen", launch),
            Child(asyncio.get_running_loop()).gated("import os; print(os.getpid(), flush=True)"),
            subprocess.Popen([launcher], stdout=subprocess.PIPE) as process,
        ):
            output, _ = await asyncio.to_thread(process.communicate, timeout=BOUND)
            self.assertEqual(process.returncode, 0)
            # The script itself confirms which process inherited the pipe.
            self.assertEqual(int(output), process.pid)

    def clock(self):
        loop = asyncio.get_running_loop()
        clock = Clock(loop)
        for name, value in (("time", clock.time), ("slow_callback_duration", float("inf"))):
            patcher = patch.object(loop, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        return clock

    async def begin(self, child, *, watchdog=_core_transport.WATCHDOG_SECONDS):
        transport = _core_transport.CoreTransport(
            CORE, _requests.RunOperation("run-startup", request(), tags_fit=None), lambda _: None,
            watchdog_seconds=watchdog, trace=child,
        )
        await asyncio.wait_for(child.entered.wait(), BOUND)
        self.assertIsNot(child.spawn_thread, child.loop_thread, "spawn ran on the loop")
        child.owner = transport._startup
        self.assertIsNotNone(child.owner)
        self.assertIsNone(child.child)
        return transport

    async def test_deadline_during_spawn_keeps_the_loop_running_and_reaps_the_child(self):
        clock = self.clock()
        with Child(asyncio.get_running_loop()).gated() as child:
            transport = await self.begin(child)
            clock.advance_to(transport._facts.deadline)
            await asyncio.wait_for(child.stopping.wait(), BOUND)
            self.assertFalse(transport._settled.done())
            child.release.set()
            observed = await result(transport)
            self.assertEqual((observed.status, observed.error.code), ("timed_out", "timeout"))
            await asyncio.wait_for(transport.closed(), BOUND)
            child.assert_reaped(self)

    async def test_shutdown_keeps_startup_pending_until_reap_or_watchdog(self):
        clock = self.clock()
        for expire in (False, True):
            with self.subTest(expire=expire), Child(asyncio.get_running_loop()).gated() as child:
                transport = await self.begin(child)
                launch = transport._launching
                launch.cancel()
                transport._task.cancel()
                await asyncio.wait_for(child.stopping.wait(), BOUND)
                await asyncio.wait_for(asyncio.wait((launch,)), BOUND)
                self.assertFalse(transport._settled.done() or transport._cleaned.done())
                if expire:
                    clock.advance_to(child.arm + _core_transport.WATCHDOG_SECONDS)
                    self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
                    await asyncio.wait_for(transport.closed(), BOUND)
                    self.assertIsNone(child.child)
                child.release.set()
                if not expire:
                    self.assertEqual((await result(transport)).error.code, "cancelled")
                    self.assertEqual(child.owner.returncode, KILLED)
                    await asyncio.wait_for(transport.closed(), BOUND)
                child.assert_reaped(self)
                self.assertNotIn(transport._task, _process._LIVE)

    async def test_abandonment_attempts_every_handle_and_reaps_after_close_errors(self):
        clock = self.clock()
        for failure in ("before", "after", "permanent"):
            with self.subTest(failure=failure), Child(asyncio.get_running_loop(), failure).gated() as child:
                transport = await self.begin(child)
                transport.cancel()
                await asyncio.wait_for(child.stopping.wait(), BOUND)
                clock.advance_to(child.arm + _core_transport.WATCHDOG_SECONDS)
                self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
                if failure == "permanent":
                    with self.assertLogs("agent_subprocess", "WARNING") as logged:
                        child.release.set()
                        child.assert_reaped(self, stdin_closed=False)
                    self.assertIn("A core pipe could not be closed after reaping.", logged.output[0])
                else:
                    child.release.set()
                    child.assert_reaped(self)
                expected = [None] if failure == "after" else [None, KILLED]
                self.assertEqual(child.fault.attempts, expected)

    async def test_attachment_failure_precedes_a_deadline_during_reap(self):
        loop = asyncio.get_running_loop()
        clock = self.clock()
        original_reap = _process._CoreProcess._await_exit
        for fd in (0, 1, 2):
            reaping, release_reap = asyncio.Event(), threading.Event()
            connect_read, connect_write = loop.connect_read_pipe, loop.connect_write_pipe
            connects = iter((0, 1, 2))

            async def fail_attachment(factory, pipe):
                attaching = next(connects)
                if fd == attaching:
                    raise OSError("injected pipe attachment failure")
                connect = connect_write if attaching == 0 else connect_read
                return await connect(factory, pipe)

            def held_reap(owner, **options):
                loop.call_soon_threadsafe(reaping.set)
                if not release_reap.wait(BOUND):
                    raise AssertionError("the test did not release reap")
                original_reap(owner, **options)

            with (
                self.subTest(fd=fd),
                patch.object(loop, "connect_write_pipe", fail_attachment),
                patch.object(loop, "connect_read_pipe", fail_attachment),
                patch.object(_process._CoreProcess, "_await_exit", held_reap),
                Child(loop).gated() as child,
            ):
                transport = await self.begin(child, watchdog=2 * BUDGET)
                try:
                    child.release.set()
                    await asyncio.wait_for(reaping.wait(), BOUND)
                    self.assertIsNotNone(transport._facts.handshake_error)
                    self.assertLess(child.arm, transport._facts.deadline)
                    clock.advance_to(transport._facts.deadline)
                    self.assertFalse(transport._settled.done())
                finally:
                    release_reap.set()
                observed = await result(transport)
                self.assertEqual((observed.error.code, observed.error.message), ("core_error", _locate._cannot_run(CORE)))
                await asyncio.wait_for(transport.closed(), BOUND)
                child.assert_reaped(self)

    async def test_expiry_during_pipe_registration_leaves_the_claim_until_connect_unwinds(self):
        loop = asyncio.get_running_loop()
        make_transport = loop._make_write_pipe_transport
        wait_for_pipes = _process._CoreProcess._wait_for_pipes
        reaped = threading.Event()
        registered_open = []

        def after_reap(owner):
            reaped.set()
            wait_for_pipes(owner)

        def expire_after_registration(*args, **kwargs):
            pipe = make_transport(*args, **kwargs)
            transport._facts.deadline = loop.time() - _core_transport.WATCHDOG_SECONDS - 1
            transport._evaluate()
            if not reaped.wait(BOUND):
                raise AssertionError("the owner did not reap while registration was paused")
            registered_open.append(not _spawn._pipe_closed(child.pipes[0]))
            return pipe

        with (
            patch.object(loop, "_make_write_pipe_transport", expire_after_registration),
            patch.object(_process._CoreProcess, "_wait_for_pipes", after_reap),
            Child(loop).gated() as child,
        ):
            transport = await self.begin(child)
            child.release.set()
            self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
            await asyncio.wait_for(transport.closed(), BOUND)
            child.assert_reaped(self)
            self.assertEqual(registered_open, [True])

    async def test_refused_startup_kill_still_reaps_after_stdin_eof(self):
        loop = asyncio.get_running_loop()

        async def fail_attachment(*args):
            raise NotImplementedError("injected unsupported loop")

        with (
            patch.object(loop, "connect_write_pipe", fail_attachment),
            patch.object(_process._CoreProcess, "kill", side_effect=PermissionError) as kill,
            Child(loop, "before").gated("import sys; sys.stdin.read(); sys.exit(3)") as child,
        ):
            transport = await self.begin(child)
            child.release.set()
            self.assertEqual((await result(transport)).error.message, _locate._cannot_run(CORE))
            await asyncio.wait_for(transport.closed(), BOUND)
            child.assert_reaped(self, code=3)
            kill.assert_called_once()
            self.assertEqual(child.fault.attempts, [None, None])

    async def test_refused_startup_kill_retries_stdin_released_after_registration_fails(self):
        loop = asyncio.get_running_loop()
        await_exit = _process._CoreProcess._await_exit
        waiting_for_exit = threading.Event()
        reserved_open = []

        def watch_exit(owner, **options):
            waiting_for_exit.set()
            await_exit(owner, **options)

        def fail_registration(*args, **kwargs):
            transport._facts.deadline = loop.time() - _core_transport.WATCHDOG_SECONDS - 1
            transport._evaluate()
            if not waiting_for_exit.wait(BOUND):
                raise AssertionError("the owner did not reach the exit wait")
            reserved_open.append(not _spawn._pipe_closed(child.pipes[0]))
            raise OSError("injected stdin registration failure")

        with (
            patch.object(loop, "_make_write_pipe_transport", fail_registration),
            patch.object(_process._CoreProcess, "_await_exit", watch_exit),
            patch.object(_process._CoreProcess, "kill", side_effect=PermissionError) as kill,
            Child(loop, "before").gated("import sys; sys.stdin.read(); sys.exit(3)") as child,
        ):
            transport = await self.begin(child)
            child.release.set()
            self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
            await asyncio.wait_for(transport.closed(), BOUND)
            self.assertEqual(reserved_open, [True])
            kill.assert_called_once()
            child.assert_reaped(self, code=3)
            self.assertEqual(child.fault.attempts, [None, None])


class PreparationTest(unittest.IsolatedAsyncioTestCase):
    async def test_watchdog_before_the_first_step_skips_the_owner_and_closes(self):
        run = _requests.RunOperation("run-startup", request(prompt=None), tags_fit=None)
        with patch.object(_process._CoreProcess, "start") as start_owner:
            transport = start(run)
            transport._started -= BUDGET + _core_transport.WATCHDOG_SECONDS + 1
            try:
                self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
                start_owner.assert_not_called()
                await asyncio.wait_for(transport.closed(), BOUND)
            finally:
                if transport._launching is not None:
                    transport._launching.cancel()

    async def test_delayed_startup_notification_preserves_the_owner_outcome(self):
        loop = asyncio.get_running_loop()
        loop_clock = Clock(loop)
        owner_clock = Clock(SimpleNamespace(time=time.monotonic))
        owner_clock.advance_to(owner_clock.time() + 100_000)  # The clock epochs need not match.
        notify = loop.call_soon_threadsafe

        for rejected, expire in ((True, True), (False, False), (False, True)):
            captured, release = asyncio.Event(), threading.Event()

            def hold_completion(callback, *args, **kwargs):
                if callback.__name__ == "_startup_finished":
                    notify(captured.set)
                    if not release.wait(BOUND):
                        raise AssertionError("the test did not release the report")
                return notify(callback, *args, **kwargs)

            with (
                self.subTest(rejected=rejected, expire=expire),
                patch.object(loop, "time", loop_clock.time),
                patch.object(loop, "slow_callback_duration", float("inf")),
                patch.object(loop, "call_soon_threadsafe", hold_completion),
                patch.object(_process._CoreProcess, "_clock", staticmethod(owner_clock.time)),
                patch.object(_process, "_runnable", return_value=False) as runnable,
                patch.object(_process, "_spawn_core") as spawn,
            ):
                prompt = None if rejected else "Synthetic."
                transport = start(_requests.RunOperation("run-startup", request(prompt=prompt), tags_fit=None))
                try:
                    await asyncio.wait_for(captured.wait(), BOUND)
                    self.assertFalse(transport._settled.done())
                    after_deadline = _core_transport.WATCHDOG_SECONDS + 1 if expire else 1
                    loop_clock.advance_to(transport._facts.deadline + after_deadline)
                    transport._evaluate()
                    self.assertTrue(transport._settled.done(), "the queued notification hid a completed failure")
                    expected = (
                        ("invalid_request", "Supply a Prompt with text for the provider.") if rejected
                        else ("core_error", _locate._cannot_run(CORE))
                    )
                    error = (await result(transport)).error
                    self.assertEqual((error.code, error.message), expected)
                    await asyncio.wait_for(transport.closed(), BOUND)
                    self.assertEqual(runnable.call_count, 0 if rejected else 1)
                    spawn.assert_not_called()
                finally:
                    release.set()
                    await asyncio.to_thread(transport._startup._thread.join, BOUND)
                    self.assertFalse(transport._startup._thread.is_alive())

    async def test_caller_system_exit_is_sanitized_and_releases_startup(self):
        class ExitingPath:
            def __fspath__(self):
                raise SystemExit("synthetic private path text")

        with self.assertLogs("agent_subprocess", "ERROR") as logged, patch.object(_process, "_spawn_core") as spawn:
            transport = start(_requests.RunOperation("run-startup", request(ExitingPath()), tags_fit=None))
            error = (await result(transport)).error
            self.assertEqual((error.code, error.message), ("core_error", _decision._INTERNAL))
            await asyncio.wait_for(transport.closed(), BOUND)
        await asyncio.to_thread(transport._startup._thread.join, BOUND)
        self.assertFalse(transport._startup._thread.is_alive())
        self.assertNotIn(transport._task, _process._LIVE)
        self.assertEqual(logged.output, ["ERROR:agent_subprocess:Core startup failed: SystemExit."])
        spawn.assert_not_called()

    @unittest.skipUnless(hasattr(asyncio, "eager_task_factory"), "eager task factories require Python 3.12")
    async def test_eager_lifecycle_is_pinned_before_the_owner_can_complete(self):
        loop = asyncio.get_running_loop()
        factory = loop.get_task_factory()
        start_owner = _process._CoreProcess.start

        def finish_before_returning(owner):
            start_owner(owner)
            owner._thread.join(BOUND)
            self.assertFalse(owner._thread.is_alive())

        try:
            loop.set_task_factory(asyncio.eager_task_factory)
            with patch.object(_process._CoreProcess, "start", finish_before_returning):
                transport = start(_requests.RunOperation("run-startup", request(prompt=None), tags_fit=None))
                self.assertNotIn(transport._task, _process._LIVE)
                self.assertEqual((await result(transport)).error.code, "invalid_request")
                await asyncio.wait_for(transport.closed(), BOUND)
        finally:
            loop.set_task_factory(factory)

    async def test_cancel_before_the_owner_prepares_still_validates(self):
        loop = asyncio.get_running_loop()
        entered, release = asyncio.Event(), threading.Event()
        original_prepare = _process._CoreProcess._prepare_and_spawn

        def held_prepare(owner):
            loop.call_soon_threadsafe(entered.set)
            if not release.wait(BOUND):
                raise AssertionError("the test did not release preparation")
            return original_prepare(owner)

        with patch.object(_process._CoreProcess, "_prepare_and_spawn", held_prepare):
            transport = start(_requests.RunOperation("run-startup", request(prompt=None), tags_fit=None))
            try:
                await asyncio.wait_for(entered.wait(), BOUND)
                launch = transport._launching
                launch.cancel()
                await asyncio.wait_for(asyncio.wait((launch,)), BOUND)
                self.assertFalse(transport._settled.done())
            finally:
                release.set()
            self.assertEqual((await result(transport)).error.message, "Supply a Prompt with text for the provider.")
            await asyncio.wait_for(transport.closed(), BOUND)

    async def test_path_conversions_resolution_and_core_check_stay_off_loop(self):
        # State table, row "Launching": the check's settings are read, like every
        # path and argument, on the thread that prepares, never on the loop.
        loop = asyncio.get_running_loop()
        loop_thread = threading.current_thread()
        clock = Clock(loop)
        launcher = ContextVar("launcher")
        launcher.set("startup-provider")
        original_resolve = Path.resolve
        for blocked in ("program", "relative", "cwd", "argument", "bundled", "check"):
            entered, release = asyncio.Event(), threading.Event()
            calls = []

            def observe(stage):
                calls.append((stage, threading.current_thread()))
                if stage == blocked:
                    loop.call_soon_threadsafe(entered.set)
                    if threading.current_thread() is not loop_thread and not release.wait(BOUND):
                        raise AssertionError("the test did not release preparation")

            class PathValue:
                def __init__(self, stage, value):
                    self.stage, self.value = stage, value

                def __fspath__(self):
                    observe(self.stage)
                    return self.value if self.stage != "program" else launcher.get()

            def resolve(path, *args, **kwargs):
                if path.name == "startup-provider":
                    observe("relative")
                    self.assertEqual(path.parent, CORE.parent)
                elif path == Path(_locate.__file__):
                    observe("bundled")
                return original_resolve(path, *args, **kwargs)

            def check(path):
                if path != CORE:
                    observe("check")
                return True

            with (
                self.subTest(blocked=blocked),
                patch.dict(os.environ),
                patch.object(loop, "time", clock.time),
                patch.object(loop, "slow_callback_duration", float("inf")),
                patch.object(Path, "resolve", resolve),
                patch.object(_process, "_runnable", check),
                patch.object(os, "getcwd", return_value=str(CORE.parent)),
                patch.object(_process, "_spawn_core", side_effect=AssertionError("unexpected spawn")) as spawn,
            ):
                os.environ.pop(_locate.CORE_PATH_VARIABLE, None)
                Client()
                self.assertEqual(calls, [], "the Client constructor resolved the bundled path")
                args = PathValue("program", "startup-provider"), PathValue("argument", "--fixed")
                # The session as `client.start` builds it: a direct one asks its core synchronously.
                session = Session(request(PathValue("cwd", str(CORE.parent))), args, _ask_first=False)
                self.assertEqual(calls, [], "the Session constructor resolved the bundled path")
                transport = session._transport
                try:
                    await asyncio.wait_for(entered.wait(), BOUND)
                    self.assertNotIn((blocked, loop_thread), calls)
                    # A second operation can complete while the first is blocked.
                    invalid = start(_requests.RunOperation("run-invalid", request(prompt=None), tags_fit=None))
                    self.assertEqual((await result(invalid)).error.code, "invalid_request")
                    await asyncio.wait_for(invalid.closed(), BOUND)
                    clock.advance_to(transport._facts.deadline)
                    self.assertTrue(transport._evaluate().deadline_passed)
                    self.assertFalse(transport._settled.done())
                finally:
                    release.set()
                self.assertEqual((await result(transport)).error.code, "timeout")
                await asyncio.wait_for(transport.closed(), BOUND)
                self.assertEqual([stage for stage, _ in calls[:4]], ["program", "relative", "cwd", "argument"])
                self.assertTrue(all(thread is not loop_thread for _, thread in calls))
                spawn.assert_not_called()

    async def test_validation_can_reject_after_deadline_but_not_after_watchdog(self):
        loop = asyncio.get_running_loop()
        clock = Clock(loop)
        loop_thread = threading.current_thread()
        for expire in (False, True):
            entered, release = asyncio.Event(), threading.Event()
            conversion_thread = None

            class Unusable:
                def __fspath__(self):
                    nonlocal conversion_thread
                    conversion_thread = threading.current_thread()
                    loop.call_soon_threadsafe(entered.set)
                    if conversion_thread is not loop_thread and not release.wait(BOUND):
                        raise AssertionError("the test did not release validation")
                    raise OSError("injected conversion failure")

            with (
                self.subTest(expire=expire),
                patch.object(loop, "time", clock.time),
                patch.object(loop, "slow_callback_duration", float("inf")),
                patch.object(_process, "_spawn_core") as spawn,
            ):
                transport = start(_requests.RunOperation("run-startup", request(Unusable()), tags_fit=None))
                try:
                    await asyncio.wait_for(entered.wait(), BOUND)
                    self.assertIsNot(conversion_thread, loop_thread)
                    clock.advance_to(transport._facts.deadline)
                    transport._evaluate()
                    self.assertFalse(transport._settled.done())
                    if expire:
                        clock.advance_to(transport._facts.deadline + _core_transport.WATCHDOG_SECONDS)
                        self.assertEqual((await result(transport)).error.message, _decision._EXPIRED)
                        await asyncio.wait_for(transport.closed(), BOUND)
                finally:
                    release.set()
                observed = await result(transport)
                await asyncio.wait_for(transport.closed(), BOUND)
                if expire:
                    self.assertEqual(observed.error.message, _decision._EXPIRED)
                else:
                    self.assertEqual(observed.error.message, "The working directory must be a path.")
                await asyncio.to_thread(transport._startup._thread.join, BOUND)
                self.assertFalse(transport._startup._thread.is_alive())
                spawn.assert_not_called()


    async def test_request_validation_and_utf8_errors_keep_the_base_order(self):
        loop_thread = threading.current_thread()
        resolve = Path.resolve
        expected = (
            (request(prompt=None), "provider", "invalid_request", "Supply a Prompt with text for the provider."),
            (request(permissions=None), "provider", "unsupported_setting", "Unknown permission profile."),
            (request(prompt="x" * _outbound.MAX_OUTBOUND_FRAME_BYTES), "bin/\udcff", "invalid_request",
             "The request cannot be encoded as UTF-8 JSON."),
        )
        for run, program, code, message in expected:
            threads = []

            def observed_resolution(path):
                threads.append(threading.current_thread())
                # The underlying OS may or may not resolve surrogate paths.
                return path if "\udcff" in str(path) else resolve(path)

            with (
                self.subTest(code=code, program=ascii(program)),
                patch.object(Path, "resolve", observed_resolution),
                patch.object(_process, "_spawn_core") as spawn,
            ):
                transport = start(_requests.RunOperation("run-startup", run, program, tags_fit=None))
                transport._started -= BUDGET + 1
                observed = await result(transport)
                await asyncio.wait_for(transport.closed(), BOUND)
                self.assertEqual((observed.error.code, observed.error.message), (code, message))
                self.assertEqual(len(threads), 1)
                self.assertIsNot(threads[0], loop_thread)
                spawn.assert_not_called()

class StoppedLoopTest(unittest.TestCase):
    def test_owner_releases_lifecycle_when_caller_exits_after_loop_close(self):
        loop = asyncio.new_event_loop()
        entered, release = asyncio.Event(), threading.Event()

        class ExitingPath:
            def __fspath__(self):
                loop.call_soon_threadsafe(entered.set)
                if not release.wait(BOUND):
                    raise AssertionError("the test did not release validation")
                raise SystemExit("synthetic private path text")

        async def launch():
            transport = start(_requests.RunOperation("run-startup", request(ExitingPath()), tags_fit=None))
            await asyncio.wait_for(entered.wait(), BOUND)
            return transport

        with self.assertLogs("agent_subprocess", "ERROR"):
            try:
                transport = loop.run_until_complete(launch())
                self.assertIn(transport._task, _process._LIVE)
                transport._task._log_destroy_pending = False
                transport._launching._log_destroy_pending = False
            finally:
                loop.close()
                release.set()
            transport._startup._thread.join(BOUND)
            self.assertFalse(transport._startup._thread.is_alive())
            self.assertNotIn(transport._task, _process._LIVE)

    @contextmanager
    def held_loop(self):
        loop = asyncio.new_event_loop()
        child = Child(loop)
        queued_offer, queued_completion = threading.Event(), threading.Event()
        late_calls = []
        transport = None
        notify = loop.call_soon_threadsafe

        def recorded(callback, *args, **kwargs):
            if loop.is_closed():
                late_calls.append(callback)
            handle = notify(callback, *args, **kwargs)
            if callback.__name__ == "_startup_offered":
                queued_offer.set()
            elif callback.__name__ == "_startup_finished":
                queued_completion.set()
            return handle

        async def launch():
            nonlocal transport
            transport = start(trace=child)
            await asyncio.wait_for(child.entered.wait(), BOUND)
            self.assertIsNot(child.spawn_thread, child.loop_thread, "spawn ran on the loop")
            child.owner = transport._startup
            return transport

        with child.gated(), patch.object(loop, "call_soon_threadsafe", recorded):
            try:
                loop.run_until_complete(launch())
                yield loop, child, transport, queued_offer, queued_completion
            finally:
                if transport is not None:
                    # These tests deliberately close without running asyncio shutdown.
                    transport._task._log_destroy_pending = False
                    if transport._launching is not None:
                        transport._launching._log_destroy_pending = False
                loop.close()
                child.release.set()
                if child.owner is not None:
                    child.owner._thread.join(BOUND)
                self.assertEqual(late_calls, [])

    def test_completion_releases_the_owner_with_the_loop_stopped_or_closed(self):
        for close_loop in (False, True):
            with self.subTest(close_loop=close_loop), self.held_loop() as (loop, child, transport, _, completion):
                async def abandon():
                    transport.cancel()
                    transport._launching.cancel()
                    await asyncio.wait_for(asyncio.wait((transport._launching,)), BOUND)

                loop.run_until_complete(abandon())
                self.assertFalse(transport._task.done())
                child.release.set()
                self.assertTrue(completion.wait(BOUND), "completion was never queued")
                if close_loop:
                    loop.close()
                child.assert_reaped(self)
                self.assertNotIn(transport._task, _process._LIVE)
                self.assertFalse(transport._settled.done())
                if not close_loop:
                    observed = loop.run_until_complete(result(transport))
                    self.assertEqual(observed.error.code, "cancelled")
                    loop.run_until_complete(asyncio.wait_for(transport.closed(), BOUND))

    def test_a_stopped_loop_cannot_keep_an_unclaimed_offer_alive(self):
        owner_clock = Clock(SimpleNamespace(time=time.monotonic))
        with (
            patch.object(_process._CoreProcess, "_clock", staticmethod(owner_clock.time), create=True),
            self.held_loop() as (loop, child, transport, offer, completion),
        ):
            child.release.set()
            self.assertTrue(offer.wait(BOUND), "the owner did not offer the child")
            owner_clock.advance_to(child.owner._expiry)
            child.owner._changed.set()
            self.assertTrue(completion.wait(BOUND), "the owner did not abandon its unclaimed offer")
            child.assert_reaped(self)
            self.assertNotIn(transport._task, _process._LIVE)
            self.assertIsNone(transport._process)
            loop_clock = Clock(loop)
            loop_clock.advance_to(transport._facts.deadline + _core_transport.WATCHDOG_SECONDS)
            with patch.object(loop, "time", loop_clock.time):
                observed = loop.run_until_complete(result(transport))
                self.assertEqual(observed.error.message, _decision._EXPIRED)
                loop.run_until_complete(asyncio.wait_for(transport.closed(), BOUND))
            self.assertIsNone(transport._process, "a queued offer attached after abandonment")

    def test_a_stopped_loop_cannot_keep_a_claimed_child_alive_before_registration(self):
        owner_clock = Clock(SimpleNamespace(time=time.monotonic))
        with (
            patch.object(_process._CoreProcess, "_clock", staticmethod(owner_clock.time)),
            self.held_loop() as (loop, child, transport, _, completion),
        ):
            entered = asyncio.Event()

            async def hold_before_registration(*args):
                entered.set()
                await asyncio.Future()

            with patch.object(loop, "connect_write_pipe", hold_before_registration):
                child.release.set()
                loop.run_until_complete(asyncio.wait_for(entered.wait(), BOUND))
                self.assertFalse(transport._pipes)
                owner_clock.advance_to(child.owner._expiry)
                child.owner._changed.set()
                self.assertTrue(completion.wait(BOUND), "the owner left a claimed child running")
                child.assert_reaped(self)
                self.assertNotIn(transport._task, _process._LIVE)

            loop_clock = Clock(loop)
            loop_clock.advance_to(transport._facts.deadline + _core_transport.WATCHDOG_SECONDS)
            with patch.object(loop, "time", loop_clock.time):
                self.assertEqual(loop.run_until_complete(result(transport)).error.message, _decision._EXPIRED)
                loop.run_until_complete(asyncio.wait_for(transport.closed(), BOUND))

    def test_loop_closed_under_spawn_or_partial_attachment_releases_all_handles(self):
        for partial in (False, True):
            with self.subTest(partial=partial), self.held_loop() as (loop, child, transport, _, _):
                if partial:
                    entered = asyncio.Event()

                    async def hold_stdout(*args):
                        entered.set()
                        await asyncio.Future()

                    with patch.object(loop, "connect_read_pipe", hold_stdout):
                        child.release.set()
                        loop.run_until_complete(asyncio.wait_for(entered.wait(), BOUND))
                    self.assertEqual(set(transport._pipes), {0})
                loop.close()
                child.release.set()
                child.assert_reaped(self)
                self.assertNotIn(transport._task, _process._LIVE)

    def test_loop_closed_while_an_abandoned_child_is_being_reaped(self):
        await_exit = _process._CoreProcess._await_exit
        entered, release = threading.Event(), threading.Event()

        def held_exit(owner, **options):
            entered.set()
            if not release.wait(BOUND):
                raise AssertionError("the test did not release reap")
            await_exit(owner, **options)

        with patch.object(_process._CoreProcess, "_await_exit", held_exit):
            with self.held_loop() as (loop, child, transport, _, completion):
                async def abandon():
                    transport._launching.cancel()
                    await asyncio.wait_for(asyncio.wait((transport._launching,)), BOUND)

                loop.run_until_complete(abandon())
                try:
                    child.release.set()
                    self.assertTrue(entered.wait(BOUND))
                    self.assertIn(transport._task, _process._LIVE)
                    loop.close()
                finally:
                    release.set()
                child.assert_reaped(self)
                self.assertFalse(completion.is_set())
                self.assertNotIn(transport._task, _process._LIVE)


class OverlappedCleanupTest(unittest.TestCase):
    def test_windows_close_failure_preserves_launch_result_and_releases_other_handles(self):
        for fail_launch in (False, True):
            with self.subTest(fail_launch=fail_launch):
                pairs = iter(((1, 2), (3, 4), (5, 6)))
                closed_handles, closed_fds = [], []
                child = object()

                def close_handle(handle):
                    closed_handles.append(handle)
                    if handle == 2:
                        raise OSError("injected handle close failure")

                def close_fd(fd):
                    closed_fds.append(fd)
                    if fd == 11:
                        raise OSError("injected descriptor close failure")

                class PipeHandle:
                    def __init__(self, handle):
                        self.handle = handle

                    def close(self):
                        close_handle(self.handle)

                windows = SimpleNamespace(pipe=lambda **_: next(pairs), PipeHandle=PipeHandle)
                descriptors = SimpleNamespace(open_osfhandle=lambda handle, _: handle + 10)
                winapi = SimpleNamespace(CloseHandle=close_handle)
                with (
                    patch.dict(sys.modules, {"msvcrt": descriptors, "_winapi": winapi}),
                    patch.object(_spawn, "windows_utils", windows, create=True),
                    patch.object(os, "close", close_fd),
                    patch.object(_spawn.subprocess, "Popen", return_value=child) as popen,
                ):
                    if fail_launch:
                        popen.side_effect = OSError("injected launch failure")
                        with self.assertRaisesRegex(OSError, "^injected launch failure$"):
                            _spawn._spawn_overlapped(["synthetic.exe"])
                        self.assertEqual(closed_handles, [2, 3, 5])
                    else:
                        process, pipes = _spawn._spawn_overlapped(["synthetic.exe"])
                        self.assertIs(process, child)
                        self.assertEqual([pipe.handle for pipe in pipes], [2, 3, 5])
                        self.assertEqual(closed_handles, [])
                self.assertEqual(closed_fds, [11, 14, 16])
