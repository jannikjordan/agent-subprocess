"""`Client.compact()` through the core, against the fake CLI."""

import asyncio
import json
import os
import sys
import tempfile
import unittest
import uuid
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _repository import CURRENT
from _scenarios import install_sidecar, read_observations, workspace_directory
from agent_subprocess import Client, CompactResult, _protocol_frames
from agent_subprocess._codec.errors import WireError
from agent_subprocess._codec.inbound import InboundFrames

ACCOUNT = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"}
FLAGS = {"disableAllHooks": True, "disableClaudeAiConnectors": True, "fastMode": False}
NOTHING = "Not enough messages to compact."


def command_only(step: dict) -> dict:
    return {**step, "as_command": True}


def script(session: str, *, failed: bool = False, commands: list | None = None) -> list:
    """What a resumed Claude reads and sends while it compacts."""
    def asked(subtype: str, reply: dict) -> list:
        return [
            {"expect": {"type": "control_request", "request": {"subtype": subtype}}, "capture": {"id": "/request_id"}},
            {"send": {"type": "control_response", "response": {
                "request_id": {"$var": "id"}, "subtype": "success", "response": reply}}},
        ]

    def record(subtype: str, mark: str, **more) -> dict:
        return {"send": {"type": "system", "subtype": subtype, "uuid": mark, "session_id": session, **more}}

    def reported(state: str) -> dict:
        return {"send": {"type": "command_lifecycle", "command_uuid": {"$var": "prompt"}, "state": state,
                         "session_id": session}}

    init = record("init", "init", model="claude-haiku-synthetic", tools=[], mcp_servers=[], apiKeySource="none",
                  permissionMode="dontAsk", slash_commands=["compact"], skills=[], agents=["general-purpose"],
                  plugins=[])
    outcome = {"compact_result": "failed", "compact_error": NOTHING} if failed else {"compact_result": "success"}
    boundary = [] if failed else [record("compact_boundary", "bound", compact_metadata={"trigger": "manual"})]
    # The fake CLI runs the command, or answers it with a model turn, as the real one does.
    result = {"type": "result", "subtype": "success", "is_error": False, "session_id": session,
              "num_turns": {"$var": "turns"},
              "result": "", "user_message_uuid": {"$var": "prompt"}}
    return [
        *asked("initialize", {"commands": commands or [{"name": "compact", "builtin": True}],
                              "agents": [{"name": "general-purpose"}]}),
        *asked("get_settings", {"effective": FLAGS, "sources": [{"source": "flagSettings", "settings": FLAGS}]}),
        *asked("mcp_status", {"mcpServers": []}),
        {"expect": {"type": "user"}, "command": "/compact", "capture": {"prompt": "/uuid"}},
        reported("queued"), reported("started"),
        *map(command_only, [record("status", "start", status="compacting"), record("status", "done", **outcome)]),
        init, *map(command_only, boundary),
        {"send": result}, reported("completed"),
    ]


