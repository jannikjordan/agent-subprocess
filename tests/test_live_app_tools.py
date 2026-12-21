"""Opt-in Haiku checks on an enrolled app_tools qualification worker.

The supervisor supplies the external broker and witnesses in the manifest.
Ordinary test discovery skips this suite without the explicit manifest path.
"""

import asyncio
import json
import os
from pathlib import Path
import unittest

from agent_subprocess import AppToolsConfig, Client, Prompt, RunRequest

MANIFEST = os.environ.get("AGENT_SUBPROCESS_LIVE_APP_TOOLS")
REQUIRED_ROWS = {
    "app_only", "read", "grep", "glob", "mixed_native", "extra_inventory",
    "tool_exclusion", "settings_and_memory", "managed_policy", "active_invalidation",
    "app_denial", "startup_loss", "mid_call_loss", "late_drift", "transient_drift",
    "cancel_pending", "timeout_pending",
}


@unittest.skipUnless(MANIFEST, "requires an enrolled app_tools qualification worker")
class AppToolsQualification(unittest.IsolatedAsyncioTestCase):
    async def test_supervised_haiku_rows(self):
        manifest = json.loads(Path(MANIFEST).read_text(encoding="utf-8"))
        self.assertEqual(set(manifest["rows"]), REQUIRED_ROWS)
        executable = tuple(manifest["claude"])
        self.assertTrue(Path(executable[0]).is_absolute())
        client = Client(executables={"claude": executable})
        for name, row in manifest["rows"].items():
            with self.subTest(row=name):
                await self.check_row(client, row)

    async def check_row(self, client, row):
        self.assertTrue(Path(row["cwd"]).is_absolute())
        self.assertTrue(Path(row["server"]).is_absolute())
        native = tuple(row.get("native_tools", ()))
        witness_counts = row["witness_counts"]
        self.assertTrue(witness_counts, "each row requires an independent witness")
        for path in witness_counts:
            self.assertTrue(Path(path).is_absolute())
        before = {path: self.count(Path(path)) for path in witness_counts}
        cancellation = Path(row["cancel_at"]) if "cancel_at" in row else None
        if cancellation is not None:
            self.assertTrue(cancellation.is_absolute())
            cancellation_before = self.count(cancellation)
        phases = []
        inventories = []
        request = RunRequest(
            "claude",
            row["cwd"],
            Prompt.text(row["prompt"]),
            model="haiku",
            permissions="app_tools",
            host_policy_attested=True,
            deadline_seconds=row["deadline_seconds"],
            app_tools=AppToolsConfig(
                row["server"], row.get("args", ()),
                allowed_tools=row["allowed_tools"], native_tools=native,
            ),
        )

        async with client.start(request) as run:
            async def collect():
                async for event in run.events():
                    inventory = getattr(event, "tool_inventory", None)
                    if inventory is not None:
                        inventories.append(inventory)
                    tool = getattr(event, "app_tool", None)
                    if tool is not None:
                        phases.append([tool.name, tool.phase])

            if cancellation is not None:
                async with asyncio.TaskGroup() as group:
                    group.create_task(collect())
                    async with asyncio.timeout(request.deadline_seconds):
                        while self.count(cancellation) == cancellation_before:
                            await asyncio.sleep(0.02)
                    # The supervisor must revoke the app grant before publishing the marker.
                    await run.cancel()
            else:
                await collect()
            result = await run.wait()

        self.assertEqual(result.status, row["status"])
        self.assertEqual(result.error.code if result.error else None, row.get("error_code"))
        self.assertEqual(phases, row.get("phases", []))
        if row.get("full_inventory"):
            self.assertGreaterEqual(len(inventories), 2)
            self.assertIsNone(inventories[0].native_tools)
            self.assertEqual(set(result.tool_inventory.native_tools), set(native))
            server, = result.tool_inventory.mcp_servers
            self.assertEqual((server.name, server.status, server.source), ("app", "connected", "dynamic"))
            self.assertEqual(set(server.tools), set(row["allowed_tools"]))
        for path, expected in witness_counts.items():
            self.assertEqual(self.count(Path(path)) - before[path], expected, "witness count mismatch")

    @staticmethod
    def count(path):
        """Read a supervisor-owned numeric witness without logging its path or contents."""
        try:
            return int(path.read_text(encoding="ascii"))
        except FileNotFoundError:
            return 0
