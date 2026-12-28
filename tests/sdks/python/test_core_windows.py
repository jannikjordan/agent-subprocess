"""Windows: the watchdog kill ends a core whose own cleanup fails, and the job ends its tree.

The debug core runs a fake Codex whose leader and grandchild each hold a
lock. `AGENT_SUBPROCESS_CORE_TEST_CLEANUP_FAULT` makes the core's ordinary
termination fail for longer than the watchdog, so no `finished` comes after
the cancel. Both locks must be held right before the watchdog expires, and
both must be released soon after the SDK kills the core at expiry.
"""

import asyncio
import os
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import debug_core, needs_debug_core
from _process_fixture import lock_held
from _scenarios import READ_PROMPT, codex_scenario, install_fake, workspace_directory
from agent_subprocess import Prompt, RunRequest
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import core_transport as _core_transport

CLEANUP_FAULT = "AGENT_SUBPROCESS_CORE_TEST_CLEANUP_FAULT"
WATCHDOG = 5.0
# Far longer than the watchdog: the core cannot clean up on its own in time.
FAULT_MS = 120_000
LOCKS = ("leader.lock", "grandchild.lock")
READY_BOUND = 60.0
RELEASE_BOUND = 10.0
# TerminateProcess(1), the SDK's kill.
KILLED = 1


class Trace:
    """Records transport events; at expiry, before the SDK acts, it checks the locks."""

    def __init__(self, root: Path):
        self.root = root
        self.records: list[tuple[str, float, dict]] = []
        self.held_at_expiry: dict[str, bool] = {}
        self.exited = asyncio.Event()

    def record(self, event: str, **detail) -> None:
        if event == "expired":
            # `_evaluate` tells the trace before it closes pipes or kills.
            self.held_at_expiry = {lock: lock_held(self.root / lock) for lock in LOCKS}
        if event == "exit":
            self.exited.set()
        self.records.append((event, time.monotonic(), detail))

    async def frame(self, line) -> None:
        pass

    def first(self, event: str):
        return next(((at, detail) for name, at, detail in self.records if name == event), None)


@unittest.skipUnless(os.name == "nt", "only Windows kills the core at watchdog expiry")
class WatchdogKillTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temporary = workspace_directory(ignore_cleanup_errors=True)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()

    @needs_debug_core
    async def test_the_watchdog_kill_releases_a_tree_whose_cleanup_fails(self):
        core = debug_core()
        scenario = codex_scenario(
            READ_PROMPT,
            {"hold_lock": "leader.lock"},
            {
                "spawn": {
                    "steps": [
                        {"hold_lock": "grandchild.lock"},
                        {"touch": "grandchild.started"},
                        {"sleep_ms": 60_000},
                    ]
                }
            },
            {"wait_for_file": "grandchild.started"},
            {"emit": {"type": "turn.started"}},
            {"sleep_ms": 60_000},
        )
        executable = install_fake(self.root, "codex", scenario)
        request = RunRequest("codex", self.root / "workspace", Prompt.text("Synthetic."), deadline_seconds=60)
        operation = _requests.RunOperation("run-windows-kill", request, executable, tags_fit=None)
        trace = Trace(self.root)
        events = []
        with patch.dict(os.environ, {CLEANUP_FAULT: f"run:{FAULT_MS}"}):
            transport = _core_transport.CoreTransport(
                core, operation, events.append, watchdog_seconds=WATCHDOG, trace=trace
            )
            self.addAsyncCleanup(self.stop, transport)
            # The core inherits the environment when it starts.
            spawned = await self.eventually(lambda: trace.first("spawn") is not None)
        self.assertTrue(spawned, "the core never started")
        held = await self.eventually(lambda: all(lock_held(self.root / lock) for lock in LOCKS))
        self.assertTrue(held, "the provider tree never held both locks")
        transport.cancel()
        finished = await asyncio.wait_for(transport.result(), WATCHDOG + READY_BOUND)
        self.assertEqual((finished.result.status, finished.result.error.code), ("failed", "core_error"))
        self.assertEqual(trace.first("settle")[1]["at"], "expiry")
        self.assertEqual(trace.first("armed")[1]["by"], "cancel")
        self.assertEqual(trace.held_at_expiry, dict.fromkeys(LOCKS, True), "a lock was gone before expiry")
        kill = trace.first("kill")
        self.assertIsNotNone(kill, "the SDK did not kill the core at expiry")
        self.assertGreaterEqual(kill[0], trace.first("expired")[0])
        await asyncio.wait_for(trace.exited.wait(), RELEASE_BOUND)
        self.assertEqual(trace.first("exit")[1]["code"], KILLED)
        released = await self.eventually(
            lambda: not any(lock_held(self.root / lock) for lock in LOCKS),
            bound=kill[0] + RELEASE_BOUND - time.monotonic(),
        )
        # A late wake can observe the release after the bound; its time decides.
        self.assertTrue(
            released and released - kill[0] <= RELEASE_BOUND,
            "the job did not end the provider tree within 10 s of the kill",
        )
        await asyncio.wait_for(transport.closed(), RELEASE_BOUND)

    @staticmethod
    async def eventually(condition, bound: float = READY_BOUND) -> float | None:
        """When `condition` was first seen true, or None once `bound` ran out."""
        give_up = time.monotonic() + bound
        while True:
            if condition():
                return time.monotonic()  # taken after the check, so never early
            if time.monotonic() > give_up:
                return None
            await asyncio.sleep(0.05)

    async def stop(self, transport) -> None:
        """End the core on any path, so a failed test leaves no process behind."""
        if transport._process is not None:
            transport._kill("test cleanup")
            await asyncio.wait_for(asyncio.shield(transport._exited), RELEASE_BOUND)
        await asyncio.wait({transport._task}, timeout=RELEASE_BOUND)


if __name__ == "__main__":
    unittest.main()
