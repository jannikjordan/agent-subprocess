"""Which terminal a provider can reach, by the way a host starts the core (POSIX).

Every test runs in a worker that owns a pty as its controlling terminal. The
Python SDK starts the core in its own session or group. An SDK that cannot do
that, such as one for .NET, starts it as a plain child; `plain_child` does the
same here and follows the contract in docs/protocol/transport.md.
"""

import asyncio
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

import test_host_auth
import test_native_sessions as native
from _binaries import fake_cli, needs_debug_core, real_core
from _scenarios import (
    ANSWER, READ_PROMPT, ScopedCoreTestMixin, codex_scenario, install_sidecar, launches, workspace_directory,
)
from agent_subprocess import (
    AuthFinished, AuthStarted, AuthTerminalStarted, Client, Prompt, RunRequest, SessionFinished, SessionRequest, SessionState,
)
from agent_subprocess._transport import core_process as _process

INHERIT_TERMINAL = "AGENT_SUBPROCESS_CORE_INHERIT_TERMINAL"
NO_TERMINAL = "A foreground terminal with supported process containment is unavailable."
SIGNED_OUT = {"loggedIn": False, "authMethod": "none"}
SIGNED_IN = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}


# Moves itself to its own group and back, so that only a helper is left in the group
# named after its PID, then becomes the core. The helper ends with the launcher.
STUCK_IN_THE_HOST_GROUP = """
import os, sys
host = os.getpgrp()
end, hold = os.pipe()
core = os.fork()
if core == 0:
    os.close(hold)
    os.setpgid(0, 0)
    if os.fork() == 0:
        os.read(end, 1)
        os._exit(0)
    os.setpgid(0, host)
    os.execv(sys.argv[1], sys.argv[1:])
sys.exit(os.waitstatus_to_exitcode(os.waitpid(core, 0)[1]))
"""


