"""Configured D qualification, capability negotiation and public event delivery."""

import asyncio
import itertools
import json
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import _report_timing as timing
from _binaries import fake_core
from _scenarios import install_sidecar, read_observations, workspace_directory
from agent_subprocess import Client, Prompt, RunRequest, RunSettingError
from agent_subprocess import _client, _core, _protocol_tables as tables, _run_rules as rules
from test_operation_discovery import entry, statuses

PROVIDERS = ('claude', 'codex')
SYSTEMS = ('darwin', 'linux', 'win32')


def evidence(provider, system=None, *, ordinary=True, delta=True):
    """Independent qualification rows for one configured provider and host."""
    return frozenset((feature, provider, system or rules.host_os(), 'user_cli', 'ephemeral')
                     for feature, enabled in (('run_user_cli', ordinary), ('answer_deltas', delta)) if enabled)


def request(provider, **changes):
    """A consented ephemeral configured request with native deltas selected."""
    return RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli',
                      workspace_trusted=True, answer_deltas=True, **changes)


class SelectionTest(unittest.TestCase):
    def test_independent_provider_os_and_ordinary_qualification(self):
        for provider, system, ordinary, delta in itertools.product(PROVIDERS, SYSTEMS, (False, True), (False, True)):
            with self.subTest(provider=provider, system=system, ordinary=ordinary, delta=delta), patch.object(
                tables, 'RUN_EVIDENCE', evidence(provider, system, ordinary=ordinary, delta=delta)
            ), patch.object(rules, 'host_os', return_value=system):
                if ordinary and delta:
                    rules.preflight(request(provider))
                else:
                    with self.assertRaises(RunSettingError):
                        rules.preflight(request(provider))
                for other in PROVIDERS:
                    if other != provider:
                        with self.assertRaises(RunSettingError):
                            rules.preflight(request(other))
                if ordinary:
                    rules.preflight(RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli', workspace_trusted=True))

    def test_clean_codex_remedy_requires_build_only_without_configured_qualification(self):
        for ordinary, delta in itertools.product((False, True), repeat=2):
            with patch.object(tables, 'RUN_EVIDENCE', evidence('codex', ordinary=ordinary, delta=delta)):
                with self.assertRaises(RunSettingError) as caught:
                    rules.preflight(RunRequest('codex', '.', Prompt.text('Synthetic'), answer_deltas=True))
                self.assertEqual('Requires a Codex build' in caught.exception.message, not (ordinary and delta))
                self.assertIn('permissions="user_cli", workspace_trusted=True', caught.exception.message)
                self.assertIn('omit approval_policy, omit approval_timeout_seconds', caught.exception.message)

    def test_unsolicited_configured_delta_is_rejected(self):
        from agent_subprocess._wire import InboundFrames, WireError
        decoder = InboundFrames('r', 'claude', opt_ins=frozenset({'workspace_trusted'}))
        decoder.accept(json.dumps(dict(type='hello', protocol=1, core_version='0.6.0', features=['run_user_cli'])).encode())
        with self.assertRaises(WireError):
            decoder.accept(json.dumps(dict(type='event', run_id='r', provider='claude', sequence=1, kind='answer_delta', text='Unsolicited')).encode())

    def test_inventory_requires_both_bits_and_both_evidence_rows(self):
        for provider, run_bit, delta_bit in itertools.product(PROVIDERS, (False, True), (False, True)):
            candidate = entry(provider, bits=tuple(bit for bit, enabled in (
                ('run_user_cli', run_bit), ('answer_deltas', delta_bit)) if enabled))
            facts = dict(dict(candidate._feature_checks)['run'])
            facts['evidence'] = (('run_user_cli', 'user_cli', 'ephemeral'), ('answer_deltas', 'user_cli', 'ephemeral'))
            facts['route_checks'] = (('user_cli/ephemeral', None), ('user_cli/ephemeral/answer_deltas', None))
            object.__setattr__(candidate, '_feature_checks', (('run', tuple(facts.items())),))
            with patch.object(tables, 'RUN_EVIDENCE', evidence(provider)):
                checks = statuses(candidate, permissions='user_cli')
                self.assertEqual(checks['answer_deltas'].available, run_bit and delta_bit)
                self.assertEqual(checks['text'].available, run_bit)


class PublicTest(unittest.IsolatedAsyncioTestCase):
    async def test_all_four_required_bit_combinations(self):
        for provider, run_bit, delta_bit in itertools.product(PROVIDERS, (False, True), (False, True)):
            with self.subTest(provider=provider, run_bit=run_bit, delta_bit=delta_bit), workspace_directory() as directory:
                root = Path(directory).resolve()
                binary = root / ('core.exe' if os.name == 'nt' else 'core')
                bits = [bit for bit, enabled in (('run_user_cli', run_bit), ('answer_deltas', delta_bit)) if enabled]
                install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                    {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=bits)},
                    {'read_stdin': {'lines': 1}},
                    {'emit': dict(type='finished', result=dict(run_id='d', provider=provider, status='succeeded', text='Answer', error=None))},
                ]}, 'observed.jsonl')
                with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(
                    tables, 'RUN_EVIDENCE', evidence(provider)
                ), patch.object(_client.uuid, 'uuid4', return_value=SimpleNamespace(hex='d')):
                    result = await Client().run(request(provider))
                records = read_observations(root / 'observed.jsonl')
                sent = b''.join(bytes.fromhex(r['hex']) for r in records if r['event'] == 'read')
                if run_bit and delta_bit:
                    self.assertEqual(result.status, 'succeeded', result.error)
                    self.assertIs(json.loads(sent)['answer_deltas'], True)
                else:
                    self.assertEqual(result.error.code, 'core_error')
                    self.assertEqual(sent, b'', 'incompatible core stdin was touched')

    async def test_public_delta_credit_snapshot_and_cancel(self):
        # The core's native adapter/barrier proof lives in one_turn/tests.rs.
        # This checks the SDK transport and iteration with the same one-frame window.
        for provider, cancel in itertools.product(PROVIDERS, (False, True)):
            with self.subTest(provider=provider, cancel=cancel), workspace_directory() as directory:
                root = Path(directory).resolve()
                binary = root / ('core.exe' if os.name == 'nt' else 'core')
                def event(sequence, kind, text):
                    return dict(type='event', run_id='d', provider=provider, sequence=sequence, kind=kind, text=text)
                steps = [
                    {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=['run_user_cli', 'answer_deltas', 'interactive_event_credit'])},
                    {'read_stdin': {'lines': 1}},
                    {'emit': event(1, 'answer_delta', 'Answer')},
                    {'read_stdin': {'lines': 1}},
                ]
                if cancel:
                    steps.append({'read_stdin': {'lines': 1}})
                else:
                    steps += [{'emit': event(2, 'answer_snapshot', 'Answer')}]
                steps += [
                    {'emit': dict(type='commands_done', session_ref='d', provider=provider, last_sequence=2 if not cancel else 1, ordinary_count=0, close_id=None, status='closed', error_code=None)},
                    {'emit': dict(type='finished', result=dict(run_id='d', provider=provider,
                        status='cancelled' if cancel else 'succeeded', text=None if cancel else 'Answer',
                        error=dict(code='cancelled', message='Cancelled.') if cancel else None))},
                ]
                install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': steps}, 'observed.jsonl')
                with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(
                    tables, 'RUN_EVIDENCE', evidence(provider)
                ), patch.object(_client.uuid, 'uuid4', return_value=SimpleNamespace(hex='d')):
                    async with Client().start(request(provider)) as run:
                        seen = []
                        async with asyncio.timeout(15):
                            async for item in run.events():
                                seen.append(item.kind)
                                if item.kind == 'answer_delta':
                                    self.assertEqual(item.text, 'Answer')
                                    if cancel:
                                        await run.cancel()
                            result = await run.wait()
                self.assertEqual(result.status, 'cancelled' if cancel else 'succeeded', result.error)
                self.assertEqual(seen.count('finished'), 1)
                self.assertEqual(seen.count('answer_delta'), 1)
                self.assertEqual(seen.count('answer_snapshot'), 0 if cancel else 1)
                records = read_observations(root / 'observed.jsonl')
                sent = b''.join(bytes.fromhex(r['hex']) for r in records if r['event'] == 'read')
                frames = [json.loads(line) for line in sent.splitlines()]
                self.assertTrue(any(f['type'] == 'event_credit' and f['through'] >= 1 for f in frames))


