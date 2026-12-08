"""A hard-killed host leaves no core and no provider tree behind.

The host is the Ctrl-C test's application (`_sigint_host.py`): it runs one
session and waits. Its fake Codex holds a lock, starts a grandchild that
holds another, and signals readiness. The test then kills the host without
any chance to clean up (`SIGKILL`, or `TerminateProcess` on Windows). The
core sees stdin end, so it must stop the provider tree and exit: both locks
and the core are gone within 10 s.

The host publishes the core's PID as soon as it launches it. The test holds
a handle to each process from the moment its PID is known (a pidfd on Linux,
a kqueue exit watch on macOS, a process handle on Windows), so a reused PID
can neither pass as alive nor be signalled, and a failed wait is an error,
never evidence of exit. Cleanup ends the host it owns first; the core
answers by stopping the provider tree, and only what is still running then
is killed through its handle. Every handle is ended and closed even when
one of them fails, and the failures are reported together afterwards.
"""

import os
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock
from pathlib import Path

from _binaries import needs_debug_core, real_core
from _process_fixture import lock_held
from _scenarios import READ_PROMPT, codex_scenario, install_fake, launches
from test_host_signals import HOST, IMPORT_ROOT, READY_TIMEOUT

LOCKS = ("leader.lock", "grandchild.lock")
PID_FILES = ("leader.pid", "grandchild.pid")
RELEASE_BOUND = 10.0
# Holds the core's provider invocation before exec (a debug core hook, POSIX).
GATE_DELAY = "AGENT_SUBPROCESS_CORE_TEST_GATE_DELAY"
# Where the host publishes the core's PID at launch (see `_sigint_host.py`).
CORE_PID_FILE = "CORE_PID_FILE"


class ProcessHandle:
    """One process, held by identity rather than by PID.

    `exited` reports an observed exit; a wait the OS refuses raises
    `OSError`. `kill` signals only through the identity the handle holds (a
    pidfd on Linux, the process handle on Windows). macOS offers no signal by
    identity, so there `kill` leaves the process alone: the test ends it
    through the host it owns, whose death the core answers by exiting.
    """

    def __init__(self, pid: int):
        self.pid = pid
        self._exited = False
        if sys.platform == "win32":
            import ctypes
            from ctypes import wintypes

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
            kernel32.OpenProcess.restype = wintypes.HANDLE
            kernel32.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
            kernel32.WaitForSingleObject.restype = wintypes.DWORD
            kernel32.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
            kernel32.TerminateProcess.restype = wintypes.BOOL
            kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
            kernel32.CloseHandle.restype = wintypes.BOOL
            self._kernel32, self._ctypes = kernel32, ctypes
            synchronize_and_terminate = 0x00100000 | 0x0001
            self._handle = kernel32.OpenProcess(synchronize_and_terminate, False, pid)
            if not self._handle:
                raise ctypes.WinError(ctypes.get_last_error())
        elif hasattr(os, "pidfd_open"):
            self._pidfd = os.pidfd_open(pid)
        elif hasattr(select, "kqueue"):
            self._queue = select.kqueue()
            watch = select.kevent(
                pid,
                filter=select.KQ_FILTER_PROC,
                flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                fflags=select.KQ_NOTE_EXIT,
            )
            self._queue.control([watch], 0, 0)
        else:
            raise unittest.SkipTest("this host offers no process handles")

    def exited(self) -> bool:
        if self._exited:
            return True
        if sys.platform == "win32":
            wait_object_0, wait_timeout = 0, 0x102
            state = self._kernel32.WaitForSingleObject(self._handle, 0)
            if state not in (wait_object_0, wait_timeout):
                raise OSError(f"waiting for process {self.pid} failed ({state:#x})")
            self._exited = state == wait_object_0
        elif hasattr(self, "_pidfd"):
            self._exited = bool(select.select([self._pidfd], [], [], 0)[0])
        else:
            self._exited = bool(self._queue.control(None, 1, 0))
        return self._exited

    def kill(self) -> None:
        """End the process through the held identity; a refusal raises unless it already exited."""
        if self.exited():
            return
        if sys.platform == "win32":
            if not self._kernel32.TerminateProcess(self._handle, 1) and not self.exited():
                raise self._ctypes.WinError(self._ctypes.get_last_error())
        elif hasattr(self, "_pidfd"):
            signal.pidfd_send_signal(self._pidfd, signal.SIGKILL)

    def close(self) -> None:
        if sys.platform == "win32":
            self._kernel32.CloseHandle(self._handle)
        elif hasattr(self, "_pidfd"):
            os.close(self._pidfd)
        else:
            self._queue.close()


