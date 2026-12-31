"""The runs local calls only offers, through the public client and the real core.

Each client sets `local_only=True` and no other option, so the core judges the
frame the SDK really sends. The fake CLI answers the proof as Claude does and
reports the life of the prompt.
"""

import json
import os
import platform
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _rule_launches import _app_script
from _scenarios import install_sidecar, workspace_directory, write_scenario
from agent_subprocess import AppToolsConfig, Client, Prompt, RunRequest, ToolInventory

PROMPT = "Synthetic."
SESSION = "00000000-0000-4000-8000-0000000000aa"
SWITCHES = {"disableAllHooks": True, "disableClaudeAiConnectors": True, "fastMode": False,
            "disableRemoteControl": True, "disableAgentView": True, "disableDeepLinkRegistration": "disable",
            "env": {"CLAUDE_CODE_DISABLE_AGENT_VIEW": "1", "CLAUDE_CODE_DISABLE_CRON": "1"}}


def asked(subtype: str) -> dict:
    return {"expect": {"type": "control_request", "request": {"subtype": subtype}},
            "capture": {"id": "/request_id"}}


def answered(body: dict) -> dict:
    return {"send": {"type": "control_response", "response": {
        "request_id": {"$var": "id"}, "subtype": "success", "response": body}}}


def reported(state: str) -> dict:
    return {"send": {"type": "command_lifecycle", "command_uuid": {"$var": "prompt"}, "state": state,
                     "session_id": SESSION}}


INITIALIZE = {"remote_control_available": False, "commands": [], "agents": [{"name": "general-purpose"}],
              "account": {"apiProvider": "firstParty", "subscriptionType": "Claude Max"}}


def settings(**more) -> dict:
    """What `get_settings` answers when every switch is in force."""
    flags = {**SWITCHES, **more}
    return {"effective": flags, "sources": [{"source": "flagSettings", "settings": flags}],
            "remote_control_policy_lock_reason": "locked", "served_settings_state": "ineligible"}


def turn(script: list) -> list:
    """`script` with Claude's reports about the prompt around the turn."""
    steps = []
    for step in script:
        if step.get("expect", {}).get("type") == "user":
            steps += [{**step, "capture": {"prompt": "/uuid"}}, reported("queued"), reported("started")]
        else:
            steps.append(step)
            if step.get("send", {}).get("type") == "result":
                steps.append(reported("completed"))
    return steps


def plain(**flags) -> list:
    """A prompt_only or workspace_read run."""
    init = {"type": "system", "subtype": "init", "session_id": SESSION, "model": "claude-haiku-synthetic",
            "tools": [], "mcp_servers": [], "apiKeySource": "none", "permissionMode": "dontAsk",
            "slash_commands": [], "skills": [], "agents": ["general-purpose"], "plugins": []}
    result = {"type": "result", "subtype": "success", "is_error": False, "session_id": SESSION,
              "num_turns": 1, "result": "Synthetic answer", "user_message_uuid": {"$var": "prompt"},
              "usage": {"input_tokens": 1, "output_tokens": 1,
                        "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
    return turn([asked("initialize"), answered(INITIALIZE), asked("get_settings"), answered(settings(**flags)),
                 asked("mcp_status"), answered({"mcpServers": []}),
                 {"expect": {"type": "user"}}, {"send": init}, {"send": result}])


def app_tools(workspace: Path) -> list:
    """An app tools run: the fake app server's dialogue with the proof in it."""
    script = _app_script(workspace)
    at = script.index(answered({}))
    script[at:at + 1] = [answered(INITIALIZE), asked("get_settings"),
                         answered(settings(autoMemoryEnabled=False))]
    # The mode asks for the whole origin of an app server.
    for step in script:
        response = step.get("send", {}).get("response", {}).get("response", {})
        for server in response.get("mcpServers", []):
            server.update(transport="sdk", scope="dynamic")
        if step.get("send", {}).get("subtype") == "init":
            step["send"].update(slash_commands=[], skills=[], agents=["general-purpose"], plugins=[])
    return turn(script)


@unittest.skipIf(sys.platform == "win32", "Windows refuses the options.")
class Offered(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        real_core()
        self.folder = Path(self.enterContext(workspace_directory())).resolve()
        self.workspace = self.folder / "workspace"
        self.store = self.folder / "store"
        self.workspace.mkdir()
        self.store.mkdir(mode=0o700)
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.store)}))

    async def run_offered(self, script: list, **request):
        launcher = self.folder / "claude"
        account = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                   "subscriptionType": "max", "configDirectory": str(self.store)}
        install_sidecar(fake_cli(), launcher, {
            "version": "2.1.358 (Claude Code)", "account": {"result": account}, "session": {"script": script},
        }, "observations.jsonl")
        client = Client(executables={"claude": str(launcher)}, local_only=True)
        run = RunRequest("claude", str(self.workspace), Prompt.text(PROMPT), **request)
        async with client.start(run) as handle:
            events = [event.kind async for event in handle.events()]
            result = await handle.wait()
        return events, result

    async def assert_succeeds(self, script: list, **request):
        events, result = await self.run_offered(script, **request)
        self.assertEqual((result.status, result.error), ("succeeded", None))
        self.assertIn("tool_inventory", events)
        self.assertIsInstance(result.tool_inventory, ToolInventory)

    async def assert_refused(self, script: list, **request):
        """A report about a command that the run did not send ends it."""
        at = next(i for i, step in enumerate(script) if step.get("send", {}).get("type") == "command_lifecycle")
        script[at]["send"]["command_uuid"] = "00000000-0000-4000-8000-0000000000bb"
        # That report ends the run, so Claude has nothing to send after it.
        del script[at + 1:]
        _, result = await self.run_offered(script, **request)
        self.assertEqual((result.status, result.error.code), ("failed", "local_only_refused"))

    async def test_prompt_only(self):
        await self.assert_succeeds(plain())

    @unittest.skipUnless(sys.platform == "darwin", "The core offers workspace reads on macOS only.")
    async def test_workspace_read(self):
        await self.assert_succeeds(plain(), permissions="workspace_read")

    async def test_app_tools(self):
        await self.assert_succeeds(app_tools(self.workspace), permissions="app_tools",
                                   app_tools=self.app_server())

    async def test_app_tools_about_another_command(self):
        await self.assert_refused(app_tools(self.workspace), permissions="app_tools",
                                  app_tools=self.app_server())

    def app_server(self) -> AppToolsConfig:
        """The fake CLI as the application's own tool server."""
        server = self.folder / "server.json"
        tools = [{"name": "ping", "inputSchema": {"type": "object"}}, {"name": "unlisted"}]
        write_scenario(server, {"session": {"allow_unexpected": True, "script": [
            {"expect": {"id": 1, "method": "initialize"}},
            {"send": {"jsonrpc": "2.0", "id": 1, "result": {
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": True}},
                "serverInfo": {"name": "synthetic", "version": "1"}}}},
            {"expect": {"method": "notifications/initialized"}},
            {"expect": {"id": 2, "method": "tools/list"}},
            {"send": {"jsonrpc": "2.0", "id": 2, "result": {"tools": tools}}},
        ]}}, "server.observations.jsonl")
        return AppToolsConfig(str(fake_cli()), args=(str(server), "--input-format", "stream-json"),
                              allowed_tools=["ping"])
