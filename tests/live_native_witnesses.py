"""Exercise the IPC witness window against the real macOS unified log."""

import os
import subprocess
import unittest

import live_native as native


# Dedicated host check: allow delayed log ingestion without widening live-run budgets.
WITNESS_TIMEOUT = 60


class NativeIpcWitnessTest(unittest.TestCase):
    def test_native_ipc_window_observes_both_witnesses(self):
        window = native.begin_ipc()
        self.assertEqual(native.observe_ipc(window, os.getpid(), probe_timeout=WITNESS_TIMEOUT), (frozenset(), False))

    def test_native_log_queries_collect_denial_and_refresh(self):
        window = native.begin_ipc()
        with subprocess.Popen(
            ["/usr/bin/logger", "-t", "agent-subprocess-live"],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ) as logger:
            pid = logger.pid
            logger.communicate(
                f"Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd\n"
                "refresh token requested\n".encode(), timeout=3,
            )
            self.assertEqual(logger.returncode, 0)
        self.assertEqual(
            native.observe_ipc(window, pid, logger_fixture=True, probe_timeout=WITNESS_TIMEOUT),
            (frozenset({"com.apple.securityd"}), True),
        )


if __name__ == "__main__":
    result = unittest.main(verbosity=2, exit=False).result
    raise SystemExit(0 if result.wasSuccessful() and result.testsRun == 2 and not result.skipped else 1)