def plain_child(core, *, inherit_terminal=False):
    """Start the core in the host's own session and group, as an SDK for another language may."""
    environment = {key: value for key, value in os.environ.items() if key != INHERIT_TERMINAL}
    if inherit_terminal:
        environment[INHERIT_TERMINAL] = "1"
    popen = subprocess.Popen(
        [str(core)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        bufsize=0, env=environment,
    )
    return popen, (popen.stdin, popen.stdout, popen.stderr)


def record_terminal(executable, scenario):
    """Install a fake CLI at `executable` that first records the terminal it can reach."""
    recorder = Path(__file__).with_name("_terminal_recorder.py").read_text("utf-8")
    executable.write_text(f"#!{sys.executable} -I\n{recorder}", "utf-8")
    executable.chmod(0o700)
    install_sidecar(
        fake_cli(), executable.with_name(executable.name + ".fake"),
        {"record_env": [INHERIT_TERMINAL], **scenario}, f"{executable.name}.observations.jsonl",
    )


def terminal_records(executable):
    """What each launch of a recording fake saw, in order."""
    text = executable.with_name(executable.name + ".terminal.jsonl").read_text("utf-8")
    return [json.loads(line) for line in text.splitlines()]


@needs_debug_core
@unittest.skipIf(os.name == "nt", "sessions and controlling terminals are POSIX notions")
class CoreTerminalTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    run_in_test_terminal = test_host_auth.HostAuthTest.run_in_test_terminal

    async def asyncSetUp(self):
        await super().asyncSetUp()
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.workspace = self.root / "workspace"
        self.homes = {"CODEX_HOME": self.root / "codex-home", "CLAUDE_CONFIG_DIR": self.root / "claude-config"}
        for directory in (self.workspace, *self.homes.values()):
            directory.mkdir()
        self.enterContext(patch.dict(os.environ, {
            **{name: str(home) for name, home in self.homes.items()},
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))

    def client(self, **scenarios):
        """A client whose providers record their terminal afresh; an unnamed provider is missing."""
        self.executables = {name: self.root / name for name in ("claude", "codex")}
        for records in self.root.glob("*.jsonl"):
            records.unlink()
        for name, scenario in scenarios.items():
            record_terminal(self.executables[name], scenario)
        return Client(executables=self.executables)

    def claude(self, account=SIGNED_OUT, **scenario):
        return {"version": "2.1.352 (Claude Code)", "account": {"report_config_dir": True, "result": account}, **scenario}

    def plain_core(self):
        self.enterContext(patch.object(_process, "_spawn_core", plain_child))

    def assert_records(self, provider, kinds, *, session, terminal):
        """Every launch leads its own group in `session` and reaches `terminal` or none.

        `session` is the expected session ID, or None for the core's own.
        """
        executable = self.executables[provider]
        launched = launches(self.root, provider)
        self.assertLessEqual(kinds, {entry["kind"] for entry in launched})
        self.assertEqual({entry["env"][INHERIT_TERMINAL] for entry in launched}, {None})
        records = terminal_records(executable)
        self.assertEqual(len(records), len(launched))
        for record in records:
            with self.subTest(provider=provider, argv=record["argv"]):
                self.assertEqual((record["terminal"], record["terminal_after_pty"]), (terminal, terminal))
                self.assertEqual(record["group"], record["pid"])
                self.assertEqual(record["session"], record["parent"] if session is None else session)

    async def run_codex(self):
        client = self.client(codex=codex_scenario(READ_PROMPT, *ANSWER))
        request = RunRequest("codex", self.workspace, Prompt.text("Synthetic."), deadline_seconds=15)
        result = await client.run(request)
        self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
        self.assert_records("codex", {"help", "account", "run"}, session=None, terminal=False)

    async def inventory_finds_a_terminal(self):
        client = self.client(claude=self.claude())
        _, claude = await client.list_providers(operation="auth")
        self.assertEqual(claude.auth_status, "signed_out", claude)
        route = next(item for item in claude.feature_status(operation="auth") if item.name == "terminal_sign_in")
        # Without live evidence for this system the route stays unavailable for another reason.
        return route.message != NO_TERMINAL

    async def test_a_run_from_a_plain_child_has_no_terminal(self):
        if await self.run_in_test_terminal():
            return
        self.plain_core()
        await self.run_codex()

    async def test_chats_from_a_plain_child_have_no_terminal(self):
        if await self.run_in_test_terminal():
            return
        self.plain_core()
        workspace, home = self.workspace, self.homes["CODEX_HOME"]
        scenarios = {
            "claude": native.claude_scenario(workspace, "manual"),
            "codex": native.codex_scenario(
                workspace, *native.codex_preflight(home), *native.codex_config(workspace, 3, "trusted"),
                *native.codex_open(workspace, native.codex_opened(workspace), resume=False, mode="ask"),
                *native.codex_ready(workspace),
            ),
        }
        for provider, scenario in scenarios.items():
            with self.subTest(provider=provider):
                client = self.client(**{provider: scenario})
                async with asyncio.timeout(10):
                    async with await client.open_session(SessionRequest(
                        provider, workspace, model=native.MODELS[provider], effort="low", workspace_trusted=True,
                    )) as session:
                        kinds = []
                        async for event in session.events():
                            kinds.append(type(event))
                            if isinstance(event, SessionState):
                                await session.close()
                            if isinstance(event, SessionFinished):
                                self.assertEqual(event.result.status, "closed", event)
                self.assertIn(SessionState, kinds)
                self.assert_records(provider, {"session"}, session=None, terminal=False)

    async def test_terminal_sign_in_from_a_plain_child_uses_the_terminal(self):
        if await self.run_in_test_terminal():
            return
        self.plain_core()
        client = self.client(claude=self.claude(login={
            "before": [{"change_terminal_mode": True}, {"stdout": "fake-terminal-challenge\n"}],
            "next_account": {"report_config_dir": True, "result": SIGNED_IN},
        }))
        async with client.start_sign_in("claude", method="terminal", deadline_seconds=10) as sign_in:
            events = [event async for event in sign_in.events()]
            result = await sign_in.wait()
        # The worker compares the terminal's modes and foreground group afterwards.
        self.assertEqual([type(event) for event in events], [AuthStarted, AuthTerminalStarted, AuthFinished])
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_in_eligible"))
        self.assert_records("claude", {"login", "account"}, session=os.getsid(0), terminal=True)

    async def test_the_sign_in_inventory_of_a_plain_child_needs_the_variable(self):
        if await self.run_in_test_terminal():
            return
        self.plain_core()
        self.assertTrue(await self.inventory_finds_a_terminal())
        self.assert_records("claude", {"account"}, session=os.getsid(0), terminal=True)
        with patch.object(_process, "_spawn_core", lambda core, **_: plain_child(core)):
            self.assertFalse(await self.inventory_finds_a_terminal())
        self.assert_records("claude", {"account"}, session=None, terminal=False)

    async def test_the_python_start_modes_decide_the_session(self):
        # The values are the same with a core that never called setsid.
        if await self.run_in_test_terminal():
            return
        # A host's variable changes neither mode: the core leads a group already.
        for value in (None, "1"):
            with self.subTest(variable=value), patch.dict(os.environ, {INHERIT_TERMINAL: value} if value else {}):
                await self.run_codex()
                self.assertTrue(await self.inventory_finds_a_terminal())
                self.assert_records("claude", {"account"}, session=os.getsid(0), terminal=True)

    async def test_a_core_that_cannot_leave_the_host_group_exits_before_hello(self):
        # setsid also gives EPERM here, although the core leads nothing.
        process = await asyncio.create_subprocess_exec(
            sys.executable, "-c", STUCK_IN_THE_HOST_GROUP, str(real_core()),
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        output = await asyncio.wait_for(process.communicate(), 10)
        self.assertEqual((process.returncode, *output), (70, b"", b""))


if __name__ == "__main__":
    unittest.main()
