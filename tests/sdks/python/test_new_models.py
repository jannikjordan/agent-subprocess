"""Models the library has never heard of: listed, run and chatted with as the CLI names them.

The IDs are invented on purpose. A new version or family that the installed CLI
knows has to work without a release of this library.
"""
import os
import unittest
from unittest.mock import patch

import test_model_catalog
from _scenarios import ANSWER, CODEX_ACCOUNT, install_fake, launches, observations, write_scenario
from agent_subprocess import Prompt, RunRequest, TurnFinished
from test_native_sessions import (CODEX_ID, NativeSessionCase, claude_input, claude_scenario, codex_completed,
                                  codex_config, codex_opened, codex_preflight, codex_ready, codex_scenario,
                                  codex_turn, expected, native, rpc)

CLAUDE_IDS = ("claude-opus-5-7", "claude-mythos-1")
CODEX_IDS = ("gpt-7-sol", "gpt-7-newname")
# What the app names, and what the CLI then reports or is told to run.
CLAUDE_NAMES = (*((model, model) for model in CLAUDE_IDS), ("opus", CLAUDE_IDS[0]), ("mythos", CLAUDE_IDS[1]))
EFFORTS = (None, "low")
CLAUDE_VERSION, CODEX_VERSION = "2.1.347 (Claude Code)", "codex-cli 0.180.0"
CLAUDE_ACCOUNT = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}


def named(launch, flag):
    return launch[launch.index(flag) + 1] if flag in launch else None


