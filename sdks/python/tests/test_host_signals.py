"""Ctrl-C reaches the application and settles its session as cancelled (POSIX)."""

import errno
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import agent_subprocess
from _binaries import real_core
from _process_fixture import lock_byte
from _scenarios import READ_PROMPT, codex_scenario, install_fake

HOST = Path(__file__).with_name("_sigint_host.py")
# The directory the host must import the package from, as this process did.
IMPORT_ROOT = Path(agent_subprocess.__file__).resolve().parent.parent
READY_TIMEOUT = 30


@unittest.skipUnless(os.name == "posix", "terminal Ctrl-C is process-group based on POSIX")
class HostSigintTest(unittest.TestCase):
    def setUp(self):
        real_core()  # the host resolves it through the exported override
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()

    def start_host(self):
        # The provider holds its lock, then signals readiness and waits to be stopped.
        scenario = codex_scenario(
            READ_PROMPT,
            {"write_pid": "provider.pid"},
            {"hold_lock": "lock"},
            {"touch": "ready"},
            {"sleep_ms": 60_000},
        )
        launcher = install_fake(self.root, "codex", scenario)
        # A new session makes the host its own process group, as a terminal job.
        host = subprocess.Popen(
            [sys.executable, str(HOST), *launcher, str(self.root / "workspace")],
            env={**os.environ, "PYTHONPATH": str(IMPORT_ROOT)},
            stdout=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        self.addCleanup(host.wait)
        self.addCleanup(host.kill)
        return host

    def wait_until_held(self, host):
        deadline = time.monotonic() + READY_TIMEOUT
        while not (self.root / "ready").exists():
            self.assertIsNone(host.poll(), "the host ended before the provider was ready")
            self.assertLess(time.monotonic(), deadline, "the provider never held its lock")
            time.sleep(0.05)

    def test_sigint_to_the_host_group_settles_the_session_cancelled(self):
        host = self.start_host()
        self.wait_until_held(host)
        # Only the host receives the signal, and the provider still holds its lock.
        provider = int((self.root / "provider.pid").read_text())
        self.assertNotEqual(os.getpgid(provider), os.getpgid(host.pid))
        with (self.root / "lock").open("r+b") as stream, self.assertRaises(OSError) as held:
            lock_byte(stream)
        self.assertIn(held.exception.errno, (errno.EACCES, errno.EAGAIN))
        os.killpg(host.pid, signal.SIGINT)
        output, _ = host.communicate(timeout=READY_TIMEOUT)
        self.assertEqual(
            json.loads(output),
            {
                "status": "cancelled",
                "error_code": "cancelled",
                "handler_unchanged": True,
                "keyboard_interrupt": True,
                "handler_restored": True,
            },
        )
        with (self.root / "lock").open("r+b") as stream:
            lock_byte(stream)  # Raises while the provider still holds the lock.


if __name__ == "__main__":
    unittest.main()
