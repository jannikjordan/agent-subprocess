"""Run entry refuses static exclusions before handles, payloads or processes."""

import asyncio
import dataclasses
import json
import tempfile
import unittest
from os import environ
from pathlib import Path
from collections.abc import Mapping
from unittest.mock import patch

from _binaries import real_core
from _refused import assert_hides_run_id, refused_run
from _scenarios import install_fake, observations
from agent_subprocess import Client, FeatureStatus, Prompt, ProviderInfo, RunRequest, RunSettingError, Session
from agent_subprocess import _client, _run_rules
from test_run_rules import SCHEMA_FRESH, REPORTS_FRESH, expected_alternative

ID = "00000000-0000-0000-0000-000000000000"
COMBINED = "Claude cannot combine structured output (output_schema), task reports (reports) in one run. "


class Poison(Mapping):
    """An excluded payload must never be copied, iterated or converted."""

    def __len__(self):
        raise AssertionError("measured payload")

    def __getitem__(self, key):
        raise AssertionError("read payload")

    def __iter__(self):
        raise AssertionError("visited payload")

    def __str__(self):
        raise AssertionError("converted payload")

    def __deepcopy__(self, memo):
        raise AssertionError("copied payload")


def request(**settings):
    """A selection whose prompt and specs are not validated during construction."""
    return RunRequest("claude", ".", Prompt.text("Synthetic."), **settings)


def packaged_cases():
    """Independent literals shared by operation entry and attributed wire checks."""
    from sys import platform
    os = "linux" if platform.startswith("linux") else platform
    label = {"darwin": "macOS", "linux": "Linux", "win32": "Windows"}[os]
    schema = expected_alternative("output_schema", "claude", os, SCHEMA_FRESH)
    reports = expected_alternative("reports", "codex", os, REPORTS_FRESH)
    profile = "workspace_read" if os == "darwin" else "prompt_only"
    # Persistent prompt_only schemas are qualified on every OS, so only an unverified profile refuses.
    # Off macOS workspace_read itself is refused; the cases below cover that.
    if os == "darwin":
        yield {"output_schema": {"type": "string"}, "session": "persistent", "permissions": profile}, (
            f'Claude structured output (output_schema) is unverified for permissions="{profile}" '
            f"with fresh persistent on {label} in this build. " + schema)
    yield {"provider": "codex", "reports": {}, "session": "persistent"}, (
        "Codex task reports (reports) require fresh ephemeral exec instructions. " + reports)
    claude_reports = "" if os == "darwin" else (
        "Requires a Claude build and worker advertising reports for prompt_only and fresh ephemeral. ")
    yield {"reports": {}, "permissions": profile}, (
        f'Claude task reporting (reports) is unverified for permissions="{profile}" '
        f"with fresh ephemeral on {label} in this build. {claude_reports}" + REPORTS_FRESH)
    if os != "darwin":
        message = (
            f'Claude structured output (output_schema) cannot use permissions="workspace_read" on {label}. '
            "Workspace reads require macOS. " + schema)
        yield {"permissions": "workspace_read", "output_schema": None}, message
        yield {"permissions": "workspace_read", "session": "persistent", "output_schema": {"type": "string"}}, message
    codex_schema = expected_alternative("output_schema", "codex", os, SCHEMA_FRESH)
    overlap = ("Codex cannot combine structured output (output_schema), task reports (reports) in one run. "
               "Codex task reports (reports) require fresh ephemeral exec instructions. ")
    if os != "darwin":
        overlap += (f'Codex structured output (output_schema), task reports (reports) cannot use permissions="workspace_read" '
                    f"on {label}. Workspace reads require macOS. ")
    yield {"provider": "codex", "permissions": "workspace_read", "session": "persistent",
           "output_schema": {}, "reports": {}}, overlap + codex_schema + " " + reports


SYSTEMS = ("darwin", "linux", "win32")


def evidence_off() -> dict:
    """The debug core's hook that withdraws the evidence of every run feature."""
    rows = [f"{provider}:{feature}" for provider in ("claude", "codex")
            for feature in ("output_schema", "reports", "answer_deltas")]
    return {"AGENT_SUBPROCESS_CORE_TEST_EVIDENCE_OFF": ",".join(rows)}