class ObserverTest(unittest.TestCase):
    def test_app_server_primary_delta_matches_its_completion(self):
        messages = timing.Messages()
        base = dict(threadId='t', turnId='u')
        self.assertIsNone(messages.completion(dict(method='item/started', params=base | dict(item=dict(id='a', type='agentMessage', phase='final_answer')))))
        delta = messages.delta(dict(method='item/agentMessage/delta', params=base | dict(itemId='a', delta='Answer')))
        completed = messages.completion(dict(method='item/completed', params=base | dict(item=dict(id='a', type='agentMessage', phase='final_answer', text='Answer'))))
        self.assertIsNotNone(delta)
        self.assertEqual(completed, delta)
        self.assertIsNone(messages.delta(dict(method='item/agentMessage/delta', params=base | dict(itemId='a', delta='late'))))

    def test_tie_late_snapshot_and_commentary_do_not_qualify(self):
        final = timing.Observation('r', 3, 0)
        for deltas, expected in (([], timing.FAIL), ([(1, timing.Observation('r', 1, 0))], timing.FAIL),
                                 ([(2, final)], timing.INCONCLUSIVE),
                                 ([(2, timing.Observation('r', 4, 0))], timing.FAIL),
                                 ([(2, timing.Observation('r', 2, 0))], timing.PASS)):
            self.assertEqual(timing.delta_verdict([(2, final)], deltas), expected)