def eventually(condition, bound: float) -> bool:
    give_up = time.monotonic() + bound
    while not condition():
        if time.monotonic() > give_up:
            return False
        time.sleep(0.05)
    return True


def end_all(host, handles: dict[str, "ProcessHandle"]) -> bool:
    """End what a test left, safest owner first; True if all ended on their own.

    The host is the test's own child, so killing it is safe; the core
    answers its death by stopping the provider tree and exiting. Only a
    process still running after that bound is killed, through its handle.
    Every handle is killed and closed even when an earlier one fails, and
    the failures are raised together once all were processed.
    """
    failures: list[Exception] = []
    host.kill()
    host.wait()
    try:
        ended = eventually(lambda: all(handle.exited() for handle in handles.values()), RELEASE_BOUND)
    except OSError as error:  # a failed wait is never evidence of exit
        ended = False
        failures.append(error)
    for handle in handles.values():
        for step in (handle.kill, handle.close):
            try:
                step()
            except OSError as error:
                failures.append(error)
    if failures:
        raise ExceptionGroup("ending the fixture's processes failed", failures)
    return ended


class HostDeathTest(unittest.TestCase):
    def setUp(self):
        real_core()  # the host resolves it through the exported override
        temporary = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()
        self.handles: dict[str, ProcessHandle] = {}
        self.outcome: tuple[bool, ExceptionGroup | None] | None = None

    def start_host(self, *steps: dict, environment: dict[str, str] | None = None) -> subprocess.Popen:
        """Run the host with a fake Codex whose tree holds both locks, then `steps`."""
        scenario = codex_scenario(
            READ_PROMPT,
            {"write_pid": "leader.pid"},
            {"hold_lock": "leader.lock"},
            {
                "spawn": {
                    "steps": [
                        {"write_pid": "grandchild.pid"},
                        {"hold_lock": "grandchild.lock"},
                        {"touch": "grandchild.started"},
                        {"sleep_ms": 60_000},
                    ]
                }
            },
            {"wait_for_file": "grandchild.started"},
            *steps,
        )
        launcher = install_fake(self.root, "codex", scenario)
        environment = {**os.environ, **(environment or {}), "PYTHONPATH": str(IMPORT_ROOT)}
        environment[CORE_PID_FILE] = str(self.root / "core.pid")
        host = subprocess.Popen(
            [sys.executable, str(HOST), *launcher, str(self.root / "workspace")],
            env=environment,
            stdout=subprocess.DEVNULL,
        )
        self.addCleanup(self.release, host)
        return host

    def release(self, host: subprocess.Popen) -> bool:
        """`end_all` once; the test body and the cleanup both call it and get its outcome."""
        if self.outcome is None:
            try:
                self.outcome = end_all(host, self.handles), None
            except ExceptionGroup as failed:
                self.outcome = False, failed
        ended, failed = self.outcome
        if failed is not None:
            raise failed
        return ended

    def hold(self, name: str, pid: int) -> None:
        """Open a handle at once; `release` ends and closes it."""
        self.handles[name] = ProcessHandle(pid)

    def known_pids(self) -> dict[str, int]:
        """The PIDs the fixture has published so far: the core and the provider tree."""
        pids = {}
        for name in ("core.pid", *PID_FILES):
            try:
                pids[name.removesuffix(".pid")] = int((self.root / name).read_text())
            except (FileNotFoundError, ValueError):  # not written yet, or half written
                pass
        return pids

    def hold_until_ready(self, host: subprocess.Popen, bound: float = READY_TIMEOUT) -> bool:
        """Wait for readiness, holding each process the moment its PID appears."""

        def ready() -> bool:
            for name, pid in self.known_pids().items():
                if name not in self.handles:
                    self.hold(name, pid)
            return (self.root / "ready").exists() or host.poll() is not None

        return eventually(ready, bound) and ready()

    def test_a_killed_host_releases_the_core_and_the_provider_tree(self):
        host = self.start_host({"touch": "ready"}, {"sleep_ms": 60_000})
        ready = self.hold_until_ready(host)
        self.assertTrue(ready and host.poll() is None, "the provider tree never got ready")
        self.assertEqual(sorted(self.handles), ["core", "grandchild", "leader"])
        runs = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertEqual(runs[0]["ppid"], self.handles["core"].pid, "the published core is not the provider's parent")
        self.assertNotEqual(self.handles["core"].pid, host.pid, "the host itself started the provider")
        self.assertFalse(any(handle.exited() for handle in self.handles.values()), "a process ended early")
        self.assertTrue(all(lock_held(self.root / lock) for lock in LOCKS), "a lock was not held")
        host.kill()
        host.wait()
        released = eventually(
            lambda: self.handles["core"].exited()
            and not any(lock_held(self.root / lock) for lock in LOCKS),
            RELEASE_BOUND,
        )
        self.assertTrue(released, "the core or a provider lock outlived the host by 10 s")
        self.assertTrue(all(handle.exited() for handle in self.handles.values()), "a provider outlived the host")

    def test_a_fixture_that_fails_before_readiness_still_holds_and_ends_the_core(self):
        # The provider tree never signals readiness; the core was published at
        # launch, so the test holds it anyway and its cleanup ends everything.
        host = self.start_host({"sleep_ms": 60_000})
        self.assertFalse(self.hold_until_ready(host, bound=3), "the fixture got ready")
        self.assertIn("core", self.handles, "the core was not published at launch")
        self.assertTrue(self.release(host), "a process outlived the host's death")
        self.assertFalse(any(lock_held(self.root / lock) for lock in LOCKS), "a provider lock outlived the cleanup")

    @needs_debug_core
    @unittest.skipIf(os.name == "nt", "the exec gate that holds the provider is POSIX only")
    def test_a_core_whose_provider_never_launched_is_held_and_ended(self):
        # The core holds its provider before exec, so nothing but the PID the
        # host published at launch can lead the test to the core.
        host = self.start_host({"touch": "ready"}, environment={GATE_DELAY: "run:60000"})
        self.assertTrue(eventually(lambda: "core" in self.known_pids(), READY_TIMEOUT), "the core was never published")
        self.assertFalse(self.hold_until_ready(host, bound=2), "the provider ran")
        self.assertEqual(sorted(self.handles), ["core"])
        runs = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertEqual(runs, [], "the provider was launched")
        self.assertTrue(self.release(host), "the core outlived the host's death")


