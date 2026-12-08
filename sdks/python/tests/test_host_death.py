"""A hard-killed host leaves no core and no provider tree behind.

The host is the Ctrl-C test's application (`_sigint_host.py`): it runs one
session and waits. Its fake Codex holds a lock, starts a grandchild that
holds another, and signals readiness. The test then kills the host without
any chance to clean up (`SIGKILL`, or `TerminateProcess` on Windows). The
core sees stdin end, so it must stop the provider tree and exit: both locks
and the core are gone within 10 s.
"""

import os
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
RELEASE_BOUND = 10.0


def running(pid: int) -> bool:
    """Whether the process exists and has not exited."""
    if os.name == "nt":
        import ctypes

        synchronize, wait_timeout = 0x00100000, 0x102
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        handle = kernel32.OpenProcess(synchronize, False, pid)
        if not handle:
            return False
        try:
            return kernel32.WaitForSingleObject(handle, 0) == wait_timeout
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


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

    def stop_leftovers(self, pids: list[int]) -> None:
        """On a failure, end what outlived the host, so no process leaks."""
        for pid in pids:
            if running(pid):
                os.kill(pid, signal.SIGKILL if os.name == "posix" else signal.SIGTERM)

    def test_a_killed_host_releases_the_core_and_the_provider_tree(self):
        host = self.start_host()
        ready = eventually(lambda: (self.root / "ready").exists() or host.poll() is not None, READY_TIMEOUT)
        self.assertTrue(ready and host.poll() is None, "the provider tree never got ready")
        (run,) = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        core = run["ppid"]
        tree = [int((self.root / name).read_text()) for name in ("leader.pid", "grandchild.pid")]
        self.addCleanup(self.stop_leftovers, [core, *tree])
        self.assertNotEqual(core, host.pid, "the host itself started the provider")
        self.assertTrue(running(core))
        self.assertTrue(all(lock_held(self.root / lock) for lock in LOCKS), "a lock was not held")
        host.kill()
        host.wait()
        released = eventually(
            lambda: not running(core) and not any(lock_held(self.root / lock) for lock in LOCKS),
            RELEASE_BOUND,
        )
        self.assertTrue(released, "the core or a provider lock outlived the host by 10 s")


if __name__ == "__main__":
    unittest.main()
