"""Prove that the installed package delegates both operations to its own core.

The release smoke runs this against the installed platform wheel with no
override, so the core is the one in the package data. Elsewhere it runs
against the core the test binaries resolve.
"""

import importlib.metadata
import os
import tempfile
import tomllib
import unittest
from pathlib import Path

import agent_subprocess
from _binaries import DEBUG_CORE_VARIABLE, EXPECT_CORE, fake_cli, real_core
from _repository import REPOSITORY
from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_fake, launches
from agent_subprocess import Client, Prompt, RunRequest

CLAUDE = {
    "version": "2.1.330 (Claude Code)",
    "account": {
        "result": {
            "loggedIn": True,
            "authMethod": "claude.ai",
            "apiProvider": "firstParty",
            "subscriptionType": "max",
        }
    },
}


def package_version() -> str:
    """The version the core must report: the installed one, or the checkout's."""
    if EXPECT_CORE:
        return importlib.metadata.version("agent-subprocess")
    metadata = (REPOSITORY / "sdks/python/pyproject.toml").read_text("utf-8")
    return tomllib.loads(metadata)["project"]["version"]


class DelegationTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        fake_cli()
        cls.core = real_core()
        if EXPECT_CORE:
            package = Path(agent_subprocess.__file__).resolve().parent
            if DEBUG_CORE_VARIABLE in os.environ or cls.core.parent != package / "_core":
                raise RuntimeError("The release smoke must test the installed package's own core.")
            if package.is_relative_to(REPOSITORY / "sdks"):
                raise RuntimeError("The release smoke must import the installed package.")

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def client(self, **scenarios: dict) -> Client:
        return Client(
            executables={
                name: install_fake(self.root, name, scenario)
                for name, scenario in scenarios.items()
            }
        )

    def hello(self, logs) -> int:
        """The core PID of the operation's single `hello` record."""
        (record,) = [entry for entry in logs.records if hasattr(entry, "core_pid")]
        self.assertEqual((record.protocol, record.core_version), (1, package_version()))
        self.assertTrue(os.path.samefile(record.core_path, self.core), record.core_path)
        return record.core_pid

    def assert_started_by_the_core(self, provider: str, core_pid: int, kinds: set[str]) -> None:
        invocations = launches(self.root, provider)
        self.assertLessEqual(kinds, {entry["kind"] for entry in invocations})
        for entry in invocations:
            self.assertEqual(entry["ppid"], core_pid, entry["kind"])
            self.assertTrue(os.path.samefile(entry["parent_exe"], self.core), entry["parent_exe"])

    async def test_a_run_is_delegated(self):
        client = self.client(codex=codex_scenario(READ_PROMPT, *ANSWER))
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=30)
        with self.assertLogs("agent_subprocess", "DEBUG") as logs:
            result = await client.run(request)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
        self.assert_started_by_the_core("codex", self.hello(logs), {"help", "account", "run"})

    async def test_an_inventory_is_delegated(self):
        client = self.client(codex=codex_scenario(), claude=CLAUDE)
        with self.assertLogs("agent_subprocess", "DEBUG") as logs:
            entries = await client.list_providers()
        self.assertEqual(
            [(entry.provider, entry.error) for entry in entries],
            [("codex", None), ("claude", None)],
        )
        core_pid = self.hello(logs)
        for provider in ("codex", "claude"):
            self.assert_started_by_the_core(provider, core_pid, {"version", "help", "account"})


if __name__ == "__main__":
    unittest.main()