class GeneratorTest(unittest.TestCase):
    def test_configured_deltas_need_their_own_passing_row_and_ordinary_route(self):
        import importlib.util
        import tempfile
        repository = Path(__file__).resolve().parents[3]
        spec = importlib.util.spec_from_file_location('d2b_generator', repository / 'scripts/gen_protocol_tables.py')
        generator = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(generator)
        original = json.loads((repository / 'protocol/run-evidence.json').read_text())
        for provider, system in itertools.product(PROVIDERS, SYSTEMS):
            with self.subTest(provider=provider, system=system), tempfile.TemporaryDirectory() as directory:
                rows = json.loads(json.dumps(original))
                selected = [r for r in rows['configured_routes'] if r['provider'] == provider and r['os'] == system]
                delta = next(r for r in selected if r['feature'] == 'answer_deltas')
                ordinary = next(r for r in selected if r['feature'] == 'run_user_cli')
                path = Path(directory) / 'evidence.json'
                with patch.object(generator, 'RUN_EVIDENCE', path):
                    for row in selected:
                        row['enabled'] = True
                    path.write_text(json.dumps(rows))
                    with self.assertRaises(ValueError):
                        generator.run_mode()
                    delta['status'] = 'PASS'
                    ordinary['enabled'] = False
                    path.write_text(json.dumps(rows))
                    with self.assertRaises(ValueError):
                        generator.run_mode()
                    ordinary.update(enabled=True, status='PASS')
                    path.write_text(json.dumps(rows))
                    active = generator.run_mode()['evidence']
                    configured = [r for r in active if r[3] == 'user_cli']
                    self.assertEqual(set(configured), set(evidence(provider, system)))
