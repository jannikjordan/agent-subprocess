"""Native turn limits at the SDK request and settlement boundaries."""

from dataclasses import replace
import json
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _repository import CURRENT, OLDER_CORE
from _binaries import fake_core
from _scenarios import ScopedCoreTestMixin, checked_steps, install_sidecar, read_observations
from agent_subprocess import Client, Prompt, RunRequest, RunSettingError
from agent_subprocess import _client, _core, _run_rules
from agent_subprocess._wire import InboundFrames, WireError
from test_operation_discovery import entry, statuses


RUN_ID = "turn-limit-case"
HELLO = {"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": CURRENT}
PARTIAL = "Synthetic partial answer."


def cutoff():
    return {
        "run_id": RUN_ID, "provider": "claude", "status": "failed", "text": None,
        "error": {"code": "limit_turns", "message": "Native turn limit reached."},
        "limits_hit": ["max_turns"], "partial_text": PARTIAL,
    }


class TurnLimitWireTest(unittest.TestCase):
    def test_feature_check_requires_route_evidence_and_selected_cli_support(self):
        for qualified, problem, available in (
            (False, None, False),
            (True, "Selected CLI lacks --max-turns.", False),
            (True, None, True),
        ):
            candidate = entry("claude", bits=("max_turns", "native_tools"))
            facts = dict(candidate._feature_checks)
            run = dict(facts["run"])
            run["evidence"] = (("max_turns", "workspace_read", "ephemeral"),) if qualified else ()
            run["route_checks"] = (
                *run["route_checks"], ("workspace_read/ephemeral/max_turns", problem),
                ("workspace_read/ephemeral/web_search", None),
            )
            facts["run"] = tuple(run.items())
            object.__setattr__(candidate, "_feature_checks", tuple(facts.items()))
            evidence = _run_rules._tables.RUN_EVIDENCE | {
                ("max_turns", "claude", "darwin", "workspace_read", "ephemeral")
            }
            with (patch.object(_run_rules, "host_os", return_value="darwin"),
                  patch.object(_run_rules._tables, "RUN_EVIDENCE", evidence)):
                check = statuses(candidate, permissions="workspace_read")["max_turns"]
                self.assertEqual(check.available, available)
                self.assertEqual(check.code, None if available else "limit_unsupported")
                excluded = statuses(candidate, permissions="workspace_read", selected=("answer_deltas",))
                self.assertEqual(excluded["max_turns"].code, "limit_unsupported")
                if available:
                    self.assertTrue(statuses(candidate, permissions="workspace_read")["web_search"].available)
                    limited = statuses(candidate, permissions="workspace_read", selected=("max_turns",))
                    self.assertEqual(limited["web_search"].code, "limit_unsupported")

    def test_wire_partial_text_bound_counts_characters(self):
        partial = "ü" * (3 * 1024 * 1024)
        inbound = InboundFrames(RUN_ID, "claude", frozenset({"max_turns"}))
        inbound.accept(json.dumps(HELLO).encode())
        frame = {"type": "finished", "result": {**cutoff(), "partial_text": partial}}
        self.assertEqual(inbound.accept(json.dumps(frame, ensure_ascii=False).encode()).result.partial_text, partial)

    def test_cutoff_preserves_opted_in_tool_inventory(self):
        inbound = InboundFrames(RUN_ID, "claude", frozenset({"max_turns"}))
        hello = HELLO
        inbound.accept(json.dumps(hello).encode())
        inbound.select_tool_inventory()
        frame = {"type": "finished", "result": {
            **cutoff(), "tool_inventory": {"native_tools": ["Read"], "mcp_servers": []},
        }}
        result = inbound.accept(json.dumps(frame).encode()).result
        self.assertEqual(result.limits_hit, ("max_turns",))
        self.assertEqual(result.tool_inventory.native_tools, ("Read",))

    def test_limit_fields_and_codes_are_gated(self):
        complete = cutoff()
        invalid = [
            (complete, ()),
            ({key: value for key, value in complete.items() if key != "partial_text"}, ("max_turns",)),
            ({key: value for key, value in complete.items() if key != "limits_hit"}, ("max_turns",)),
            ({**complete, "limits_hit": []}, ("max_turns",)),
            ({**complete, "partial_text": None}, ("max_turns",)),
            ({**complete, "status": "cancelled"}, ("max_turns",)),
            ({**complete, "error": {"code": "provider_error", "message": "Failure."}}, ("max_turns",)),
            ({**complete, "error": {"code": "limit_turns", "message": "Limit.", "remedy": "Omit it."}}, ("max_turns",)),
        ]
        refusal = {key: value for key, value in complete.items() if key not in ("limits_hit", "partial_text")}
        refusal["error"] = {"code": "limit_unsupported", "message": "Unavailable."}
        invalid.append((refusal, ("max_turns",)))
        for result, opt_ins in invalid:
            with self.subTest(result=result, opt_ins=opt_ins):
                inbound = InboundFrames(RUN_ID, "claude", frozenset(opt_ins))
                inbound.accept(json.dumps(HELLO).encode())
                with self.assertRaises(WireError):
                    inbound.accept(json.dumps({"type": "finished", "result": result}).encode())

    def test_unqualified_requests_and_invalid_counts_are_refused_statically(self):
        candidate = RunRequest("claude", Path.cwd(), Prompt.text("Synthetic."), permissions="workspace_read", max_turns=1)
        _run_rules.preflight(candidate, os="darwin")
        evidence = _run_rules._tables.RUN_EVIDENCE - {
            ("max_turns", "claude", "darwin", "workspace_read", "ephemeral")
        }
        for os_name, rows in (("linux", _run_rules._tables.RUN_EVIDENCE), ("win32", _run_rules._tables.RUN_EVIDENCE),
                              ("darwin", evidence)):
            with (self.subTest(os=os_name), patch.object(_run_rules._tables, "RUN_EVIDENCE", rows),
                  self.assertRaises(RunSettingError) as refused):
                _run_rules.preflight(candidate, os=os_name)
            self.assertEqual(refused.exception.code, "limit_unsupported")
            self.assertTrue(refused.exception.remedy)
        for options in ({"provider": "codex"}, {"permissions": "prompt_only"},
                        {"permissions": "user_cli", "workspace_trusted": True}, {"answer_deltas": True},
                        {"output_schema": {}}, {"session": "persistent"}):
            with self.subTest(options=options), self.assertRaises(RunSettingError) as refused:
                _run_rules.preflight(replace(candidate, **options), eligible=lambda *_: True, os="darwin")
            self.assertEqual(refused.exception.code, "limit_unsupported")
        for value in (0, -1, True, 1.0, "1", 2**31):
            with self.subTest(value=value), self.assertRaises(RunSettingError) as refused:
                _run_rules.preflight(replace(candidate, max_turns=value), os="darwin")
            self.assertEqual(refused.exception.code, "invalid_request")
        for options in ({"approval_timeout_seconds": -1}, {"approval_policy": "malformed"},
                        {"session": "malformed"}, {"resume_session_id": "malformed"}):
            with self.subTest(options=options), self.assertRaises(RunSettingError) as refused:
                _run_rules.preflight(replace(candidate, provider="codex", **options), os="darwin")
            self.assertEqual(refused.exception.code, "invalid_request")


class TurnLimitTransportTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def simulate(self, root, features, result, *, requested):
        binary = root / ("core.exe" if os.name == "nt" else "core")
        steps = [{"emit": {**HELLO, "features": features}}]
        if result is not None:
            steps.extend(checked_steps(RUN_ID))
        if result is None:
            steps.append({"read_stdin": {}})
        else:
            steps.extend([{"read_stdin": {"lines": 1}}, {"emit": {"type": "finished", "result": result}}])
        install_sidecar(fake_core(), binary, {"stdin": "on_demand", "steps": steps}, "observed.jsonl")
        request = RunRequest("claude", root, Prompt.text("Synthetic."), permissions="workspace_read", max_turns=requested)
        route = ("max_turns", "claude", "darwin", "workspace_read", "ephemeral")
        evidence = _run_rules._tables.RUN_EVIDENCE | {route}
        with (patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}),
              patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN_ID)),
              patch.object(_run_rules, "host_os", return_value="darwin"),
              patch.object(_run_rules._tables, "RUN_EVIDENCE", evidence)):
            async with Client().start(request) as run:
                events = [event async for event in run.events()]
                settled = await run.wait()
        reads = read_observations(root / "observed.jsonl")
        data = b"".join(bytes.fromhex(item["hex"]) for item in reads if item["event"] == "read")
        return settled, events, data

    async def test_old_core_refuses_before_writing_a_request(self):
        async with self.case_directory() as directory:
            result, _, data = await self.simulate(Path(directory).resolve(), [], None, requested=1)
        self.assertEqual(result.status, "failed")
        self.assertEqual((result.error.code, result.error.message), ("core_error", OLDER_CORE))
        self.assertEqual(data, b"")

    async def test_cutoff_delivers_partial_text_without_exposing_it_in_repr(self):
        async with self.case_directory() as directory:
            result, events, data = await self.simulate(
                Path(directory).resolve(), CURRENT, cutoff(), requested=1,
            )
        self.assertEqual(json.loads(data.splitlines()[-1])["max_turns"], 1)
        self.assertEqual(result.error.code, "limit_turns", result)
        self.assertEqual(result.limits_hit, ("max_turns",))
        self.assertEqual(result.partial_text, PARTIAL)
        self.assertIs(events[-1].result, result)
        self.assertNotIn(PARTIAL, repr(result))
        self.assertNotIn(PARTIAL, repr(events[-1]))

    async def test_default_request_omits_turn_limit(self):
        terminal = {"run_id": RUN_ID, "provider": "claude", "status": "succeeded", "text": "Ready.", "error": None}
        async with self.case_directory() as directory:
            result, _, data = await self.simulate(Path(directory).resolve(), CURRENT, terminal, requested=None)
        self.assertNotIn("max_turns", json.loads(data.splitlines()[-1]))
        self.assertEqual(result.limits_hit, ())
        self.assertIsNone(result.partial_text)
