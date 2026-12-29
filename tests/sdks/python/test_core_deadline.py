"""One deadline across the SDK and the real core: each side counts its own time once."""

import asyncio
import json
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _repository import RUNNER
from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_fake, wait_for_path, workspace_directory
from _transport_clock import TransportClock
from agent_subprocess import Client, Prompt, RunRequest
from agent_subprocess._transport import core_transport as _core_transport

BOUND = RUNNER["reap_bound_seconds"]
DELAY = 0.5
# Even if the runner uses the whole real-time bound, the fake can answer
# within the budget the SDK hands the real core.
DEADLINE = BOUND + DELAY


class SharedDeadlineTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        fake_cli()  # builds outside the timed run
        real_core()

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    async def test_a_delay_before_hello_is_read_does_not_shorten_the_run(self):
        steps = (READ_PROMPT, {"touch": "ready"}, {"wait_for_file": "go", "timeout_ms": 20000}, *ANSWER)
        client = Client(executables={"codex": install_fake(self.root, "codex", codex_scenario(*steps))})
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=DEADLINE)
        budgets = []
        watched = {}
        create = _core_transport.CoreTransport.__init__

        def clocked(transport, *args, **kwargs):
            """Take the transport over before it reads the hello, which `start` now waits for."""
            create(transport, *args, **kwargs)
            # Use an epoch where subtracting the two timestamps rounds the budget.
            transport._started = 502.3
            clock = TransportClock(transport)
            chunk, write = transport._chunk, transport._write

            async def delay_hello():
                data = await chunk()
                if not watched.setdefault("delayed", False):
                    watched["delayed"] = True
                    clock.now += DELAY
                return data

            def observe_write(frame):
                sent = json.loads(frame)
                if sent["type"] == "run":
                    budgets.append(sent["deadline_seconds"])
                write(frame)

            transport._loop, transport._chunk, transport._write = clock, delay_hello, observe_write
            watched.update(transport=transport, clock=clock)

        with patch.object(_core_transport.CoreTransport, "__init__", clocked):
            async with asyncio.timeout(BOUND), client.start(request) as session:
                transport, clock = watched["transport"], watched["clock"]
                try:
                    self.assertTrue(await wait_for_path(self.root / "ready", BOUND), "the fake did not read its prompt")
                    self.assertFalse(session._result.done(), "the run settled before the fake was released")
                    # Permit the answer after a double charge would have expired the SDK deadline.
                    clock.now = transport._started + DEADLINE - DELAY / 2
                finally:
                    (self.root / "go").touch()
                result = await session.wait()
        self.assertEqual(len(budgets), 1)
        self.assertAlmostEqual(budgets[0], DEADLINE - DELAY, msg="the SDK must debit its startup once on the wire")
        self.assertGreater(clock.now - transport._started, DEADLINE - DELAY)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."), result.error)


if __name__ == "__main__":
    unittest.main()
