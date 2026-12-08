"""One deadline across the SDK and the real core: each side counts its own time once."""

import asyncio
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_fake
from agent_subprocess import Client, Prompt, RunRequest, _core

DEADLINE = 4.0
# How long the SDK waits before it reads the chunk holding `hello`.
DELAY = 0.5
# The CLI answers this long before the caller's deadline: after the deadline
# would end if the delay were counted twice, well before the real one.
EARLY = 0.3


class SharedDeadlineTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        fake_cli()  # builds outside the timed run
        real_core()

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    async def test_a_delay_before_hello_is_read_does_not_shorten_the_run(self):
        steps = (READ_PROMPT, {"wait_for_file": "go", "timeout_ms": 20000}, *ANSWER)
        client = Client(executables={"codex": install_fake(self.root, "codex", codex_scenario(*steps))})
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=DEADLINE)
        chunk = _core.CoreTransport._chunk
        delayed = []

        async def slow_first_chunk(transport):
            if not delayed:
                delayed.append(True)
                await asyncio.sleep(DELAY)
            return await chunk(transport)

        async def answer_late(started):
            await asyncio.sleep(max(0.0, started + DEADLINE - EARLY - time.monotonic()))
            (self.root / "go").touch()

        started = time.monotonic()
        go = asyncio.create_task(answer_late(started))
        self.addAsyncCleanup(asyncio.wait_for, go, DEADLINE)
        with patch.object(_core.CoreTransport, "_chunk", slow_first_chunk):
            result = await client.run(request)
        elapsed = time.monotonic() - started
        self.assertEqual(delayed, [True], "the SDK never delayed its hello read")
        self.assertGreater(elapsed, DEADLINE - DELAY, "the run ended before a doubly counted delay would")
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."), result.error)


if __name__ == "__main__":
    unittest.main()
