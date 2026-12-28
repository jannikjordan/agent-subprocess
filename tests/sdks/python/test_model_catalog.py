"""Wire coverage for model inventories and Codex selectors."""
import asyncio
import json
import os
import unittest
from pathlib import Path
from unittest.mock import patch

from _repository import CURRENT, OLDER_CORE
from agent_subprocess import Client, Prompt, ProviderInfo, RunRequest
from _binaries import real_core
from _scenarios import ScopedCoreTestMixin, install_fake, launches, observations
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.errors import MissingCoreFeature
from agent_subprocess._codec.run_request import prepare_run


def line(value):
    return json.dumps(value).encode() + b"\n"


class ModelCatalogTests(unittest.TestCase):
    def test_literal_and_family_encodings(self):
        for provider, model, literal, expected in (
            ("codex", "sol", False, {"model_selector": {"family": "sol"}}),
            ("codex", "sol", True, {"model": "sol"}),
            ("codex", "o3", False, {"model": "o3"}),
            ("codex", "unknown", False, {"model_selector": {"family": "unknown"}}),
            ("claude", "haiku", False, {"model": "haiku"}),
        ):
            with self.subTest(provider=provider, model=model, literal=literal):
                request = RunRequest(provider=provider, prompt=Prompt.text("Hello"), cwd=".", model=model, model_literal=literal)
                data, opt_ins = prepare_run("run", request, None)
                frame = json.loads(data)
                self.assertEqual({key: frame[key] for key in ("model", "model_selector") if key in frame}, expected)
                self.assertEqual("model_selector" in opt_ins, "model_selector" in expected)

    def test_old_core_refuses_explicit_catalog_opt_in(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        with self.assertRaises(MissingCoreFeature) as raised:
            reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": []}))
        self.assertEqual((raised.exception.code, raised.exception.message), ("core_error", OLDER_CORE))

    def test_inventory_decodes_ids_and_selectors(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": CURRENT}))
        base = dict(executable=None, version=None, compatible=True, auth_status="signed_in", plan=None,
                    limits=[], usage_status="not_requested", error=None)
        codex, claude = reader.accept(line({"type": "finished", "providers": [
            dict(base, provider="codex", models=[{"id": "picker-id", "model": "launch-id",
                 "display_name": "Test", "effort_levels": ["low"], "context_window": None, "aliases": []}]),
            dict(base, provider="claude", model_catalog_error={"code": "model_catalog_unavailable", "message": "Unavailable."}),
        ]})).result
        self.assertEqual((codex.models[0].id, codex.models[0].model), ("picker-id", "launch-id"))
        self.assertEqual(codex.models[0].effort_levels, ("low",))
        self.assertIsNone(claude.models)
        self.assertEqual(claude.model_catalog_error.code, "model_catalog_unavailable")

    def test_restricted_run_reports_alias_unavailable(self):
        info = ProviderInfo("codex")
        status = next(check for check in info.feature_status(operation="run") if check.name == "codex_model_aliases")
        self.assertFalse(status.available)


class ModelCatalogCoreTests(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_restricted_family_refuses_before_cli_discovery(self):
        real_core()
        missing = str(Path.cwd() / "not-an-installed-cli")
        client = Client(executables={"codex": (missing,)})
        for options in ({}, {"session": "persistent", "resume_session_id": SESSION_ID}):
            with self.subTest(options=options):
                result = await client.run(RunRequest("codex", ".", Prompt.text("Example"), model="luna", **options))
                self.assertEqual(result.status, "failed")
                self.assertEqual(result.error.code, "model_catalog_unavailable")
                self.assertIsNone(result.resolved_model)


    async def test_configured_catalog_refusals_survive_event_credit(self):
        for case, effort, code, resolved in (
            ("unknown", "low", "unknown_model_family", None),
            ("unsupported", "high", "model_effort_unsupported", None),
            ("model", "low", "model_selection_mismatch", MODEL),
            ("effort", "low", "model_selection_mismatch", MODEL),
            ("stale", "low", "provider_error", MODEL),
            ("bounds", "low", "model_catalog_unavailable", None),
            ("duplicate", "low", "model_catalog_unavailable", None),
            ("signout", "low", "auth_required", None),
            ("account", "low", "subscription_required", None),
        ):
            with self.subTest(case=case):
                async with self.case_directory() as root:
                    client, workspace, environment = configured_catalog(root, case)
                    with patch.dict(os.environ, environment):
                        result = await client.run(configured_request(workspace, effort))
                    self.assertEqual(result.error.code, code, result.error)
                    self.assertEqual(result.resolved_model, resolved)
                    methods = received_methods(root)
                    self.assertEqual(methods.count("model/list"), 2 if case == "bounds" else 1)
                    self.assertNotIn("turn/start", methods)
                    self.assertEqual(methods.count("thread/start"), int(resolved is not None))

    async def test_cancel_during_catalog_read(self):
        async with self.case_directory() as root:
            client, workspace, environment = configured_catalog(root, "cancel")
            with patch.dict(os.environ, environment):
                async with client.start(configured_request(workspace, "low")) as run:
                    async def wait_for_catalog():
                        while "model/list" not in received_methods(root):
                            await asyncio.sleep(0.01)

                    await asyncio.wait_for(wait_for_catalog(), 10)
                    result = await run.cancel()
            self.assertEqual(result.status, "cancelled")
            self.assertIsNone(result.resolved_model)
            self.assertNotIn("thread/start", received_methods(root))

    async def test_auth_and_interactive_inventory_ignore_models(self):
        for operation in ("auth", "interactive"):
            with self.subTest(operation=operation):
                async with self.case_directory() as root:
                    executable = install_fake(root, "codex", {"version": "codex-cli 0.178.0"})
                    client = Client(executables={"codex": executable, "claude": executable})
                    entries = await client.list_providers(operation=operation, include_models=True)
                    if operation == "interactive":
                        self.assertTrue(launches(root))
                    self.assertNotIn("model/list", received_methods(root))
                    for entry in entries:
                        self.assertIsNone(entry.models)
                        self.assertIsNone(entry.model_catalog_error)


MODEL = "gpt-6-luna"
SESSION_ID = "019ad940-ba37-7df0-9e49-37091a9cd999"


def received_methods(root):
    return [record.get("received", {}).get("method") for record in observations(root)]


def configured_request(workspace, effort):
    return RunRequest("codex", workspace, Prompt.text("Synthetic"), model="luna", effort=effort,
                      permissions="user_cli", workspace_trusted=True)


def configured_catalog(root, case):
    home = root / "home"
    profile = home / ".codex"
    profile.mkdir(parents=True)
    workspace = root / "workspace"
    workspace.mkdir()
    projects = {str(workspace): {"trust_level": "trusted"}}
    layer = {"name": {"type": "user", "file": str(profile / "config.toml")},
             "version": "1", "config": {"projects": projects}}
    trust = {"config": {"projects": projects}, "origins": {}, "layers": [layer]}

    def response(id, method, result):
        return [{"expect": {"id": id, "method": method}}, {"send": {"id": id, "result": result}}]

    steps = [
        {"expect": {"id": 1, "method": "initialize"}},
        {"send": {"$template": "codex.initialize_response", "id": 1, "result": {"codexHome": str(profile)}}},
        {"expect": {"method": "initialized"}},
        *response(2, "account/read", {"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": True}),
        *response(3, "configRequirements/read", {"requirements": None}),
        *response(4, "config/read", trust),
        {"expect": {"id": 5, "method": "model/list"}},
    ]
    row = {"id": MODEL, "model": MODEL, "displayName": "Luna", "hidden": False,
           "supportedReasoningEfforts": [{"reasoningEffort": "low"}]}
    page = {"id": 5, "result": {"data": [] if case == "unknown" else [row], "nextCursor": None}}
    if case == "bounds":
        padding = " " * (1024 * 1024)
        steps.extend([
            {"send_raw": padding + json.dumps({"id": 5, "result": {"data": [], "nextCursor": "next"}})},
            {"expect": {"id": 6, "method": "model/list", "params": {"cursor": "next"}}},
            # The core can stop reading mid-frame when this page exceeds the byte budget.
            {"emit_raw": padding + json.dumps({**page, "id": 6})},
        ])
    elif case == "duplicate":
        steps.append({"send_raw": json.dumps(page).replace('"id": 5', '"id": 4, "id": 5', 1)})
    elif case in ("signout", "account"):
        params = {"authMode": None} if case == "signout" else {"authMode": "chatgpt", "planType": "pro"}
        steps.append({"send": {"method": "account/updated", "params": params}})
    elif case != "cancel":
        steps.append({"send": page})

    if case in ("model", "effort", "stale"):
        opened = {
            "thread": {"id": SESSION_ID, "cwd": str(workspace), "ephemeral": True, "path": None, "modelProvider": "openai",
                       "environments": [{"environmentId": "local", "cwd": str(workspace),
                                         "runtimeWorkspaceRoots": [str(workspace)]}]},
            "cwd": str(workspace), "model": "gpt-5.6-luna" if case == "model" else MODEL,
            "reasoningEffort": "high" if case == "effort" else "low", "modelProvider": "openai",
            "runtimeWorkspaceRoots": [str(workspace)], "activePermissionProfile": None,
            "serviceTier": "priority", "instructionSources": ["/synthetic/AGENTS.md"],
            "approvalPolicy": "on-request", "approvalsReviewer": "user",
            "sandbox": {"type": "readOnly", "networkAccess": False},
        }
        steps.append({"expect": {"id": 6, "method": "thread/start", "params": {"model": MODEL}}})
        if case == "stale":
            steps.append({"send": {"id": 6, "error": {"code": -32603, "message": "Model is no longer available"}}})
        else:
            steps.append({"send": {"id": 6, "result": opened}})
            steps.extend(response(7, "config/read", trust))
    steps.append({"expect_eof": True})
    executable = install_fake(root, "codex", {"version": "codex-cli 0.178.0", "session": {"script": steps}})
    environment = {"HOME": str(home), "USERPROFILE": str(home), "CODEX_HOME": str(profile), "APPDATA": str(home)}
    return Client(executables={"codex": executable}), workspace, environment
