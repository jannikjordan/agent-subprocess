"""Configured manual runs use the public run handle and shared receipt dispatcher."""

import asyncio
import dataclasses
import json
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _repository import CURRENT
from _binaries import fake_core, real_core
from _scenarios import (ScopedCoreTestMixin, checked_steps, install_fake, install_sidecar, observations,
                        open_observations)
from _policy_cells import CODEX_OPEN
from _asking import evidence_off, own_rows, preflight
from _binaries import needs_debug_core
from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, RunUsage
from agent_subprocess import _client, _core, _protocol_tables, _run_rules
from agent_subprocess._wire import InboundFrames, WireError, prepare_run
from test_operation_discovery import entry, statuses

RUN = 'configured'


def control(provider, sequence, event_kind, **data):
    return dict(type='session_event', session_ref=RUN, provider=provider,
                sequence=sequence, turn_id=None if event_kind == 'command_result' else 't1', kind=event_kind, data=data)


class ConfiguredSelectionTest(unittest.TestCase):
    def request(self, provider='claude', **changes):
        return RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli',
                          workspace_trusted=True, **changes)

    def test_live_cells_and_typed_refusals_match_generated_evidence(self):
        root = Path(__file__).resolve().parents[3]
        rows = json.loads((root / 'src/protocol/run-evidence.json').read_text())['configured_routes']
        self.assertEqual(len(rows), 12)
        for row in rows:
            enabled = True
            self.assertEqual((row['status'], row['enabled']), ('PASS', True) if enabled else ('PROVISIONAL', False))
            key = tuple(row[k] for k in ('feature', 'provider', 'os', 'permissions', 'retention'))
            self.assertEqual(key in _protocol_tables.RUN_EVIDENCE, enabled)
        for system in own_rows('linux', 'win32', 'darwin'):
            with patch.object(_run_rules, 'host_os', return_value=system):
                for provider in ('claude', 'codex'):
                    for settings in ({}, dict(answer_deltas=True), dict(approval_policy='auto_deny'), dict(approval_policy='auto_approve')):
                        request = self.request(provider, **settings)
                        enabled = provider == 'claude' or system in CODEX_OPEN or settings.get('approval_policy') != 'auto_approve'
                        if enabled:
                            preflight(request)
                        else:
                            with self.assertRaises(RunSettingError) as error:
                                preflight(request)
                            self.assertEqual(error.exception.code, 'unsupported_setting')
                            if settings.get('answer_deltas'):
                                self.assertIn('answer_deltas=True', error.exception.message)
                                self.assertIn('unverified', error.exception.message)
                            else:
                                message = (_protocol_tables.POLICY_DISABLED[('run', provider, system, 'ask', 'ephemeral', settings['approval_policy'])] if 'approval_policy' in settings else _run_rules.CONFIGURED_UNAVAILABLE)
                                self.assertEqual(error.exception.message, message)

    @needs_debug_core
    def test_consent_precedes_evidence_and_excluded_settings(self):
        for value in (False, None, 1, 'true'):
            with self.subTest(value=value), self.assertRaises(RunSettingError) as error:
                preflight(dataclasses.replace(self.request(), workspace_trusted=value))
            self.assertEqual(error.exception.code, 'invalid_request')
        for settings in (dict(session='persistent'), dict(answer_deltas=True), dict(output_schema={}), dict(approval_policy='auto_deny')):
            with evidence_off('claude:run_user_cli', 'claude:answer_deltas'), self.subTest(settings=settings), self.assertRaises(RunSettingError) as error:
                preflight(self.request(**settings))
            self.assertEqual(error.exception.code, 'unsupported_setting')

    def test_control_frames_require_configured_opt_in_and_share_sequence(self):
        decoder = InboundFrames(RUN, 'claude')
        decoder.accept(json.dumps(dict(type='hello', protocol=1, core_version='0.6.0', features=CURRENT)).encode())
        with self.assertRaises(WireError):
            decoder.accept(json.dumps(control('claude', 1, 'command_result', command_id='c', outcome='accepted', error=None)).encode())
        frame, bits = prepare_run(RUN, self.request(), None)
        self.assertIn('workspace_trusted', bits)
        self.assertIs(json.loads(frame)['workspace_trusted'], True)

    def test_discovery_uses_run_evidence_without_chat_bits(self):
        for provider in ('claude', 'codex'):
            evidence = frozenset({('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral')})
            candidate = entry(provider, bits=('run_user_cli',))
            facts = dict(candidate._feature_checks)
            run = dict(facts['run'])
            run['evidence'] = (('run_user_cli', 'user_cli', 'ephemeral'),)
            run['route_checks'] = (('user_cli/ephemeral', None),)
            object.__setattr__(candidate, '_feature_checks', (('run', tuple(run.items())),))
            with patch.object(_protocol_tables, 'RUN_EVIDENCE', evidence):
                checks = statuses(candidate, permissions='user_cli')
                self.assertTrue(checks['text'].available)
                self.assertTrue(checks['approval_forwarding'].available)
                self.assertFalse(checks['answer_deltas'].available)
                self.assertFalse(checks['auto_deny'].available)
                object.__setattr__(candidate, '_hello_features', ())
                self.assertEqual(statuses(candidate, permissions='user_cli')['text'].code, 'core_error')

    def test_generator_requires_passing_evidence_and_enables_only_one_cell(self):
        import importlib.util
        import tempfile
        root = Path(__file__).resolve().parents[3]
        spec = importlib.util.spec_from_file_location('configured_generator', root / 'scripts/checks/gen_protocol_tables.py')
        generator = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(generator)
        rows = json.loads((root / 'src/protocol/run-evidence.json').read_text())
        rows['usage_routes'] = []
        for row in rows['configured_routes']:
            row.update(status='PROVISIONAL', enabled=False)
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory) / 'evidence.json'
            with patch.object(generator, 'RUN_EVIDENCE', evidence):
                rows['configured_routes'][0]['enabled'] = True
                evidence.write_text(json.dumps(rows))
                with self.assertRaises(ValueError):
                    generator.run_mode()
                rows['configured_routes'][0]['status'] = 'PASS'
                evidence.write_text(json.dumps(rows))
                activated = [row for row in generator.run_mode()['evidence'] if row[0] == 'run_user_cli']
                self.assertEqual(activated, [('run_user_cli', 'claude', 'darwin', 'user_cli', 'ephemeral')])
                rows['configured_routes'].append(rows['configured_routes'][0])
                evidence.write_text(json.dumps(rows))
                with self.assertRaises(ValueError):
                    generator.run_mode()


class ConfiguredPublicRunTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_workspace_trust_remedy_survives_run_wire(self):
        message = ('Codex user configuration requires an already trusted workspace. '
                   'Review workspace trust in Codex before requesting permissions="user_cli".')
        await self.failed_run_reaches_the_app('codex', 'unsupported_setting', message)

    async def test_busy_native_session_reaches_a_fresh_configured_run(self):
        # The core claims the ID the CLI reports, so a run that names no session can be busy.
        await self.failed_run_reaches_the_app(
            'claude', 'session_busy', 'Another library operation is writing to this session.')

    async def failed_run_reaches_the_app(self, provider, code, message):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            binary = root / ('test-core.exe' if os.name == 'nt' else 'test-core')
            install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=CURRENT)},
                *checked_steps(RUN, True),
                {'read_stdin': {'lines': 1}},
                {'emit': dict(type='finished', result=dict(run_id=RUN, provider=provider, status='failed', text=None,
                    error=dict(code=code, message=message)))},
            ]}, 'observed.jsonl')
            evidence = frozenset({('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral')})
            with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(_protocol_tables, 'RUN_EVIDENCE', evidence), patch.object(_client.uuid, 'uuid4', return_value=SimpleNamespace(hex=RUN)):
                async with Client().start(RunRequest(provider, root, Prompt.text('Synthetic'), permissions='user_cli', workspace_trusted=True)) as run:
                    result = await run.wait()
                self.assertEqual(result.error.code, code)
                self.assertEqual(result.error.message, message)

    async def test_reply_inside_iteration_requires_only_manual_wire_bit(self):
        await self.reply_case(False)

    async def test_configured_credit_reply_and_barrier(self):
        await self.reply_case(True, usage=True)

    async def test_configured_tool_only_result_preserves_the_approval_receipt(self):
        await self.reply_case(True, text='')

    async def reply_case(self, credited, text='Answer', usage=False):
        for provider in ('claude', 'codex'):
            with self.subTest(provider=provider):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ('test-core.exe' if os.name == 'nt' else 'test-core')
                    features = [*CURRENT, *(['interactive_event_credit'] if credited else [])]
                    steps = [
                        {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=features)},
                        *checked_steps(RUN, True),
                        {'read_stdin': {'lines': 1}},
                        {'emit': control(provider, 1, 'approval_request', request_id='a1', kind='tool', decisions=['allow', 'deny'], preview_complete=True, action={'tool': 'Write', 'input': {}, 'paths': []})},
                        {'read_stdin': {'lines': 1}},
                        {'emit': control(provider, 2, 'approval_resolved', request_id='a1', reason='answered', decision='allow')},
                        {'emit': control(provider, 3, 'command_result', command_id='reply', outcome='accepted', error=None)},
                    ]
                    if credited:
                        steps[5]['read_stdin']['lines'] = 2
                        steps.append({'emit': dict(type='commands_done', session_ref=RUN, provider=provider, last_sequence=3, ordinary_count=1, close_id=None, status='closed', error_code=None)})
                    if text:
                        steps.append({'emit': dict(type='event', run_id=RUN, provider=provider, sequence=4, kind='answer_snapshot', text=text)})
                    summaries = {'usage_summary': {'turns': 1}} if usage else {}
                    if usage:
                        steps.append({'emit': dict(type='event', run_id=RUN, provider=provider,
                                                   sequence=4 + bool(text), kind='usage', **summaries)})
                    steps.append({'emit': dict(type='finished', result=dict(run_id=RUN, provider=provider,
                                  status='succeeded', text=text, error=None, **summaries))})
                    install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': steps}, 'observed.jsonl')
                    evidence = frozenset({('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral')})
                    ids = iter([RUN, 'reply'])
                    with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(_protocol_tables, 'RUN_EVIDENCE', evidence), patch.object(_client.uuid, 'uuid4', side_effect=lambda: SimpleNamespace(hex=next(ids))):
                        request = RunRequest(provider, root, Prompt.text('Synthetic'), permissions='user_cli',
                                             workspace_trusted=True, tags={'job': 'approval-tag'})
                        async with Client().start(request) as run:
                            events = []
                            async with asyncio.timeout(15):
                                async for event in run.events():
                                    events.append(event.kind)
                                    self.assertEqual(event.tags, request.tags)
                                    if event.kind == 'approval_request':
                                        receipt = await run.reply(event.request_id, 'allow')
                                        self.assertEqual(receipt.outcome, 'accepted')
                                        self.assertIs(receipt.tags, event.tags)
                                result = await run.wait()
                            self.assertEqual(result.status, 'succeeded', result.error)
                            self.assertEqual(result.text, text)
                            self.assertEqual(result.usage_summary, RunUsage(turns=1) if usage else None)
                            self.assertEqual(events, ['approval_request', 'approval_resolved', 'command_result',
                                                      *(['answer_snapshot'] if text else []),
                                                      *(['usage'] if usage else []), 'finished'])

    async def test_configured_codex_workspace_untrusted_survives_sdk_transport(self):
        result, rows = await self.codex_configured_run()
        self.assertEqual(result.status, "failed")
        self.assertEqual(result.error.code, "unsupported_setting", result.error)
        self.assertEqual(result.error.reason, "workspace_untrusted", result.error)
        self.assertIsNone(result.error.tool)
        self.assertIsNone(result.error.remedy)
        methods = [row.get("received", {}).get("method") for row in rows]
        self.assertIn("config/read", methods)
        self.assertNotIn("turn/start", methods)
        if os.name == "nt":
            self.assert_child_sees_the_drive_of_windows(rows)

    def assert_child_sees_the_drive_of_windows(self, rows):
        import ctypes

        directory = ctypes.create_unicode_buffer(260)
        self.assertTrue(ctypes.windll.kernel32.GetSystemWindowsDirectoryW(directory, len(directory)))
        seen = [row["env"] for row in rows if "env" in row]
        self.assertTrue(seen)
        for environment in seen:
            self.assertEqual(environment.get("SystemDrive"), Path(directory.value).drive)

    @unittest.skipUnless(os.name == "nt", "Windows resolves ProgramData with SystemDrive")
    async def test_an_application_system_drive_never_reaches_a_child(self):
        for drive in (None, os.environ.get("SystemDrive"), "elsewhere"):
            with self.subTest(drive=drive):
                _, rows = await self.codex_configured_run(system_drive=drive, permissions="prompt_only",
                                                          workspace_trusted=False)
                self.assert_child_sees_the_drive_of_windows(rows)

    @unittest.skipUnless(os.name == "nt", "Windows resolves ProgramData with SystemDrive")
    async def test_configured_codex_run_without_the_drive_of_windows_names_the_variable(self):
        for drive in (None, "elsewhere"):
            with self.subTest(drive=drive):
                result, rows = await self.codex_configured_run(system_drive=drive)
                self.assertEqual(result.error.code, "unsupported_setting", result.error)
                self.assertIn("SystemDrive environment variable", result.error.message)
                self.assertEqual(rows, [])

    async def codex_configured_run(self, permissions="user_cli", workspace_trusted=True, **system_drive):
        """A configured Codex run on the real core against a fake CLI that trusts no workspace."""
        async with self.case_directory() as root:
            home = root / "home"
            profile = home / ".codex"
            profile.mkdir(parents=True)
            workspace = root / "workspace"
            workspace.mkdir()
            steps = [
                {"expect": {"id": 1, "method": "initialize"}},
                {"send": {"$template": "codex.initialize_response", "id": 1,
                          "result": {"codexHome": str(profile)}}},
                {"expect": {"method": "initialized"}},
                {"expect": {"id": 2, "method": "account/read"}},
                {"send": {"id": 2, "result": {"account": {"type": "chatgpt", "planType": "plus"},
                                              "requiresOpenaiAuth": True}}},
                {"expect": {"id": 3, "method": "configRequirements/read"}},
                {"send": {"id": 3, "result": {"requirements": None}}},
                {"expect": {"id": 4, "method": "config/read"}},
                {"send": {"id": 4, "result": {"config": {"projects": {}}, "origins": {}}}},
                {"expect_eof": True},
            ]
            executable = install_fake(root, "codex", {"version": "codex-cli 0.178.0", "session": {"script": steps},
                                                      "record_env": ["SystemDrive"]})
            client = Client(executables={"codex": executable})
            client._core = real_core()
            with patch.dict(os.environ, {"HOME": str(home), "USERPROFILE": str(home),
                                          "CODEX_HOME": str(profile), "APPDATA": str(home)}):
                if system_drive:
                    os.environ.pop("SystemDrive", None)
                    if (drive := system_drive["system_drive"]) is not None:
                        # A wrong value names a place that has a ProgramData folder of its own.
                        if drive == "elsewhere":
                            (root / drive / "ProgramData").mkdir(parents=True, exist_ok=True)
                            drive = str(root / drive)
                        os.environ["SystemDrive"] = drive
                result = await client.run(RunRequest(
                    "codex", workspace, Prompt.text("Synthetic"), permissions=permissions,
                    workspace_trusted=workspace_trusted,
                ))
            if permissions == "user_cli":
                return result, observations(root)
            # The script is the configured run's dialogue; a restricted run leaves it early.
            with open_observations(root / "codex.observations.jsonl") as recorded:
                return result, [json.loads(line) for line in recorded]

    async def test_missing_run_bit_leaves_core_stdin_untouched(self):
        from _scenarios import read_observations
        for provider in ('claude', 'codex'):
            with self.subTest(provider=provider):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ('old-core.exe' if os.name == 'nt' else 'old-core')
                    install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                        {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=['interactive'])},
                        {'read_stdin': {}},
                    ]}, 'observed.jsonl')
                    evidence = frozenset({('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral')})
                    with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(_protocol_tables, 'RUN_EVIDENCE', evidence):
                        async with Client().start(RunRequest(provider, root, Prompt.text('Synthetic'), permissions='user_cli', workspace_trusted=True)) as run:
                            result = await run.wait()
                            await run._transport.closed()
                        self.assertEqual(result.error.code, 'core_error')
                        records = read_observations(root / 'observed.jsonl')
                        self.assertEqual(b''.join(bytes.fromhex(item['hex']) for item in records if item['event'] == 'read'), b'')