class NewModelTest(NativeSessionCase):
    def signed_in_claude(self, **sections):
        """A Claude whose account check the runs and lists outside a chat pass."""
        return {"version": CLAUDE_VERSION, "account": {"result": CLAUDE_ACCOUNT}, **sections}

    def claude_run(self, reported):
        steps = [
            {"read_stdin": {}},
            {"emit": {"type": "system", "subtype": "init", "session_id": "synthetic", "tools": [], "mcp_servers": [],
                      "apiKeySource": "none", "permissionMode": "dontAsk", "model": reported}},
            {"emit": {"type": "result", "subtype": "success", "is_error": False, "result": "OK", "num_turns": 1,
                      "session_id": "synthetic"}},
        ]
        return self.signed_in_claude(run={"steps": steps})

    async def check_run(self, provider, model, scenario, effort):
        (self.root / f"{provider}.observations.jsonl").unlink(missing_ok=True)
        async with self.client(provider, scenario) as client:
            result = await client.run(RunRequest(provider, self.workspace, Prompt.text("Synthetic"),
                                                 model=model, effort=effort))
        self.assertEqual(result.status, "succeeded", result.error)
        started, = [item["argv"] for item in launches(self.root, provider) if item["kind"] in ("run", "session")]
        self.assertEqual(named(started, "--model"), model)
        return started

    async def test_a_claude_run_takes_a_new_model(self):
        for model, reported in CLAUDE_NAMES:
            for effort in EFFORTS:
                with self.subTest(model=model, effort=effort):
                    started = await self.check_run("claude", model, self.claude_run(reported), effort)
                    self.assertEqual(named(started, "--effort"), effort)

    async def test_a_codex_run_takes_a_new_model(self):
        scenario = {"version": CODEX_VERSION, "account": {"result": CODEX_ACCOUNT},
                    "run": {"steps": [{"read_stdin": {}}, *ANSWER]}}
        for model in CODEX_IDS:
            for effort in EFFORTS:
                with self.subTest(model=model, effort=effort):
                    await self.check_run("codex", model, scenario, effort)

    async def test_a_codex_short_name_finds_a_new_family(self):
        # Short names exist for configured runs. The CLI turns the run down after
        # the thread request, which already shows the ID the short name became.
        for model in CODEX_IDS:
            family = model.rsplit("-", 1)[1]
            for effort in EFFORTS:
                with self.subTest(family=family, effort=effort):
                    async with self.case_directory() as root:
                        with patch.object(test_model_catalog, "MODEL", model):
                            client, workspace, environment = test_model_catalog.configured_catalog(root, "stale")
                        with patch.dict(os.environ, environment):
                            result = await client.run(RunRequest(
                                "codex", workspace, Prompt.text("Synthetic"), model=family, effort=effort,
                                permissions="user_cli", workspace_trusted=True))
                        self.assertEqual(result.resolved_model, model, result.error)
                        self.assertIn("thread/start",
                                      [item.get("received", {}).get("method") for item in observations(root)])

    async def chat(self, provider, model, effort, scenario):
        (self.root / f"{provider}.observations.jsonl").unlink(missing_ok=True)
        async with self.client(provider, scenario) as client:
            with patch.dict("test_native_sessions.MODELS", {provider: model}):
                opening = self.open(client, provider, effort=effort)
                async with await opening as session:
                    events = session.events()
                    await self.accepted(session.send("Synthetic"))
                    await self.until(events, TurnFinished, outcome="completed", error=None)
                    await self.accepted(session.close())
                    await self.terminal(events, "closed", error=None)

    async def test_a_claude_chat_takes_a_new_model(self):
        for model, reported in CLAUDE_NAMES:
            for effort in EFFORTS:
                with self.subTest(model=model, effort=effort):
                    scenario = claude_scenario(
                        self.workspace, "manual", claude_input("Synthetic"),
                        native("claude.system_init", model=reported), native("claude.result"),
                    )
                    await self.chat("claude", model, effort, scenario)
                    started, = self.session_launches("claude")
                    self.assertEqual((named(started, "--model"), named(started, "--effort")), (model, effort))

    async def test_a_codex_chat_takes_a_new_model(self):
        for model in CODEX_IDS:
            for effort in EFFORTS:
                with self.subTest(model=model, effort=effort):
                    opened = {**codex_opened(self.workspace), "model": model}
                    scenario = codex_scenario(
                        self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
                        *rpc("thread/start", 4, opened, model=model), *codex_ready(self.workspace),
                        *codex_turn(7, "Synthetic"), codex_completed(),
                    )
                    await self.chat("codex", model, effort, scenario)

    async def listed(self, provider, executable_scenario):
        async with self.client(provider, executable_scenario) as client:
            entries = await client.list_providers(operation="run", include_models=True)
        entry, = [entry for entry in entries if entry.provider == provider]
        self.assertIsNone(entry.model_catalog_error)
        return {model.id for model in entry.models}

    async def test_the_claude_list_carries_new_models_and_reads_them_without_naming_one(self):
        rows = [{"value": model, "displayName": model, "supportedEffortLevels": ["low"]} for model in CLAUDE_IDS]
        script = [
            expected({"type": "control_request", "request_id": "catalog"}),
            {"send": {"type": "control_response", "response": {
                "subtype": "success", "request_id": "catalog", "response": {"models": rows}}}},
            {"expect_eof": True},
        ]
        self.assertLessEqual(set(CLAUDE_IDS), await self.listed("claude", self.signed_in_claude(session={"script": script})))
        read, = self.session_launches("claude")
        # No prompt is sent, so the read names no model of its own.
        self.assertNotIn("--model", read)
        self.assertNotIn("--effort", read)

    async def test_the_codex_list_carries_new_models(self):
        rows = [{"id": model, "model": model, "displayName": model, "hidden": False,
                 "supportedReasoningEfforts": [{"reasoningEffort": "low"}]} for model in CODEX_IDS]
        handshake = [
            {"expect": {"id": 1, "method": "initialize"}},
            native("codex.initialize_response", id=1, result={"codexHome": str(self.home)}),
            {"expect": {"method": "initialized"}},
        ]
        catalog = codex_scenario(self.workspace, *handshake,
                                 *rpc("model/list", 2, {"data": rows, "nextCursor": None}),
                                 {"expect_eof": True})
        # The account check and the list start with the same arguments, so the
        # first leaves the second's script behind.
        account = codex_scenario(self.workspace, *handshake, {"copy": ["catalog.json", "codex.scenario.json"]},
                                 *rpc("account/read", 2, CODEX_ACCOUNT))
        for scenario in (catalog, account):
            scenario["version"] = CODEX_VERSION
        write_scenario(self.root / "catalog.json", catalog, "codex.observations.jsonl")
        self.assertLessEqual(set(CODEX_IDS), await self.listed("codex", account))


if __name__ == "__main__":
    unittest.main()
