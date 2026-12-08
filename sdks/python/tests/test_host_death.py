"""A hard-killed host leaves no core and no provider tree behind.

The host is the Ctrl-C test's application (`_sigint_host.py`): it runs one
session and waits. Its fake Codex holds a lock, starts a grandchild that
holds another, and signals readiness. The test then kills the host without
any chance to clean up (`SIGKILL`, or `TerminateProcess` on Windows). The
core sees stdin end, so it must stop the provider tree and exit: both locks
and the core are gone within 10 s.

The test holds a handle to each process from the moment its PID is known
(a pidfd on Linux, a kqueue exit watch on macOS, a process handle on
Windows), so a reused PID can neither pass as alive nor be signalled, and a
failed wait is an error, never evidence of exit.
"""

import os
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from _process_fixture import lock_held
from _scenarios import READ_PROMPT, codex_scenario, install_fake, launches
from test_host_signals import HOST, IMPORT_ROOT, READY_TIMEOUT

LOCKS = ("leader.lock", "grandchild.lock")
PID_FILES = ("leader.pid", "grandchild.pid")
RELEASE_BOUND = 10.0


class ProcessHandle:
    """One process, held by identity rather than by PID.

    `exited` reports an observed exit; a wait the OS refuses raises
    `OSError`. `kill` ends the process only while the handle shows it
    running.
    """

    def __init__(self, pid: int):
        self.pid = pid
        self._exited = False
        if sys.platform == "win32":
            import ctypes

            self._kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            self._kernel32.OpenProcess.restype = ctypes.c_void_p
            synchronize_and_terminate = 0x00100000 | 0x0001
            self._handle = self._kernel32.OpenProcess(synchronize_and_terminate, False, pid)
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
        if self.exited():
            return
        if sys.platform == "win32":
            self._kernel32.TerminateProcess(self._handle, 1)
        elif hasattr(self, "_pidfd"):
            signal.pidfd_send_signal(self._pidfd, signal.SIGKILL)
        else:
            # kqueue has no signal by identity; the watch shows the PID still
            # names the process it saw, a narrower race than a bare PID.
            os.kill(self.pid, signal.SIGKILL)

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


class HostDeathTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()
        self.handles: dict[str, ProcessHandle] = {}

    def start_host(self) -> subprocess.Popen:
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
            {"touch": "ready"},
            {"sleep_ms": 60_000},
        )
        launcher = install_fake(self.root, "codex", scenario)
        host = subprocess.Popen(
            [sys.executable, str(HOST), *launcher, str(self.root / "workspace")],
            env={**os.environ, "PYTHONPATH": str(IMPORT_ROOT)},
            stdout=subprocess.DEVNULL,
        )
        self.addCleanup(host.wait)
        self.addCleanup(host.kill)
        return host

    def hold(self, name: str, pid: int) -> None:
        """Open a handle at once and make the cleanup end the process if it outlives the test."""
        handle = ProcessHandle(pid)
        self.handles[name] = handle
        self.addCleanup(handle.close)
        self.addCleanup(handle.kill)

    def known_pids(self) -> dict[str, int]:
        """The PIDs the fixture has published so far: the core and the provider tree."""
        pids = {}
        runs = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        if runs:
            pids["core"] = runs[0]["ppid"]
        for name in PID_FILES:
            try:
                pids[name] = int((self.root / name).read_text())
            except (FileNotFoundError, ValueError):  # not written yet, or half written
                pass
        return pids

    def hold_until_ready(self, host: subprocess.Popen) -> bool:
        """Wait for readiness, holding each process the moment its PID appears."""

        def ready() -> bool:
            for name, pid in self.known_pids().items():
                if name not in self.handles:
                    self.hold(name, pid)
            return (self.root / "ready").exists() or host.poll() is not None

        return eventually(ready, READY_TIMEOUT) and ready()

    def test_a_killed_host_releases_the_core_and_the_provider_tree(self):
        host = self.start_host()
        ready = self.hold_until_ready(host)
        self.assertTrue(ready and host.poll() is None, "the provider tree never got ready")
        self.assertEqual(sorted(self.handles), sorted(["core", *PID_FILES]))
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


if __name__ == "__main__":
    unittest.main()
