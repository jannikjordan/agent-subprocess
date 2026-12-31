"""Opt-in check of a Claude run with a real API key. It costs money.

AGENT_SUBPROCESS_LIVE_API_KEY holds the key; without it the rows are skipped.
The variable leaves this process when the module loads, so no core or CLI
inherits it and the key lies in no file. Two short Haiku prompts are sent, and
one with a made-up key that the provider refuses. A prompt_only run takes no
turn limit, so the prompts and the deadline bound the cost. Rows print statuses,
categories and the reported cost only.
"""

import asyncio
import dataclasses
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from agent_subprocess import ApiKeyAuth, Client, Prompt, RunRequest

KEY = os.environ.pop("AGENT_SUBPROCESS_LIVE_API_KEY", "").strip()
MADE_UP = "made-up-api-key-that-the-provider-refuses"


@unittest.skipUnless(KEY, "live API key check")
class LiveApiKeyTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    async def run_row(self, row, key=KEY, **settings):
        request = RunRequest("claude", self.root, Prompt.text("Reply READY."), model="haiku",
                             auth=ApiKeyAuth(key), deadline_seconds=60, **settings)
        async with asyncio.timeout(90):
            result = await Client().run(request)
        print(row, result.status, result.error and result.error.code, result.auth_source, result.usage_summary)
        # `repr` leaves texts out. The message is fixed: a failure must not print the key.
        shown = json.dumps(dataclasses.asdict(result), default=repr)
        self.assertFalse(key in shown, "the result carries the key")
        return result

    def assert_answered(self, result):
        self.assertEqual((result.status, result.auth_source, result.usage_readings), ("succeeded", "api_key", ()))

    async def test_a_persistent_run_and_its_resume(self):
        first = await self.run_row("run", session="persistent")
        self.assert_answered(first)
        self.assert_answered(await self.run_row(
            "resume", session="persistent", resume_session_id=first.native_session_id))

    async def test_a_made_up_key_is_refused(self):
        result = await self.run_row("made-up key", key=MADE_UP)
        self.assertEqual((result.status, result.error and result.error.code), ("failed", "credentials_refused"))


if __name__ == "__main__":
    unittest.main()
