"""Opt-in inventory probe. Set AGENT_SUBPROCESS_LIVE_AUTH_SOURCE=1 to run it."""

import os
import unittest

from agent_subprocess import Client


@unittest.skipUnless(os.environ.get("AGENT_SUBPROCESS_LIVE_AUTH_SOURCE") == "1", "live auth probe")
class LiveAuthSourceTest(unittest.IsolatedAsyncioTestCase):
    async def test_inventory_auth_source(self):
        providers = await Client().list_providers()
        for info in providers:
            print(info.provider, info.compatible, info.auth_source)
            self.assertIn(info.auth_source, (None, "subscription", "api_key"))
