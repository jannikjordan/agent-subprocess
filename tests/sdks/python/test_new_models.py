"""Models the library has never heard of: listed, run and chatted with as the CLI names them.

The IDs are invented on purpose. A new version or family that the installed CLI
knows has to work without a release of this library.
"""
import json
import os
import unittest
from unittest.mock import patch

import test_model_catalog
import test_short_names
from _scenarios import ANSWER, CODEX_ACCOUNT, install_fake, launches, observations, write_scenario
from agent_subprocess import Prompt, RunRequest, SessionState, TurnFinished
from test_native_sessions import (CODEX_ID, NativeSessionCase, claude_input, claude_interrupt, claude_scenario, codex_completed,
                                  codex_config, codex_opened, codex_preflight, codex_ready, codex_scenario,
                                  codex_turn, expected, native, rpc)

# A variant suffix the library does not know either.
CLAUDE_IDS = ("claude-opus-5-7", "claude-mythos-1", "claude-mythos-1[2m]")
CODEX_IDS = ("gpt-7-sol", "gpt-7-newname")
# What the app names, and what the CLI then reports or is told to run.
CLAUDE_NAMES = (*((model, model) for model in CLAUDE_IDS), ("opus", CLAUDE_IDS[0]), ("mythos", CLAUDE_IDS[1]),
                ("mythos[2m]", CLAUDE_IDS[2]))
EFFORTS = (None, "low")
CLAUDE_VERSION, CODEX_VERSION = "2.1.348 (Claude Code)", "codex-cli 0.180.0"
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

    async def test_a_restricted_codex_short_name_finds_a_new_family(self):
        for model in CODEX_IDS:
            with self.subTest(model=model):
                async with self.case_directory() as root:
                    result = await test_short_names.RestrictedShortNameTest.run_named(
                        self, root, test_short_names.listed(model), model=model.rsplit("-", 1)[1])
                    self.assertEqual((result.status, result.resolved_model), ("succeeded", model), result.error)
                    self.assertEqual(test_short_names.exec_models(root), [model])

    async def test_a_codex_chat_short_name_finds_a_new_family(self):
        chats = test_short_names.ChatShortNameTest
        for model in CODEX_IDS:
            with self.subTest(model=model), patch.object(test_short_names, "NEWEST", model):
                (self.root / "codex.observations.jsonl").unlink(missing_ok=True)
                scenario = chats.scenario(self, *chats.ready(self), models=(model,))
                async with self.client("codex", scenario) as client:
                    request = chats.request(self, model=model.rsplit("-", 1)[1])
                    async with await client.open_session(request) as session:
                        events = session.events()
                        await self.until(events, SessionState, model=model)
                        await self.accepted(session.close())
                        await self.terminal(events, "closed", error=None)

    def capped_claude(self, limited, reported, listed):
        """A configured Claude run under a low effort limit on `limited`. With
        `listed` rows the CLI answers the model list before the turn."""
        # Screening reads the settings under resolved folders, the home folder included.
        self.root = self.root.resolve()
        self.workspace, self.claude_config = self.root / "workspace", self.root / "claude-config"
        (self.root / "elsewhere").mkdir(exist_ok=True)
        settings = {"modelSettings": {limited: {"maxEffortLevel": "low"}}}
        (self.claude_config / "settings.json").write_text(json.dumps(settings), encoding="utf-8")
        # A bare word the CLI reports under another family is interrupted.
        answer = claude_interrupt(1) if reported == CLAUDE_IDS[0] else [native("claude.result")]
        turn = self.signed_in_claude(session=claude_scenario(
            self.workspace, "manual", claude_input("Synthetic"),
            native("claude.system_init", model=reported), *answer,
        )["session"])
        if listed is None:
            return turn
        write_scenario(self.root / "turn.json", turn, "claude.observations.jsonl")
        rows = [{"value": name, "resolvedModel": model, "displayName": name} for name, model in listed]
        script = [
            expected({"type": "control_request", "request_id": "catalog"}),
            {"copy": ["turn.json", "claude.scenario.json"]},
            {"send": {"type": "control_response", "response": {
                "subtype": "success", "request_id": "catalog", "response": {"models": rows}}}},
            {"expect_eof": True},
        ]
        return self.signed_in_claude(session={"script": script})

    async def test_an_effort_limit_is_compared_with_the_id_a_short_name_stands_for(self):
        listed = (("mythos", CLAUDE_IDS[1]), ("opusplan", CLAUDE_IDS[0]))
        other = "claude-haiku-4-5"
        # Model, limited model, rows the CLI lists (None: no list is read), allowed.
        cases = (
            ("mythos", other, listed, True), ("opusplan", other, listed, True),
            ("mythos", CLAUDE_IDS[1], listed, False), ("opusplan", CLAUDE_IDS[0], listed, False),
            ("opusplan", other, listed[:1], False), ("mythos", other, (), False),
            (CLAUDE_IDS[1], other, None, True), (CLAUDE_IDS[1], CLAUDE_IDS[1], None, False),
        )
        for model, limited, rows, allowed in cases:
            with self.subTest(model=model, limited=limited, rows=rows):
                (self.root / "claude.observations.jsonl").unlink(missing_ok=True)
                reported = dict(listed).get(model, model)
                async with self.client("claude", self.capped_claude(limited, reported, rows)) as client:
                    result = await client.run(RunRequest(
                        "claude", self.workspace, Prompt.text("Synthetic"), model=model, effort="high",
                        permissions="user_cli", workspace_trusted=True))
                if allowed and model == "opusplan":
                    # The limit lets it start. The check of the reported model, which
                    # knows a bare word only as a family name, turns it down afterwards.
                    self.assertIn("differs from requested model", result.error.message)
                elif allowed:
                    self.assertEqual(result.status, "succeeded", result.error)
                else:
                    self.assertEqual(result.error.code, "unsupported_setting", result.error)
                    self.assertIn("maxEffortLevel", result.error.message)
                # The list once, and the turn only where the limit does not apply.
                self.assertEqual(len(self.session_launches("claude")), (rows is not None) + allowed)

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
