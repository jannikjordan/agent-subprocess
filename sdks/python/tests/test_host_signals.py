"""Ctrl-C reaches the application and settles its session as cancelled (POSIX)."""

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
from _process_fixture import lock_byte
from _scenarios import READ_PROMPT, codex_scenario, install_codex

HOST = Path(__file__).with_name("_sigint_host.py")
PACKAGE_PARENT = Path(agent_subprocess.__file__).resolve().parents[1]
READY_TIMEOUT = 30


@unittest.skipUnless(os.name == "posix", "terminal Ctrl-C is process-group based on POSIX")
class HostSigintTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()

    def start_host(self):
        # The provider holds its lock, then signals readiness and waits to be stopped.
        scenario = codex_scenario(
            READ_PROMPT, {"hold_lock": "lock"}, {"touch": "ready"}, {"sleep_ms": 60_000}
        )
        launcher = install_codex(self.root, scenario)
        # A new session makes the host its own process group, as a terminal job.
        host = subprocess.Popen(
            [sys.executable, str(HOST), *launcher, str(self.root / "workspace")],
            env={**os.environ, "PYTHONPATH": str(PACKAGE_PARENT)},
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
