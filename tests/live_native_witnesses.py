"""Exercise the IPC witness window against the real macOS unified log."""

import os
import subprocess
import unittest

import live_native as native


# Dedicated host check budget, including subscription and reaping.
WITNESS_TIMEOUT = 60


class NativeIpcWitnessTest(unittest.TestCase):
    def test_native_ipc_window_observes_both_witnesses(self):
        with native.ipc_stream(probe_timeout=WITNESS_TIMEOUT) as window:
            self.assertEqual(window.observe(os.getpid()), (frozenset(), False))

    def test_native_log_stream_collects_denial_and_refresh(self):
        with native.ipc_stream(logger_fixture=True, probe_timeout=WITNESS_TIMEOUT) as window:
            with subprocess.Popen(
                ["/usr/bin/logger", "-t", "agent-subprocess-live"],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            ) as logger:
                pid = logger.pid
                logger.communicate(
                    f"{window.marker}:evidence Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd\n"
                    f"{window.marker}:evidence refresh token requested\n".encode(), timeout=3,
                )
                self.assertEqual(logger.returncode, 0)
            self.assertEqual(
                window.observe(pid),
                (frozenset({"com.apple.securityd"}), True),
            )


if __name__ == "__main__":
    result = unittest.main(verbosity=2, exit=False).result
    raise SystemExit(0 if result.wasSuccessful() and result.testsRun == 2 and not result.skipped else 1)
