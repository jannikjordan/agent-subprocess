"""App tool request and typed inventory wire checks."""

import asyncio
from dataclasses import fields, replace
import json
import os
import platform
from pathlib import Path
import pickle
import tempfile
import unittest
from unittest.mock import patch

from _binaries import real_core
from _asking import preflight
from _asking import tell
from test_operation_discovery import entry
from _refused import refused_run
from _repository import host_os, REPOSITORY, CURRENT, OLDER_CORE
from _scenarios import ScopedCoreTestMixin, install_fake, launches, workspace_directory
from agent_subprocess import (
    AppToolEvent, AppToolsConfig, AppToolsServers, Client, McpServer, Prompt,
    RunRequest, RunSettingError, SessionRequest, ToolInventory,
)
from agent_subprocess._transport.locate import CORE_PATH_VARIABLE
from agent_subprocess._operations.requests import SessionOperation
from agent_subprocess._codec.session import encode_open_session
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.errors import WireError
from agent_subprocess._codec.run_request import prepare_run


class AppToolsTest(unittest.TestCase):
    def setUp(self):
        absolute = str(Path(tempfile.gettempdir()).resolve() / "synthetic-server")
        self.request = RunRequest(
            "claude", ".", Prompt.text("Synthetic"), permissions="app_tools",
            app_tools=AppToolsConfig(absolute, ("", "--literal"), allowed_tools=["ping"], native_tools=["Read"]),
        )

    def send(self, inbound, **frame):
        return inbound.accept(json.dumps(frame).encode())

    def test_request_snapshots_lists_and_keeps_literal_arguments(self):
        items = ["ping"]
        args = ["a b", ""]
        request = replace(self.request, app_tools=AppToolsConfig(self.request.app_tools.command, args, allowed_tools=items))
        items.append("lookup")
        args.append("later")
        preflight(request)
        line, opt_ins = prepare_run("run", request, None)
        self.assertEqual(opt_ins, {"app_tools"})
        config = json.loads(line)["app_tools"]
        self.assertEqual(config["allowed_tools"], ["ping"])
        self.assertEqual(config["args"], ["a b", ""])
        self.assertEqual(config["native_tools"], [])

    def test_rejects_unsupported_request_combinations(self):
        for changes in (
            {"provider": "codex"}, {"session": "persistent"},
            {"resume_session_id": "00000000-0000-4000-8000-000000000001"}, {"native_tools": ["web_search"]},
            {"artifact_dir": "/synthetic"}, {"approval_timeout_seconds": 1},
            {"approval_policy": "auto_deny"}, {"output_schema": {}}, {"answer_deltas": True},
            {"workspace_trusted": True}, {"permissions": "prompt_only"},
            {"app_tools": replace(self.request.app_tools, native_tools=["Bash"])},
            {"app_tools": replace(self.request.app_tools, native_tools=["Read", "Read"])},
        ):
            with self.subTest(changes=changes), self.assertRaises(RunSettingError) as caught:
                preflight(replace(self.request, **changes))
            self.assertEqual(caught.exception.code, "unsupported_setting")

    def test_named_server_request_and_hello_check(self):
        server = replace(self.request.app_tools, native_tools=())
        mapping = {"local-cache": server}
        options = AppToolsServers(mapping, native_tools=["Read"])
        mapping["late"] = server
        request = replace(self.request, app_tools=pickle.loads(pickle.dumps(options)))
        line, opt_ins = prepare_run("run", request, None)
        self.assertEqual(opt_ins, {"app_tools", "app_tools_multi_server"})
        self.assertEqual(json.loads(line)["app_tools"], {
            "servers": [["local-cache", {"command": server.command, "args": ["", "--literal"], "allowed_tools": ["ping"]}]],
            "native_tools": ["Read"],
        })
        inbound = InboundFrames("run", "claude", opt_ins)
        with self.assertRaises(WireError) as caught:
            self.send(inbound, type="hello", protocol=1, core_version="0.12.0", features=["app_tools"])
        self.assertEqual((caught.exception.code, caught.exception.message), ("core_error", OLDER_CORE))

    def test_system_prompt_request_and_hello_check(self):
        request = replace(self.request, system_prompt="Synthetic house rules")
        self.assertNotIn("house rules", repr(request))
        self.assertEqual(pickle.loads(pickle.dumps(request)), request)
        line, opt_ins = prepare_run("run", request, None)
        self.assertEqual(opt_ins, {"app_tools", "system_prompt"})
        self.assertEqual(json.loads(line)["system_prompt"], "Synthetic house rules")
        self.assertNotIn("system_prompt", json.loads(prepare_run("run", self.request, None)[0]))
        inbound = InboundFrames("run", "claude", opt_ins)
        with self.assertRaises(WireError) as caught:
            self.send(inbound, type="hello", protocol=1, core_version="0.12.0", features=["app_tools"])
        self.assertEqual((caught.exception.code, caught.exception.message), ("core_error", OLDER_CORE))

    def test_system_prompt_limits(self):
        preflight(replace(self.request, system_prompt="\u00e4" * 8192))
        for text in ("", " \n", "a\0b", "\u00e4" * 8192 + "x", "\ud800", 7, b"text"):
            with self.subTest(text=repr(text)[:20]), self.assertRaises(RunSettingError) as caught:
                preflight(replace(self.request, system_prompt=text))
            self.assertEqual(caught.exception.code, "invalid_request")
            self.assertIsNone(caught.exception.__context__)
        for permissions in ("prompt_only", "workspace_read", "user_cli"):
            with self.subTest(permissions=permissions), self.assertRaises(RunSettingError) as caught:
                preflight(replace(self.request, permissions=permissions, app_tools=None, system_prompt="text"))
            self.assertEqual((caught.exception.code, str(caught.exception)),
                             ("unsupported_setting", 'system_prompt requires permissions="app_tools".'))

    def test_rejects_invalid_named_servers(self):
        server = replace(self.request.app_tools, native_tools=())
        for entries in ({}, {"a": self.request.app_tools}, {str(i): server for i in range(9)},
                        *({name: server} for name in ("a__b", "A", "claude-in-chrome", "widgets", "a" * 33))):
            with self.subTest(entries=entries), self.assertRaises(RunSettingError) as caught:
                preflight(replace(self.request, app_tools=AppToolsServers(entries)))
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_rejects_malformed_config(self):
        for changes in (
            {"command": "./relative"}, {"args": ["${HOME}"]}, {"args": ["a\0b"]}, {"args": ["\u00e9" * 4096]},
            {"allowed_tools": ["Ping"]}, {"allowed_tools": ["ping", "ping"]}, {"allowed_tools": []},
        ):
            with self.subTest(changes=changes), self.assertRaises(RunSettingError) as caught:
                preflight(replace(self.request, app_tools=replace(self.request.app_tools, **changes)))
            self.assertEqual(caught.exception.code, "invalid_request")

    def test_longest_json_spelling_fits_the_core_limit(self):
        config = replace(self.request.app_tools, args=["\x01" * 7900], allowed_tools=["ping"])
        line, _ = prepare_run("run", replace(self.request, app_tools=config), None)
        self.assertLess(len(json.dumps(json.loads(line)["app_tools"])), 64 * 1024)

    def test_restores_pickles_with_the_removed_attestation_slot(self):
        request = replace(self.request, app_tools=None, permissions="prompt_only",
                          max_used_percent={"session": 80}, on_unavailable="allow", model_literal=True)
        names = [definition.name for definition in fields(RunRequest)]
        state = request.__getstate__()
        position = names.index("app_tools") + 1
        # 0.12.0 kept the slot between `app_tools` and `max_used_percent`.
        previous = [*state[:position], False, *state[position:]]
        for saved in (previous, state):
            restored = object.__new__(RunRequest)
            restored.__setstate__(saved)
            self.assertEqual(restored, request)
        self.assertEqual(pickle.loads(pickle.dumps(request)), request)
        previous[position] = True
        with self.assertRaises(RunSettingError):
            object.__new__(RunRequest).__setstate__(previous)

    def test_refuses_app_tools_with_max_turns_before_encoding(self):
        request = replace(self.request, max_turns=1)
        # `refused_run` also proves that no frame of the run was encoded.
        async def enter():
            async with Client(executables=executables).start(request):
                self.fail("a refused run yielded a handle")

        with refused_run(self) as executables, self.assertRaises(RunSettingError) as refused:
            asyncio.run(enter())
        self.assertEqual(refused.exception.code, "limit_unsupported")

    def test_older_core_refuses_before_sending_app_config(self):
        _, opt_ins = prepare_run("run", self.request, None)
        inbound = InboundFrames("run", "claude", opt_ins)
        with self.assertRaises(WireError):
            self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=["run_usage"])

    def test_typed_tool_inventory_and_events(self):
        provider = "claude"
        inbound = InboundFrames("run", provider, frozenset({"app_tools"}))
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=CURRENT)
        inbound.select_tool_inventory()
        raw = {"native_tools": None, "mcp_servers": [
            {"name": "app", "status": "connected", "source": "dynamic", "tools": ["ping"]},
        ]}
        frame = {"type": "event", "run_id": "run", "provider": provider}
        event = self.send(inbound, **frame, kind="tool_inventory", sequence=1, tool_inventory=raw)
        self.assertEqual(event.tool_inventory, ToolInventory(None, (McpServer("app", "connected", "dynamic", ("ping",)),)))
        event = self.send(inbound, **frame, kind="app_tool", sequence=2, app_tool={
            "name": "ping", "call_id": "toolu_1", "phase": "result", "is_error": True,
        })
        self.assertEqual(event.app_tool, AppToolEvent("ping", "toolu_1", "result", True))
        raw["native_tools"] = []
        finished = self.send(inbound, type="finished", result={
            "run_id": "run", "provider": provider, "status": "succeeded", "text": "Ready.",
            "error": None, "tool_inventory": raw,
        })
        self.assertEqual(finished.result.tool_inventory.native_tools, ())
        self.assertIsNone(finished.result.auth_source)

    def test_rejects_unsolicited_terminal_inventory(self):
        inbound = InboundFrames("run", "claude")
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=CURRENT)
        with self.assertRaises(WireError):
            self.send(inbound, type="finished", result={
                "run_id": "run", "provider": "claude", "status": "succeeded", "text": "Ready.",
                "error": None, "tool_inventory": {"native_tools": [], "mcp_servers": []},
            })

    def test_app_tools_error_codes_match_app_specific_reasons(self):
        for reason, correct, wrong in (
            ("managed_mcp_conflict", "unsupported_setting", "provider_error"),
            ("app_server_lost", "provider_error", "unsupported_setting"),
        ):
            for code in (correct, wrong):
                with self.subTest(reason=reason, code=code):
                    inbound = InboundFrames("run", "claude", frozenset({"app_tools"}))
                    self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=CURRENT)
                    result = {"run_id": "run", "provider": "claude", "status": "failed", "text": None,
                              "error": {"code": code, "reason": reason, "message": "Synthetic."}}
                    if code == correct:
                        self.assertEqual(self.send(inbound, type="finished", result=result).result.error.code, code)
                    else:
                        with self.assertRaises(WireError):
                            self.send(inbound, type="finished", result=result)

    def test_missing_inventory_stays_unavailable(self):
        inbound = InboundFrames("run", "codex")
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=CURRENT)
        finished = self.send(inbound, type="finished", result={
            "run_id": "run", "provider": "codex", "status": "succeeded", "text": "Ready.", "error": None,
        })
        self.assertIsNone(finished.result.tool_inventory)

    def test_discovery_uses_selected_candidate_facts(self):
        info = entry("claude", bits=("app_tools",))
        checks = info._inventory.facts["feature_checks"]
        checks["run"]["app_tools"] = {"problem": "Awaiting qualification.", "minimum_version": None}
        del checks["interactive"]
        status, = info.feature_status(operation="run", permissions="app_tools")
        self.assertFalse(status.available)
        self.assertEqual(status.reason, "unqualified_platform")
        self.assertEqual(status.eligible_native_tools, ())

    def test_a_selected_part_reports_its_own_facts(self):
        parts = ("app_tools_multi_server", "app_tools_system_prompt")
        info = entry("claude", bits=("app_tools", *parts))
        checks = info._inventory.facts["feature_checks"]
        del checks["interactive"]
        checks["run"]["app_tools"] = {"problem": None, "minimum_version": "2.1.357"}
        for part in parts:
            for problem, minimum, available in (("Awaiting qualification.", None, False), (None, "2.1.357", True)):
                with self.subTest(part=part, available=available):
                    for other in parts:
                        checks["run"].pop(other, None)
                    checks["run"][part] = {"problem": problem, "minimum_version": minimum}
                    statuses = info.feature_status(operation="run", permissions="app_tools", selected=(part,))
                    self.assertEqual([(item.name, item.available) for item in statuses],
                                     [("app_tools", True), (part, available)])
            refused = next(item for item in info.feature_status(operation="run", selected=(part,)) if item.name == part)
            self.assertEqual((refused.available, refused.reason), (False, "unsupported_route"))
        tell(info, ("app_tools",))
        _, worker = info.feature_status(operation="run", permissions="app_tools", selected=parts[:1])
        self.assertEqual((worker.available, worker.reason), (False, "worker"))

    def test_turn_usage_is_a_selected_part_of_sessions_only(self):
        info = entry("claude", bits=(
            "app_tools", "interactive", "interactive_ephemeral", "interactive_app_tools", "turn_usage",
        ))
        checks = info._inventory.facts["feature_checks"]
        for name in ("run", "interactive"):
            checks[name]["app_tools"] = {"problem": None, "minimum_version": "2.1.357"}
        selectors = dict(permissions="app_tools", session="ephemeral", selected=("turn_usage",))
        for evidence, available in (((), False), (("turn_usage/app_tools/ephemeral/ask",), True)):
            with self.subTest(available=available):
                checks["interactive"]["evidence"] = list(evidence)
                statuses = info.feature_status(operation="interactive", **selectors)
                self.assertEqual([(item.name, item.available, item.live_verified) for item in statuses],
                                 [("app_tools", True, True), ("turn_usage", available, available)])
                run, = info.feature_status(operation="run", **selectors)
                self.assertEqual((run.name, run.available, run.reason), ("app_tools", False, "unsupported_combination"))


class AppToolsSessionTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.request = SessionRequest(
            "claude", self.root, permissions="app_tools", session="ephemeral", model="haiku",
            app_tools=AppToolsConfig(self.root / "app-server", ["", "--literal"], allowed_tools=["ping"]),
        )

    def test_session_config_is_public_but_omits_inapplicable_wire_fields(self):
        request = pickle.loads(pickle.dumps(self.request))
        frame = json.loads(encode_open_session("synthetic", request))
        self.assertEqual(frame["app_tools"], {
            "command": str(request.app_tools.command), "args": ["", "--literal"], "allowed_tools": ["ping"],
        })
        self.assertEqual(set(frame), {"type", "session_ref", "provider", "cwd", "permissions", "session", "model", "model_literal", "app_tools"})
        self.assertNotIn("--literal", repr(request))
        old = object.__new__(SessionRequest)
        old.__setstate__(request.__getstate__()[:-4])
        self.assertIsNone(old.app_tools)
        self.assertIsNone(old.system_prompt)

    async def test_preflight_refuses_incompatible_settings_before_the_core_starts(self):
        for changes, code in (
            ({"provider": "codex"}, "unsupported_setting"), ({"session": "persistent"}, "unsupported_setting"),
            ({"workspace_trusted": True}, "unsupported_setting"), ({"trust_workspace": False}, "unsupported_setting"),
            ({"approval_mode": "plan"}, "unsupported_setting"), ({"approval_policy": "auto_deny"}, "unsupported_setting"),
            ({"approval_timeout_seconds": 1}, "unsupported_setting"), ({"acknowledge_unrestricted": True}, "unsupported_setting"),
            ({"env_passthrough": ()}, "unsupported_setting"), ({"title": "Synthetic"}, "unsupported_setting"),
            ({"resume_session_id": "00000000-0000-4000-8000-000000000001"}, "unsupported_setting"),
            ({"native_tools": ["web_fetch"]}, "unsupported_setting"), ({"permissions": "user_cli"}, "unsupported_setting"),
            ({"app_tools": replace(self.request.app_tools, native_tools=["Read"])}, "unsupported_setting"),
            ({"app_tools": replace(self.request.app_tools, command="relative")}, "invalid_request"),
            ({"app_tools": None}, "invalid_request"),
            ({"system_prompt": ""}, "invalid_request"),
            ({"system_prompt": "text", "permissions": "user_cli", "app_tools": None}, "unsupported_setting"),
        ):
            with self.subTest(changes=changes), refused_run(self) as executables, \
                    self.assertRaises(RunSettingError) as caught:
                await Client(executables=executables).open_session(replace(self.request, **changes))
            self.assertEqual(caught.exception.code, code)

    def test_system_prompt_reaches_only_a_core_that_supports_it(self):
        request = replace(self.request, system_prompt="Synthetic house rules")
        self.assertNotIn("house rules", repr(request))
        self.assertEqual(json.loads(encode_open_session("s", request))["system_prompt"], "Synthetic house rules")
        self.assertNotIn("system_prompt", json.loads(encode_open_session("s", self.request)))
        features = [name for name in CURRENT if name != "app_tools_system_prompt"]
        hello = {"type": "hello", "protocol": 1, "core_version": "0.12.0", "features": features}
        operation = SessionOperation("s", request)
        with self.assertRaises(WireError) as caught:
            operation.inbound().accept(json.dumps(hello).encode())
        self.assertEqual((caught.exception.code, caught.exception.message), ("core_error", OLDER_CORE))
        features.append("app_tools_system_prompt")
        operation.inbound().accept(json.dumps(hello).encode())

    async def test_user_cli_requires_workspace_consent_before_launch(self):
        for request in (
            SessionRequest("claude", self.root),
            SessionRequest("codex", self.root, workspace_trusted=False),
        ):
            with self.subTest(provider=request.provider), refused_run(self) as executables, \
                    self.assertRaises(RunSettingError) as caught:
                await Client(executables=executables).open_session(request)
            self.assertEqual(caught.exception.code, "invalid_request")
            self.assertIn("workspace_trusted=True", caught.exception.message)

    async def test_real_core_refuses_unqualified_app_session_and_reports_it_in_discovery(self):
        system = host_os()
        self.assertIn(system, ("darwin", "linux", "win32"))
        machine = platform.machine().lower()
        architecture = {"amd64": "x64", "x86_64": "x64", "aarch64": "arm64"}.get(machine, machine)
        evidence = json.loads((REPOSITORY / "src/protocol/run-evidence.json").read_text("utf-8"))
        if any((row["os"], row["arch"]) == (system, architecture) for row in evidence["app_tools_session_routes"]):
            self.skipTest("this worker has passing evidence for the app session")
        core = real_core()
        executables = {
            "claude": install_fake(self.root, "claude", {"version": "2.1.353 (Claude Code)"}),
            "codex": install_fake(self.root, "codex", {"version": "codex-cli 0.178.0"}),
        }
        with patch.dict(os.environ, {CORE_PATH_VARIABLE: str(core)}):
            client = Client(executables=executables)
            session = await client.open_session(self.request)
            finished, = [event async for event in session.events()]
            self.assertEqual((finished.result.status, finished.result.error.code), ("failed", "unsupported_setting"))
            self.assertIn("pending live qualification", finished.result.error.message)
            self.assertEqual(launches(self.root, "claude"), [])
            codex, claude = await client.list_providers(operation="interactive")
        selectors = dict(operation="interactive", permissions="app_tools", session="ephemeral")
        app, = claude.feature_status(**selectors)
        _, usage = claude.feature_status(**selectors, selected=("turn_usage",))
        self.assertEqual((usage.name, usage.available, usage.live_verified), ("turn_usage", False, False))
        self.assertEqual((app.available, app.reason, app.live_verified), (False, "unqualified_platform", False))
        self.assertIn("pending live qualification", app.message)
        denied, = codex.feature_status(**selectors)
        self.assertEqual((denied.available, denied.reason), (False, "unsupported_route"))


if __name__ == "__main__":
    unittest.main()
