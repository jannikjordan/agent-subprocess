"""Validation outcomes the SDK kept through the cutover to the core.

Settings the wire cannot carry fail as `unsupported_setting`, as the Python
runtime reported them, and a session built directly still resolves a
relative program against the host's directory when its operation is
prepared, before the core sees it.
"""

import asyncio
import dataclasses
import sys
from contextlib import chdir

from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_sidecar, observations
from agent_subprocess import Session
from test_public_contract import _FakeCodexTest


class ValidationParityTest(_FakeCodexTest):
    async def assert_unsupported(self, request) -> None:
        result = await self.client(READ_PROMPT, *ANSWER).run(request)
        self.assertEqual((result.status, result.error.code), ("failed", "unsupported_setting"))
        self.assertEqual(observations(self.root), [], "a provider was launched")

    async def test_an_unknown_provider_is_an_unsupported_setting(self):
        for provider in ("gemini", None):
            with self.subTest(provider=provider):
                request = self.request()
                await self.assert_unsupported(dataclasses.replace(request, provider=provider))

    async def test_permissions_the_wire_cannot_carry_are_an_unsupported_setting(self):
        for permissions in (None, 7):
            with self.subTest(permissions=permissions):
                await self.assert_unsupported(self.request(permissions=permissions))

    def relative_launcher(self) -> str:
        name = "agent-codex.exe" if sys.platform == "win32" else "agent-codex"
        scenario = codex_scenario(READ_PROMPT, *ANSWER)
        install_sidecar(self.fake, self.root / name, scenario, "codex.observations.jsonl")
        return name

    async def first_run_in(self, directory, program: str):
        """Build a session elsewhere, then let its operation be prepared in `directory`."""
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir(exist_ok=True)
        with chdir(elsewhere):
            session = Session(self.request(), program)
        with chdir(directory):
            await asyncio.sleep(0)  # the session's task takes its first step here
        return await session.wait()

    async def test_a_session_resolves_a_relative_program_where_its_operation_runs(self):
        name = self.relative_launcher()
        result = await self.first_run_in(self.root, name)
        self.assertEqual((result.status, result.error), ("succeeded", None))

    async def test_a_session_with_a_missing_relative_program_reports_cli_missing(self):
        result = await self.first_run_in(self.root, "missing-codex")
        self.assertEqual((result.status, result.error.code), ("failed", "cli_missing"))
