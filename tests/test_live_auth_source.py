"""Opt-in checks of the authentication source on a signed-in subscription.

AGENT_SUBPROCESS_LIVE_AUTH_SOURCE=1 enables the rows. The chat and configured
rows also need AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE, a scratch workspace that
both CLIs already trust. Rows print statuses and categories only.
"""

import asyncio
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

from agent_subprocess import AppToolsConfig, Client, Prompt, RunRequest, SessionRequest

MODELS = {"claude": {"model": "haiku"}, "codex": {"model": "gpt-6-luna", "effort": "low"}}
READY = "Reply READY without tools."


@unittest.skipUnless(os.environ.get("AGENT_SUBPROCESS_LIVE_AUTH_SOURCE") == "1", "live auth probe")
class LiveAuthSourceTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.client = Client()

    def workspace(self):
        cwd = os.environ.get("AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE")
        if not cwd:
            self.skipTest("requires a pre-trusted scratch workspace")
        return cwd

    def app_tools(self):
        fixture = str(Path(__file__).with_name("_live_app_tools_fixture.py").resolve())
        arguments = (fixture, "server", str(self.root / "calls"), "normal")
        return {"permissions": "app_tools",
                "app_tools": AppToolsConfig(sys.executable, arguments, allowed_tools=("ping",))}

    async def run_row(self, provider, cwd, prompt=READY, **settings):
        request = RunRequest(provider, cwd, Prompt.text(prompt), **MODELS[provider], **settings)
        async with asyncio.timeout(180):
            result = await self.client.run(request)
        self.report(f"run {settings.get('permissions', 'prompt_only')}", result)
        self.assertEqual((result.status, result.auth_source), ("succeeded", "subscription"))

    async def session_row(self, provider, cwd, expected, prompt=READY, **settings):
        request = SessionRequest(provider, cwd, session="ephemeral", **MODELS[provider], **settings)
        async with asyncio.timeout(180), await self.client.open_session(request) as session:
            self.assertEqual((await session.send(prompt)).outcome, "accepted")
            outcomes = []
            async for event in session.events():
                if event.kind == "turn_finished":
                    outcomes.append(event.outcome)
                    await session.close()
                elif event.kind == "finished":
                    result = event.result
        self.report(f"session {settings.get('permissions', 'user_cli')}", result)
        self.assertEqual(outcomes, ["completed"])
        self.assertEqual((result.status, result.auth_source), ("closed", expected))

    def report(self, row, result):
        print(result.provider, row, result.status, result.error and result.error.code, result.auth_source)

    async def test_inventory(self):
        for info in await self.client.list_providers():
            print(info.provider, "inventory", info.compatible, info.auth_source)
            self.assertEqual(info.auth_source, "subscription")

    async def test_restricted_runs(self):
        for provider in MODELS:
            with self.subTest(provider=provider):
                await self.run_row(provider, self.root)

    async def test_configured_runs(self):
        for provider in MODELS:
            with self.subTest(provider=provider):
                await self.run_row(provider, self.workspace(), permissions="user_cli", workspace_trusted=True)

    async def test_claude_app_only_run(self):
        await self.run_row("claude", self.root, "Call ping once.", **self.app_tools())

    async def test_claude_app_only_session(self):
        await self.session_row("claude", self.root, "subscription", "Call ping once.", **self.app_tools())

    async def test_codex_chat(self):
        await self.session_row("codex", self.workspace(), "subscription", workspace_trusted=True)

    async def test_claude_chat_reports_no_source(self):
        await self.session_row("claude", self.workspace(), None, workspace_trusted=True)