class _FakeHandle:
    def __init__(self, log: list[str], name: str, refuse: bool = False):
        self.log, self.name, self.refuse = log, name, refuse

    def exited(self) -> bool:
        return False

    def kill(self) -> None:
        self.log.append(f"kill {self.name}")
        if self.refuse:
            raise PermissionError(f"{self.name} refused termination")

    def close(self) -> None:
        self.log.append(f"close {self.name}")


class _FakeHost:
    def kill(self) -> None:
        pass

    def wait(self) -> int:
        return -9


class EndAllTest(unittest.TestCase):
    """Cleanup processes every handle, then reports every failure, every time."""

    def test_a_handle_refusing_termination_leaves_the_others_ended_and_closed(self):
        log: list[str] = []
        handles = {"core": _FakeHandle(log, "core", refuse=True), "leader": _FakeHandle(log, "leader")}
        with unittest.mock.patch(f"{__name__}.RELEASE_BOUND", 0.1):
            with self.assertRaises(ExceptionGroup) as failed:
                end_all(_FakeHost(), handles)
        self.assertEqual(log, ["kill core", "close core", "kill leader", "close leader"])
        self.assertEqual([str(error) for error in failed.exception.exceptions], ["core refused termination"])

    def test_a_second_release_repeats_the_first_failure(self):
        case = HostDeathTest()
        case.outcome, case.handles = None, {"core": _FakeHandle([], "core", refuse=True)}
        with unittest.mock.patch(f"{__name__}.RELEASE_BOUND", 0.1):
            for _ in range(2):
                with self.assertRaises(ExceptionGroup):
                    case.release(_FakeHost())


if __name__ == "__main__":
    unittest.main()
