"""The SDK starts exactly one process per operation, the resolved core, and nothing else.

A spy wraps every supported way this Python process can start a child:
`subprocess.Popen` (which `asyncio.create_subprocess_exec` and the event
loop's `subprocess_exec` use on every OS), `os.posix_spawn`,
`os.posix_spawnp` and `os.fork`. It counts distinct child PIDs, because one
launch can pass more than one of these boundaries.
"""

import os
import subprocess
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_fake, launches, workspace_directory
from agent_subprocess import Client, Prompt, RunRequest
from agent_subprocess._transport import locate as _locate

CLAUDE = {"version": "2.1.330 (Claude Code)"}


class LaunchSpy(ExitStack):
    """Maps each child PID started in this process to the executable it ran."""

    def __init__(self):
        super().__init__()
        self.children: dict[int, str] = {}

    def __enter__(self):
        super().__enter__()
        execute = subprocess.Popen._execute_child

        def popen(popen_self, args, executable, *rest, **options):
            execute(popen_self, args, executable, *rest, **options)
            self.children.setdefault(popen_self.pid, os.fspath(executable or args[0]))

        self.enter_context(patch.object(subprocess.Popen, "_execute_child", popen))
        for name in ("posix_spawn", "posix_spawnp"):
            if hasattr(os, name):
                self.enter_context(patch.object(os, name, self._spawn(getattr(os, name))))
        if hasattr(os, "fork"):
            fork = os.fork

            def forked():
                pid = fork()
                if pid:
                    self.children.setdefault(pid, "fork")
                return pid

            self.enter_context(patch.object(os, "fork", forked))
        return self

    def _spawn(self, spawn):
        def spawned(path, *rest, **options):
            pid = spawn(path, *rest, **options)
            self.children.setdefault(pid, os.fspath(path))
            return pid

        return spawned


class CoreOnlyLaunchTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        fake_cli()  # builds the binaries before any spy is active
        real_core()

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def assert_only_the_core(self, spy: LaunchSpy) -> None:
        (executable,) = spy.children.values()
        self.assertTrue(os.path.samefile(executable, _locate.resolve_core()), executable)

    async def test_a_run_starts_only_the_core(self):
        client = Client(executables={"codex": install_fake(self.root, "codex", codex_scenario(READ_PROMPT, *ANSWER))})
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=20)
        with LaunchSpy() as spy:
            result = await client.run(request)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
        self.assertIn("run", [entry["kind"] for entry in launches(self.root)])
        self.assert_only_the_core(spy)

    async def test_an_inventory_starts_only_the_core(self):
        scenarios = {"codex": codex_scenario(), "claude": CLAUDE}
        client = Client(executables={name: install_fake(self.root, name, scenario) for name, scenario in scenarios.items()})
        with LaunchSpy() as spy:
            entries = await client.list_providers()
        self.assertEqual([entry.provider for entry in entries], ["codex", "claude"])
        for provider in scenarios:
            self.assertTrue(launches(self.root, provider), f"{provider} was never probed")
        self.assert_only_the_core(spy)


if __name__ == "__main__":
    unittest.main()
