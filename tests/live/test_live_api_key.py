"""Opt-in check of a Claude run with a real API key. It costs money.

AGENT_SUBPROCESS_LIVE_API_KEY_FILE names a file that holds the key, one line;
without it the rows are skipped. Two short Haiku prompts are sent. A prompt_only
run takes no turn limit, so the prompts and the deadline bound the cost. Rows
print statuses, categories and the reported cost only.
"""

import asyncio
import dataclasses
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from agent_subprocess import ApiKeyAuth, Client, Prompt, RunRequest

KEY_FILE = os.environ.get("AGENT_SUBPROCESS_LIVE_API_KEY_FILE")


def read_key() -> str:
    return Path(KEY_FILE).read_text("utf-8").strip()


@unittest.skipUnless(KEY_FILE, "live API key check")
class LiveApiKeyTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    async def run_row(self, row, **settings):
        request = RunRequest("claude", self.root, Prompt.text("Reply READY."), model="haiku",
                             auth=ApiKeyAuth(read_key), deadline_seconds=60, **settings)
        async with asyncio.timeout(90):
            result = await Client().run(request)
        usage = result.usage_summary
        print(row, result.status, result.error and result.error.code, result.auth_source, usage)
        self.assertEqual((result.status, result.auth_source, result.usage_readings), ("succeeded", "api_key", ()))
        # `repr` leaves texts out. The message is fixed: a failure must not print the key.
        shown = json.dumps(dataclasses.asdict(result), default=repr)
        self.assertFalse(read_key() in shown, "the result carries the key")
        return result

    async def test_a_persistent_run_and_its_resume(self):
        first = await self.run_row("run", session="persistent")
        await self.run_row("resume", session="persistent", resume_session_id=first.native_session_id)


if __name__ == "__main__":
    unittest.main()