class EntryTest(unittest.IsolatedAsyncioTestCase):
    async def assert_entry_failure(self, selection, code, message, *, os=None, eligible=True):
        """Refuse through every entry. The core decides for the system it runs on,
        so a row written for another system is asserted there."""
        host = _run_rules.host_os()
        self.assertIn(host, SYSTEMS)
        if os is not None:
            self.assertIn(os, SYSTEMS)
            if os != host:
                return
        for path in ("direct", "start", "run"):
            with self.subTest(path=path), refused_run(self) as executables, \
                    patch.dict(environ, {} if eligible else evidence_off()):
                client = Client(executables=executables)
                transport = _client.CoreTransport
                with patch.object(_client, "CoreTransport", wraps=transport) as built, \
                        self.assertRaises(RunSettingError) as caught:
                    if path == "direct":
                        Session(selection, executables["claude"])
                    elif path == "start":
                        async with client.start(selection):
                            self.fail("preflight yielded a handle")
                    else:
                        await client.run(selection)
                self.assertIs(type(caught.exception), RunSettingError)
                self.assertEqual((caught.exception.code, caught.exception.message, str(caught.exception)),
                                 (code, message, message))
                assert_hides_run_id(self, caught.exception)
                if path == "direct":
                    built.assert_not_called()

    async def test_packaged_rows_have_identical_entry_and_wire_messages(self):
        for fields, message in packaged_cases():
            fields = dict(fields)
            provider = fields.pop("provider", "claude")
            # None is absent in Python; any non-None payload requests the feature.
            if fields.get("output_schema", False) is None:
                fields["output_schema"] = Poison()
            await self.assert_entry_failure(dataclasses.replace(request(**fields), provider=provider),
                                            "unsupported_setting", message)

    def test_python_encodes_recognized_run_fields_once(self):
        from agent_subprocess import _wire, ReportSpec, ReportType
        schema = {"type": "object", "properties": {"ok": {"type": "boolean"}},
                  "required": ["ok"], "additionalProperties": False}
        reports = ReportSpec((ReportType("done", {"ok": "boolean"}),))
        for features in ({"output_schema": schema}, {"reports": reports}):
            selection = request(session="persistent", resume_session_id=ID, **features)
            pairs = json.loads(_wire.encode_run("preflight", selection), object_pairs_hook=list)
            keys = [name for name, value in pairs]
            self.assertEqual(len(keys), len(set(keys)))
            for name in ("permissions", "deadline_seconds", "session", "resume_session_id", *features):
                self.assertEqual(keys.count(name), 1)

    async def test_combined_poison_payloads_precede_copy_iteration_and_prompt_encoding(self):
        selection = request(output_schema=Poison(), reports=Poison())
        selection = dataclasses.replace(selection, prompt=Poison(), model=Poison())
        await self.assert_entry_failure(selection, "unsupported_setting", COMBINED + SCHEMA_FRESH + " " + REPORTS_FRESH,
                                        os="darwin")

    async def test_packaged_combination_matches_the_raw_wire_literal(self):
        await self.assert_entry_failure(request(output_schema=Poison(), reports=Poison()), "unsupported_setting",
            COMBINED + expected_alternative("output_schema", "claude", _run_rules.host_os(), SCHEMA_FRESH) + " "
            + ("" if _run_rules.host_os() == "darwin" else
               "Requires a Claude build and worker advertising reports for prompt_only and fresh ephemeral. ")
            + REPORTS_FRESH)

    async def test_every_static_reason_and_overlap_has_exact_words(self):
        await self.assert_entry_failure(
            dataclasses.replace(request(reports=Poison(), session="persistent", permissions="workspace_read"), provider="codex"),
            "unsupported_setting", "Codex task reports (reports) require fresh ephemeral exec instructions. "
            'Codex task reports (reports) cannot use permissions="workspace_read" on Linux. Workspace reads require macOS. '
            "Requires a Codex build and worker advertising reports for prompt_only and fresh ephemeral. " + REPORTS_FRESH,
            os="linux", eligible=False,
        )
        await self.assert_entry_failure(
            request(output_schema=Poison(), permissions="workspace_read"), "unsupported_setting",
            'Claude structured output (output_schema) cannot use permissions="workspace_read" on Windows. '
            "Workspace reads require macOS. Requires a Claude build and worker advertising output_schema for "
            "prompt_only and fresh ephemeral. " + SCHEMA_FRESH, os="win32", eligible=False,
        )
        for feature, label, remedy in (("output_schema", "structured output (output_schema)", SCHEMA_FRESH),
                                       ("reports", "task reporting (reports)", REPORTS_FRESH)):
            await self.assert_entry_failure(request(**{feature: Poison()}), "unsupported_setting",
                f'Claude {label} is unverified for permissions="prompt_only" with fresh ephemeral on macOS in this build. '
                f"Requires a Claude build and worker advertising {feature} for prompt_only and fresh ephemeral. {remedy}",
                os="darwin", eligible=False)

    async def test_selector_domains_and_first_error_precede_poison_payloads(self):
        cases = [
            ({"deadline_seconds": True, "permissions": "private-value"}, "The deadline must be a finite number of seconds above zero."),
            ({"permissions": "private-value", "session": "private-value"}, "Invalid permissions. Expected prompt_only, workspace_read or user_cli."),
            ({"permissions": None}, "Invalid permissions. Expected prompt_only, workspace_read or user_cli."),
            ({"session": None, "resume_session_id": "private-value"}, "Invalid session. Expected ephemeral or persistent."),
            ({"resume_session_id": False}, "Invalid resume_session_id. Expected a lowercase UUID."),
            ({"resume_session_id": ID}, 'resume_session_id requires session="persistent". Remove resume_session_id to start fresh.'),
        ]
        for selectors, message in cases:
            await self.assert_entry_failure(request(output_schema=Poison(), reports=Poison(), **selectors), "invalid_request", message)

    async def test_valid_selection_reaches_transport_and_runtime_errors_stay_results(self):
        from agent_subprocess import RunError, RunResult
        from agent_subprocess._wire import Finished

        def fail_runtime(core, operation, on_frame, *, on_settled, **_sinks):
            result = RunResult(operation.run_id, "claude", "failed", error=RunError("unsupported_setting", "Runtime capability unavailable."))
            on_settled(Finished(result, opt_ins=frozenset({"output_schema"})))
            return unittest.mock.Mock()

        allowed = unittest.mock.AsyncMock()
        with patch.object(_client.Session, "_asked", allowed), \
                patch.object(_client, "CoreTransport", side_effect=fail_runtime) as transport:
            async with Client().start(request(output_schema={"type": "object"})) as handle:
                result = await handle.wait()
                self.assertEqual(result.error.message, "Runtime capability unavailable.")
                self.assertEqual([event.kind async for event in handle.events()], ["finished"])
            transport.assert_called_once()

    async def test_static_discovery_uses_the_same_rules_and_is_immutable(self):
        with patch.object(_run_rules, "host_os", return_value="darwin"):
            info = ProviderInfo("codex")
            checks = info.feature_status()
            self.assertEqual(tuple(check.name for check in checks), ("output_schema", "reports", "answer_deltas"))
            self.assertTrue(all(check.available and check.code is None for check in checks[:2]))
            self.assertIn("developer_instructions", checks[1].deferred_checks)
            blocked = info.feature_status(session="persistent")
            self.assertFalse(blocked[1].available)
            await self.assert_entry_failure(dataclasses.replace(request(reports=Poison(), session="persistent"), provider="codex"),
                                            blocked[1].code, blocked[1].message, os="darwin")
            selected = ProviderInfo("claude").feature_status(selected=("output_schema",))
            self.assertIn(COMBINED, selected[1].message)
            self.assertIs(type(checks[0]), FeatureStatus)
            with self.assertRaises(dataclasses.FrozenInstanceError):
                checks[0].available = False


