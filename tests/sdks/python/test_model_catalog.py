"""Wire coverage for model inventories and Codex selectors."""
import asyncio
import json
import os
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

from _repository import CURRENT, OLDER_CORE
from agent_subprocess import Client, ModelInfo, Prompt, ProviderInfo, RunRequest
from _binaries import real_core
from _scenarios import ScopedCoreTestMixin, install_fake, launches, observations, write_scenario
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.providers import encode_list_providers
from agent_subprocess._codec.errors import MissingCoreFeature, WireError
from agent_subprocess._codec.run_request import prepare_run


def line(value):
    return json.dumps(value).encode() + b"\n"


class ModelCatalogTests(unittest.TestCase):
    def test_literal_and_family_encodings(self):
        for provider, model, literal, expected in (
            # The core alone decides whether the word is a short name.
            ("codex", "sol", False, {"model": "sol", "model_literal": False}),
            ("codex", "sol", True, {"model": "sol"}),
            ("codex", "o3", False, {"model": "o3", "model_literal": False}),
            ("claude", "haiku", False, {"model": "haiku", "model_literal": False}),
        ):
            with self.subTest(provider=provider, model=model, literal=literal):
                request = RunRequest(provider=provider, prompt=Prompt.text("Hello"), cwd=".", model=model, model_literal=literal)
                data, opt_ins = prepare_run("run", request, None)
                frame = json.loads(data)
                self.assertEqual({key: frame[key] for key in ("model", "model_literal") if key in frame}, expected)
                self.assertEqual("model_literal" in opt_ins, "model_literal" in expected)

    def test_old_core_refuses_explicit_catalog_opt_in(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        with self.assertRaises(MissingCoreFeature) as raised:
            reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": []}))
        self.assertEqual((raised.exception.code, raised.exception.message), ("core_error", OLDER_CORE))

    def test_a_core_without_model_names_is_an_older_core(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        features = [name for name in CURRENT if name != "model_names"]
        with self.assertRaises(MissingCoreFeature) as raised:
            reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.18.0", "features": features}))
        self.assertEqual((raised.exception.code, raised.exception.message), ("core_error", OLDER_CORE))

    def test_only_a_model_request_asks_for_names(self):
        asked = json.loads(encode_list_providers(False, 1, include_models=True))
        self.assertEqual((asked["include_models"], asked["model_names"]), (True, True))
        for options in ({}, {"include_models": True, "operation": "auth"}):
            self.assertNotIn("model_names", json.loads(encode_list_providers(False, 1, **options)))

    def test_inventory_decodes_names(self):
        reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
        reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": CURRENT}))
        base = dict(executable=None, version=None, compatible=True, auth_status="signed_in", plan=None,
                    limits=[], usage_status="not_requested", error=None)
        codex, claude = reader.accept(line({"type": "finished", "providers": [
            dict(base, provider="codex", models=[{"id": "gpt-9-sol", "display_name": "GPT-9 Sol",
                 "effort_levels": ["low"], "context_window": None, "family": "sol", "is_latest": True,
                 "is_default": False}]),
            dict(base, provider="claude", model_catalog_error={"code": "model_catalog_unavailable", "message": "Unavailable."}),
        ]})).result
        self.assertEqual(codex.models, (ModelInfo("gpt-9-sol", "GPT-9 Sol", ("low",), None, "sol", True),))
        self.assertIsNone(claude.models)
        self.assertEqual(claude.model_catalog_error.code, "model_catalog_unavailable")

    def test_a_row_without_names_is_a_bad_frame(self):
        row = {"id": "gpt-9-sol", "display_name": "GPT-9 Sol", "effort_levels": ["low"], "context_window": None}
        base = dict(provider="codex", executable=None, version=None, compatible=True, auth_status="signed_in",
                    plan=None, limits=[], usage_status="not_requested", error=None)
        for extra in ({"model": "gpt-9-sol", "aliases": ["sol"]}, {"family": "sol", "is_latest": True}):
            with self.subTest(extra=extra):
                reader = InboundFrames(opt_ins=frozenset({"model_catalog"}))
                reader.accept(line({"type": "hello", "protocol": 1, "core_version": "0.19.0", "features": CURRENT}))
                entries = [dict(base, models=[{**row, **extra}]), dict(base, provider="claude")]
                with self.assertRaises(WireError) as raised:
                    reader.accept(line({"type": "finished", "providers": entries}))
                self.assertEqual(raised.exception.code, "core_error")

    def test_without_an_inventory_no_short_name_is_promised(self):
        info = ProviderInfo("codex")
        status = next(check for check in info.feature_status(operation="run") if check.name == "codex_model_aliases")
        self.assertFalse(status.available)


class ModelCatalogCoreTests(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_both_listings_of_the_same_catalogs(self):
        async with self.case_directory() as root:
            executables, environment = listed_catalogs(root)
            with patch.dict(os.environ, environment):
                codex, claude = await Client(executables=executables).list_providers(
                    operation="run", include_models=True)
            self.assertEqual(codex.models, (
                ModelInfo("gpt-9-sol", "GPT-9 Sol", ("low",), None, "sol", True, True),))
            self.assertEqual(claude.models, (
                ModelInfo("claude-opus-9-6", "Claude Opus 9.6", ("low",), None, "opus", True, True),))
        async with self.case_directory() as root:
            executables, environment = listed_catalogs(root)
            # The request of an SDK up to 0.18, answered as it was.
            request = {"type": "list_providers", "include_usage": False, "include_models": True,
                       "deadline_seconds": 30, "operation": "run",
                       "executables": {name: list(argv) for name, argv in executables.items()}}
            # Closing stdin cancels, so it stays open until the answer is read.
            with subprocess.Popen([str(real_core())], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  env={**os.environ, **environment}) as core:
                core.stdin.write(line(request))
                core.stdin.flush()
                core.stdout.readline()
                finished = json.loads(core.stdout.readline())
            row = {"effort_levels": ["low"], "context_window": None}
            self.assertEqual([entry["models"] for entry in finished["providers"]], [
                [{**row, "id": "gpt-9-sol", "model": "gpt-9-sol", "display_name": "cli sol", "aliases": ["sol"]}],
                [{**row, "id": "claude-opus-9-6", "model": "default", "display_name": "Default (recommended)",
                  "aliases": ["default"]},
                 {**row, "id": "claude-opus-9-6", "model": "opus", "display_name": "Opus", "aliases": ["opus"]}],
            ])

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


def listed_catalogs(root):
    """Fake CLIs that list one Codex model and Claude's default beside its named row."""
    home = root / "home"
    for store in (".claude", ".codex"):
        (home / store).mkdir(parents=True, exist_ok=True)

    def session(*steps):
        return {"script": [
            {"expect": {"id": 1, "method": "initialize"}},
            {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": str(home / ".codex"),
                                          "platformFamily": "synthetic", "platformOs": "synthetic"}}},
            {"expect": {"method": "initialized"}},
            *steps,
        ]}

    row = {"id": "gpt-9-sol", "model": "gpt-9-sol", "displayName": "cli sol", "hidden": False, "isDefault": True,
           "supportedReasoningEfforts": [{"reasoningEffort": "low"}]}
    catalog = {"version": "codex-cli 0.200.0", "session": session(
        {"expect": {"id": 2, "method": "model/list"}},
        {"send": {"id": 2, "result": {"data": [row], "nextCursor": None}}})}
    # The account and the catalog are read with the same arguments, so the first
    # session leaves the second's scenario behind.
    signed_in = {"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": True}
    codex = install_fake(root, "codex", {"version": catalog["version"], "session": session(
        {"copy": ["catalog.json", "codex.scenario.json"]},
        {"expect": {"id": 2, "method": "account/read"}},
        {"send": {"id": 2, "result": signed_in}})})
    write_scenario(root / "catalog.json", catalog, "codex.observations.jsonl")
    models = [{"value": value, "resolvedModel": "claude-opus-9-6", "displayName": name,
               "supportedEffortLevels": ["low"]}
              for value, name in (("default", "Default (recommended)"), ("opus", "Opus"))]
    account = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max",
               "configDirectory": str(home / ".claude")}
    claude = install_fake(root, "claude", {"version": "2.1.400 (Claude Code)", "account": {"result": account},
                                           "agents": {"result": []}, "session": {"script": [
        {"expect": {"type": "control_request", "request_id": "catalog"}},
        {"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "catalog", "response": {"models": models}}}}]}})
    environment = {"HOME": str(home), "USERPROFILE": str(home), "CODEX_HOME": str(home / ".codex"),
                   "APPDATA": str(home)}
    return {"codex": codex, "claude": claude}, environment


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