class Compact(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        real_core()
        self.folder = Path(self.enterContext(workspace_directory())).resolve()
        self.workspace, self.store = self.folder / "workspace", self.folder / "store"
        self.workspace.mkdir()
        self.store.mkdir(mode=0o700)
        self.launcher = self.folder / ("claude.exe" if os.name == "nt" else "claude")
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.store)}))
        # A chat of its own per test, so that no writer claim is shared.
        self.session = str(uuid.uuid4())

    def install(self, steps: list) -> Client:
        install_sidecar(fake_cli(), self.launcher, {
            "version": "2.1.358 (Claude Code)",
            "account": {"result": {**ACCOUNT, "configDirectory": str(self.store)}},
            "session": {"script": steps},
        }, "observations.jsonl")
        return Client(executables={"claude": str(self.launcher)})

    async def compact(self, client: Client, **more) -> CompactResult:
        return await client.compact("claude", self.session, cwd=self.workspace, **more)

    def observed(self) -> list[dict]:
        return read_observations(self.folder / "observations.jsonl")

    async def test_a_proven_compaction_succeeds(self):
        result = await self.compact(self.install(script(self.session)))
        self.assertEqual(result, CompactResult("claude", "succeeded"), result.error and result.error.message)
        launched = [row["argv"] for row in self.observed()
                    if row.get("kind") == "session" and "argv" in row and "--help" not in row["argv"]]
        self.assertNotIn("--disable-slash-commands", launched[-1])
        self.assertIn(self.session, launched[-1])

    async def test_a_failure_hands_out_the_sentence_of_the_cli(self):
        result = await self.compact(self.install(script(self.session, failed=True)))
        self.assertEqual((result.status, result.error.code, result.message), ("failed", "provider_error", NOTHING))
        self.assertNotIn(NOTHING, repr(result))

    async def test_a_foreign_command_refuses_before_the_command(self):
        steps = script(self.session, commands=[{"name": "compact"}])
        result = await self.compact(self.install(steps), deadline_seconds=10)
        self.assertEqual((result.status, result.error.code, result.message), ("failed", "unsupported_setting", None))
        self.assertFalse([row for row in self.observed() if row.get("received", {}).get("type") == "user"])

    async def test_codex_is_refused(self):
        client = self.install(script(self.session))
        result = await client.compact("codex", self.session, cwd=self.workspace)
        self.assertEqual((result.provider, result.error.code), ("codex", "unsupported_setting"))
        self.assertIn("not offered for Codex yet", result.error.message)

    async def compacting(self) -> asyncio.Task:
        """A compaction that the CLI has been sent and does not finish."""
        steps = [*script(self.session)[:9], {"sleep_ms": 20_000}]
        task = asyncio.create_task(self.compact(self.install(steps)))
        async with asyncio.timeout(20):
            while not any(row.get("received", {}).get("type") == "user" for row in self.observed()):
                self.assertFalse(task.done(), task.done() and task.result())
                await asyncio.sleep(0.05)
        return task

    async def test_a_cancelled_caller_waits_for_the_core(self):
        task = await self.compacting()
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 10)

    async def test_a_second_cancel_stops_waiting_and_the_core_still_ends(self):
        task = await self.compacting()
        task.cancel()
        await asyncio.sleep(0)
        self.assertFalse(task.done(), "the first cancel waits for the core")
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 1)
        # Nothing is left holding the chat once the core has ended the process.
        # Another launcher: Windows keeps the first one until its process is gone.
        again = self.folder / "again"
        again.mkdir()
        self.launcher = again / self.launcher.name
        client = self.install(script(self.session))
        async with asyncio.timeout(20):
            while (result := await self.compact(client)).error and result.error.code == "session_busy":
                await asyncio.sleep(0.05)
        self.assertEqual(result.status, "succeeded", result.error)


class CompactionFrames(unittest.TestCase):
    """The result of a compaction as the core may not send it."""

    def finish(self, **result) -> None:
        frames = InboundFrames("run", "claude")
        frames.accept(json.dumps({"type": "hello", "protocol": 1, "core_version": "0.25.0",
                                  "features": list(CURRENT)}).encode())
        frames.accept(json.dumps({"type": "finished", "result": {
            "run_id": "run", "provider": "claude", **result}}).encode())

    def test_only_a_failure_carries_a_bounded_sentence(self):
        error = {"code": "provider_error", "message": "Claude did not compact the chat."}
        failed = {"status": "failed", "text": None, "error": error}
        self.finish(**failed, compact_message="é" * 2048)
        for bad in ({**failed, "compact_message": "é" * 2049}, {**failed, "compact_message": None},
                    {"status": "succeeded", "text": "", "error": None, "compact_message": NOTHING}):
            with self.subTest(bad=str(bad)[:80]), self.assertRaises(WireError):
                self.finish(**bad)

    def test_the_sentence_of_a_chat_event_has_the_same_bound(self):
        check = _protocol_frames.SESSION_DATA["compaction"]["message"].check
        self.assertTrue(check(None) and check("é" * 2048))
        self.assertFalse(check("é" * 2049))


class OlderCore(unittest.IsolatedAsyncioTestCase):
    """A core without the feature would refuse the frame without saying why."""

    @unittest.skipIf(os.name == "nt", "The stand-in core is a script.")
    async def test_it_is_refused_and_is_sent_nothing(self):
        with tempfile.TemporaryDirectory() as folder:
            core, seen = Path(folder, "core"), Path(folder, "seen")
            hello = {"type": "hello", "protocol": 1, "core_version": "0.25.0", "features": list(CURRENT)}
            core.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            f"print(json.dumps({hello!r}), flush=True)\n"
                            f"open({str(seen)!r}, 'a').write(sys.stdin.read())\n")
            core.chmod(0o700)
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(core)}):
                result = await Client().compact("claude", str(uuid.uuid4()), cwd=folder)
            self.assertEqual((result.status, result.error.code), ("failed", "unsupported_setting"), result)
            self.assertIn("offers no compact()", result.error.message)
            self.assertEqual(seen.read_text() if seen.exists() else "", "")


if __name__ == "__main__":
    unittest.main()