class WireTest(unittest.IsolatedAsyncioTestCase):
    async def wire(self, fields, *, raw=None):
        """Use the real core with an absent override: static refusal wins discovery."""
        process = await asyncio.create_subprocess_exec(str(real_core()), stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            hello = json.loads(await asyncio.wait_for(process.stdout.readline(), 15))
            self.assertEqual(hello["type"], "hello")
            frame = dict(type="run", run_id="preflight", provider="claude", cwd=".", prompt="Synthetic.",
                         permissions="prompt_only", deadline_seconds=20, executable=[str(Path.cwd() / "absent-synthetic-cli")]) | fields
            process.stdin.write((raw or json.dumps(frame)).encode() + b"\n")
            await process.stdin.drain()
            result = json.loads(await asyncio.wait_for(process.stdout.readline(), 15))
            self.assertEqual(result["type"], "finished", result)
            process.stdin.close()
            rest, diagnostics = await asyncio.wait_for(process.communicate(), 15)
            self.assertEqual(rest, b"")
            self.assertEqual(diagnostics, b"")
            self.assertEqual(process.returncode, 0)
            return result["result"]["error"]
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()

    async def test_packaged_rows_have_identical_entry_and_wire_messages(self):
        for fields, message in packaged_cases():
            with self.subTest(fields=fields):
                self.assertEqual(await self.wire(fields), {"code": "unsupported_setting", "message": message})

    async def test_attributed_wire_refuses_combination_before_invalid_payload(self):
        # The installed core has a fixture-independent packaged matrix.
        prefix = COMBINED
        os = _run_rules.host_os()
        schema = expected_alternative("output_schema", "claude", os, SCHEMA_FRESH)
        reports = expected_alternative("reports", "claude", os, REPORTS_FRESH)
        error = await self.wire({"output_schema": None, "reports": {"malformed": True}})
        self.assertEqual(error, {"code": "unsupported_setting", "message": prefix + schema + " " + reports})

    async def test_overflowing_numeric_selectors_keep_their_attributed_error(self):
        expected = {
            "deadline_seconds": "The deadline must be a finite number of seconds above zero.",
            "permissions": "Invalid permissions. Expected prompt_only, workspace_read or user_cli.",
            "session": "Invalid session. Expected ephemeral or persistent.",
            "resume_session_id": "Invalid resume_session_id. Expected a lowercase UUID.",
        }
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            executable = install_fake(root, "claude", {"run": {"steps": []}})
            for features in ({"output_schema": {}}, {"reports": {}}, {"output_schema": {}, "reports": {}}):
                for parameter, message in expected.items():
                    with self.subTest(features=features, parameter=parameter):
                        frame = dict(type="run", run_id="preflight", provider="claude", cwd=str(root),
                                     prompt="Synthetic.", permissions="prompt_only", deadline_seconds=20,
                                     executable=executable, **features)
                        frame[parameter] = "overflow-selector"
                        raw = json.dumps(frame).replace('"overflow-selector"', "1e1000")
                        self.assertEqual(await self.wire({}, raw=raw), {"code": "invalid_request", "message": message})
                        self.assertEqual(observations(root, "claude"), [], "a provider was launched")

    async def test_repeated_run_fields_fail_before_selectors_and_mode_rules(self):
        expected = {"code": "invalid_request", "message": "The SDK sent an invalid protocol frame."}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            executable = install_fake(root, "claude", {"run": {"steps": []}})
            base = dict(type="run", run_id="preflight", provider="claude", cwd=str(root),
                        prompt="Synthetic.", permissions="prompt_only", deadline_seconds=20,
                        executable=executable, output_schema={}, reports={})
            values = base | {"model": "synthetic", "effort": "low", "session": "persistent", "resume_session_id": ID}
            for parameter, value in values.items():
                tokens = [json.dumps(value), json.dumps(value)]
                if parameter not in ("type", "run_id", "provider"):
                    sequences = [["1e1000", tokens[-1]], [tokens[0], "1e1000"], tokens]
                else:
                    sequences = [tokens]
                for sequence in sequences:
                    for features_first in (True, False):
                        with self.subTest(parameter=parameter, sequence=sequence, features_first=features_first):
                            frame = dict(base)
                            frame.pop(parameter, None)
                            fields = json.dumps(frame)[1:-1]
                            repeated = ",".join(json.dumps(parameter) + ":" + token for token in sequence)
                            raw = "{" + (fields + "," + repeated if features_first else repeated + "," + fields) + "}"
                            self.assertEqual(await self.wire({}, raw=raw), expected)
                            self.assertEqual(observations(root, "claude"), [], "a provider was launched")
            frame = dict(base)
            frame.pop("deadline_seconds")
            fields = json.dumps(frame)[1:-1]
            for duplicate in (
                '"deadline_seconds":1e1000,"deadline_seconds":20,"deadline_seconds":30',
                r'"deadline_seconds":1e1000,"deadl\u0069ne_seconds":20',
                '"deadline_seconds":0,"deadline_seconds":20',
            ):
                self.assertEqual(await self.wire({}, raw="{" + duplicate + "," + fields + "}"), expected)
            for parameter in ("cwd", "prompt", "model", "effort", "executable"):
                frame = base | {parameter: "overflow-selector"}
                raw = json.dumps(frame).replace('"overflow-selector"', "1e1000")
                self.assertEqual(await self.wire({}, raw=raw), expected)
            self.assertEqual(observations(root, "claude"), [], "a provider was launched")
            error = await self.wire({}, raw=json.dumps(base)[:-1] + ',"ignored":1e1000,"ignored":20}')
            self.assertEqual(error["code"], "unsupported_setting")
            self.assertTrue(error["message"].startswith(COMBINED))

    async def test_wire_selector_errors_and_malformed_envelope_precede_exclusion(self):
        fields = {"output_schema": {}, "reports": {}}
        for selector, value, message in (
            ("deadline_seconds", False, "The deadline must be a finite number of seconds above zero."),
            ("permissions", "private-value", "Invalid permissions. Expected prompt_only, workspace_read or user_cli."),
            ("session", None, "Invalid session. Expected ephemeral or persistent."),
            ("resume_session_id", None, "Invalid resume_session_id. Expected a lowercase UUID."),
            ("resume_session_id", ID, 'resume_session_id requires session="persistent". Remove resume_session_id to start fresh.'),
        ):
            self.assertEqual(await self.wire(fields | {selector: value}), {"code": "invalid_request", "message": message})
        error = await self.wire(fields | {"prompt": None})
        self.assertEqual(error, {"code": "invalid_request", "message": "The SDK sent an invalid protocol frame."})

    async def test_eligible_bad_payload_is_a_result_and_plain_legacy_refusals_stay_results(self):
        real_core()
        result = await Client(executables={"claude": Path.cwd() / "absent-synthetic-cli"}).run(request(resume_session_id=ID))
        self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"))
        # Route-excluded tests above never reach this payload error.
        result = await Client().run(request(output_schema=[]))
        self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"))
