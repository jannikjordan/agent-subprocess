"""App tool request and typed inventory wire checks."""

from dataclasses import fields, replace
import json
from pathlib import Path
import pickle
import tempfile
import unittest

from _repository import REPOSITORY

from agent_subprocess import AppToolEvent, AppToolsConfig, McpServer, Prompt, ProviderInfo, RunRequest, RunSettingError, ToolInventory
from agent_subprocess._run_rules import preflight
from agent_subprocess._wire import InboundFrames, WireError, prepare_run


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
        with self.assertRaises(RunSettingError) as preflight_error:
            preflight(request)
        self.assertEqual(preflight_error.exception.code, "limit_unsupported")
        with self.assertRaises(WireError) as wire_error:
            prepare_run("run", request, None)
        self.assertEqual(wire_error.exception.code, "limit_unsupported")

    def test_older_core_refuses_before_sending_app_config(self):
        _, opt_ins = prepare_run("run", self.request, None)
        inbound = InboundFrames("run", "claude", opt_ins)
        with self.assertRaises(WireError):
            self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=["run_usage"])

    def test_typed_tool_inventory_and_events(self):
        provider = "claude"
        inbound = InboundFrames("run", provider, frozenset({"app_tools"}))
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=["app_tools", "tool_inventory"])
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

    def test_auth_source_deferral_is_documented(self):
        providers = (REPOSITORY / "docs/providers.md").read_text(encoding="utf-8")
        self.assertIn("App-tool runs currently return `None` for `auth_source`.", providers)

    def test_rejects_unsolicited_terminal_inventory(self):
        inbound = InboundFrames("run", "claude")
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=["tool_inventory"])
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
                    self.send(inbound, type="hello", protocol=1, core_version="0.11.0", features=["app_tools"])
                    result = {"run_id": "run", "provider": "claude", "status": "failed", "text": None,
                              "error": {"code": code, "reason": reason, "message": "Synthetic."}}
                    if code == correct:
                        self.assertEqual(self.send(inbound, type="finished", result=result).result.error.code, code)
                    else:
                        with self.assertRaises(WireError):
                            self.send(inbound, type="finished", result=result)

    def test_missing_inventory_stays_unavailable(self):
        inbound = InboundFrames("run", "codex")
        self.send(inbound, type="hello", protocol=1, core_version="0.11.0")
        finished = self.send(inbound, type="finished", result={
            "run_id": "run", "provider": "codex", "status": "succeeded", "text": "Ready.", "error": None,
        })
        self.assertIsNone(finished.result.tool_inventory)

    def test_discovery_uses_selected_candidate_facts(self):
        info = ProviderInfo("claude")
        object.__setattr__(info, "_hello_features", ("app_tools",))
        object.__setattr__(info, "_feature_checks", (("run", (("app_tools", ("Awaiting qualification.", None)),)),))
        status, = info.feature_status(operation="run", permissions="app_tools")
        self.assertFalse(status.available)
        self.assertEqual(status.reason, "unqualified_platform")
        self.assertEqual(status.eligible_native_tools, ())


if __name__ == "__main__":
    unittest.main()
