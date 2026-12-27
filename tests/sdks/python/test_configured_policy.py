"""Configured policies retain manual-route gates and reader-independent receipts."""

import asyncio
import dataclasses
import json
from pathlib import Path
import unittest
from unittest.mock import patch

from _repository import CURRENT, OLDER_CORE
from _scenarios import ScopedCoreTestMixin

from agent_subprocess import Prompt, RunRequest, RunSettingError
from agent_subprocess import _client, _protocol_tables as tables, _run_rules
from agent_subprocess._session_events import SessionError
from agent_subprocess._wire import InboundFrames, WireError, prepare_run
from _policy_cells import CODEX_OPEN, close_codex, load_generator
from _asking import evidence_off, preflight
from _binaries import needs_debug_core
from test_approval_policy import ScriptedTransport, answered, card
from test_configured_run import RUN, control
from test_session_conformance import _BUDGET


class ConfiguredPolicyTest(unittest.TestCase):
    def request(self, provider='claude', **changes):
        return RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli',
                          workspace_trusted=True, approval_policy='auto_deny', **changes)

    @needs_debug_core
    def test_policy_success_does_not_skip_manual_route_or_timeout_validation(self):
        for provider in ('claude', 'codex'):
            request = self.request(provider)
            with evidence_off(f'{provider}:run_user_cli'), self.assertRaises(RunSettingError) as caught:
                preflight(request)
            self.assertEqual((caught.exception.code, caught.exception.message),
                             ('unsupported_setting', _run_rules.CONFIGURED_UNAVAILABLE))
            preflight(request)
            for value in (False, 0, -1, float('inf'), float('nan'), 315360001):
                with self.subTest(value=value), self.assertRaises(RunSettingError) as caught:
                    preflight(dataclasses.replace(request, approval_timeout_seconds=value))
                self.assertEqual(caught.exception.message, tables.CONFIGURED_RUN['timeout'])
            for changes in (dict(session='persistent'), dict(answer_deltas=True), dict(output_schema={})):
                with self.subTest(changes=changes), evidence_off(f'{provider}:answer_deltas'), \
                        self.assertRaises(RunSettingError):
                    preflight(dataclasses.replace(request, **changes))

    def test_run_policy_hello_is_independent_of_manual_and_credit_bits(self):
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                request = dataclasses.replace(self.request(provider), approval_policy=choice)
                _, bits = prepare_run('configured', request, None)
                for features in ([], ['run_user_cli'], ['run_user_cli', 'interactive_event_credit']):
                    decoder = InboundFrames('configured', provider, bits)
                    with self.subTest(provider=provider, choice=choice, features=features), self.assertRaises(WireError) as caught:
                        decoder.accept(json.dumps(dict(type='hello', protocol=1, core_version='0.6.0', features=features)).encode())
                    self.assertEqual(caught.exception.code, 'core_error')
                decoder = InboundFrames('configured', provider, bits)
                decoder.accept(json.dumps(dict(type='hello', protocol=1, core_version='0.6.0',
                    features=CURRENT)).encode())

    def test_discovery_checks_policy_bit_after_both_evidence_gates(self):
        from test_operation_discovery import entry, statuses
        for provider in ('claude', 'codex'):
            evidence = (('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral'),)
            policies = tuple(('run', provider, _run_rules.host_os(), 'ask', 'ephemeral', choice)
                             for choice in ('auto_approve', 'auto_deny'))
            candidate = entry(provider, bits=('run_user_cli', 'approval_policy'))
            facts = dict(candidate._feature_checks)
            run = dict(facts['run'])
            run['evidence'] = (('run_user_cli', 'user_cli', 'ephemeral'),)
            run['route_checks'] = (('user_cli/ephemeral', None),)
            object.__setattr__(candidate, '_feature_checks', (('run', tuple(run.items())),))
            with patch.object(tables, 'RUN_EVIDENCE', evidence), patch.object(tables, 'POLICY_EVIDENCE', policies):
                checks = statuses(candidate, permissions='user_cli')
                self.assertTrue(checks['auto_approve'].available)
                self.assertTrue(checks['auto_deny'].available)
                object.__setattr__(candidate, '_hello_features', ('run_user_cli',))
                checks = statuses(candidate, permissions='user_cli')
                self.assertTrue(checks['approval_forwarding'].available)
                for name in ('auto_approve', 'auto_deny'):
                    self.assertEqual((checks[name].code, checks[name].message), ('core_error',
                        'The core does not support approval_policy. Upgrade the SDK and bundled core together.'))

    def test_policy_evidence_retains_disabled_cells_and_requires_manual_pass(self):
        import tempfile
        generator = load_generator()
        data = json.loads(generator.RUN_EVIDENCE.read_text())
        rows = data['policy_routes']
        cells = (('run', 'auto_approve'), ('run', 'auto_deny'), ('interactive', 'auto_deny'))
        self.assertEqual(sorted((r['operation'], r['policy'], r['provider'], r['os']) for r in rows),
                         sorted((*cell, p, o) for cell in cells for p in ('claude', 'codex')
                                for o in ('darwin', 'linux', 'win32')))
        for row in rows:
            enabled = row['policy'] == 'auto_deny' or row['provider'] == 'claude' or row['os'] in CODEX_OPEN
            self.assertEqual((row['status'], row['enabled']), ('PASS', True) if enabled else ('PROVISIONAL', False))
            if row['policy'] == 'auto_approve':
                self.assertIn('#173' if row['provider'] == 'codex' else 'live AA-C', row['receipt'])
        data = close_codex(data)
        rows = data['policy_routes']
        for row in (*data['configured_routes'], *rows):
            row.update(status='PROVISIONAL', enabled=False)
            if row.get('policy') == 'auto_approve' and row['provider'] == 'claude':
                row['qualified_reason'] = 'file-tool scope qualification incomplete'
        # Configured usage rows need their ordinary route, which this test disables.
        data['usage_routes'] = [row for row in data['usage_routes'] if row['permissions'] != 'user_cli']
        disabled = next(row for row in rows if row['provider'] == 'codex' and row['policy'] == 'auto_approve')
        manual = next(row for row in data['configured_routes'] if row['provider'] == 'codex' and row['os'] == disabled['os'])
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'evidence.json'
            with patch.object(generator, 'RUN_EVIDENCE', path):
                path.write_text(json.dumps(data))
                self.assertFalse(generator.policy_evidence())
                disabled['enabled'] = True
                disabled.pop('qualified_reason')
                path.write_text(json.dumps(data))
                with self.assertRaises(ValueError):
                    generator.policy_evidence()
                disabled['status'] = 'PASS'
                path.write_text(json.dumps(data))
                with self.assertRaises(ValueError):
                    generator.policy_evidence()
                for route in data['configured_routes']:
                    # A configured usage receipt needs its ordinary configured route.
                    if route['feature'] == 'run_user_cli' and any(
                        usage['permissions'] == 'user_cli' and (usage['provider'], usage['os']) == (route['provider'], route['os'])
                        for usage in data['usage_routes']
                    ):
                        route.update(enabled=True, status='PASS')
                manual.update(enabled=True, status='PASS')
                path.write_text(json.dumps(data))
                self.assertEqual(generator.policy_evidence(), (('run', 'codex', 'darwin', 'ask', 'ephemeral', 'auto_approve'),))
                rows.append(dict(disabled))
                path.write_text(json.dumps(data))
                with self.assertRaises(ValueError):
                    generator.policy_evidence()


    def test_an_open_cell_has_its_live_receipt(self):
        # A cell may be opened to run its live rows, but not be merged without their result.
        rows = json.loads(load_generator().RUN_EVIDENCE.read_text())['policy_routes']
        self.assertEqual([row['os'] for row in rows if row['enabled'] and 'PENDING' in row['receipt']], [])


class ConfiguredPolicyDispatcherTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    def session(self, provider, choice, credited):
        evidence = (('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral'),)
        policy = (('run', provider, _run_rules.host_os(), 'ask', 'ephemeral', choice),)
        with patch.object(tables, 'RUN_EVIDENCE', evidence), patch.object(tables, 'POLICY_EVIDENCE', policy), patch.object(_client, 'CoreTransport', ScriptedTransport):
            session = _client.Session(RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli',
                workspace_trusted=True, approval_policy=choice, approval_timeout_seconds=30), None)
        session._negotiate(credited)
        return session

    async def test_no_iterator_saturated_queue_delayed_receipts_and_manual_refusal(self):
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                for credited in (False, True):
                    for delayed in (False, True):
                        with self.subTest(provider=provider, choice=choice, credited=credited, delayed=delayed):
                            session = self.session(provider, choice, credited)
                            transport = session._transport
                            transport.delay = delayed
                            for i in range(256):
                                session._emit('activity', activity='synthetic')
                            data = answered(choice, card('tool' if provider == 'claude' else 'command'))
                            # Feed the production control callback without starting an iterator.
                            async with asyncio.timeout(_BUDGET):
                                await session._on_control(control(provider, 1, 'approval_request', **data), 100)
                                await transport.ready.wait()
                                if delayed:
                                    await transport.receipt(transport.frames[0])
                                await asyncio.gather(*session._policy_tasks)
                            expected = ('allow' if provider == 'claude' else 'accept') if choice == 'auto_approve' else ('deny' if provider == 'claude' else 'decline')
                            self.assertEqual([x['decision'] for x in transport.frames], [expected])
                            self.assertFalse(session._receipts)
                            with self.assertRaises(SessionError):
                                await session.reply('a1', expected)
                            await session._on_control(control(provider, 3, 'approval_resolved', request_id='a1',
                                decision=expected, reason='replied'), 100)
                            self.assertFalse(session._approvals)

    async def test_excluded_refusal_only_accept_only_and_rejected_receipt_cancel(self):
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                for variant in ('excluded', 'refusal_only', 'accept_only', 'rejected'):
                    with self.subTest(provider=provider, choice=choice, variant=variant):
                        session = self.session(provider, choice, True)
                        transport = session._transport
                        data = card('tool' if provider == 'claude' else 'command')
                        refusal = data['decisions'][-1]
                        if variant == 'excluded':
                            data['action']['network'] = {}
                            # The core removes positive choices before SDK dispatch.
                            data['decisions'] = [refusal]
                        elif variant == 'refusal_only':
                            data['decisions'] = [refusal]
                        elif variant == 'accept_only':
                            data['decisions'] = data['decisions'][:1]
                        # The core names no answer for a card that offers no refusal.
                        data = {**data, 'policy_decision': None} if variant == 'accept_only' else answered(choice, data)
                        transport.reject = variant == 'rejected'
                        async with asyncio.timeout(_BUDGET):
                            await session._on_control(control(provider, 1, 'approval_request', **data), 100)
                            await asyncio.gather(*session._policy_tasks)
                        if variant in ('excluded', 'refusal_only'):
                            self.assertEqual([x['decision'] for x in transport.frames], [refusal])
                        else:
                            self.assertTrue(transport.session_cancelled)
                            if variant == 'accept_only':
                                self.assertFalse(transport.frames)

    async def test_a_card_without_an_offered_answer_cancels_the_run(self):
        for choice in ('auto_approve', 'auto_deny'):
            for answer in ({}, {'policy_decision': None}, {'policy_decision': 'cancel'}):
                with self.subTest(choice=choice, answer=answer):
                    session = self.session('claude', choice, True)
                    transport = session._transport
                    async with asyncio.timeout(_BUDGET):
                        await session._on_control(control('claude', 1, 'approval_request', **card('tool', **answer)), 100)
                        await asyncio.gather(*session._policy_tasks)
                    self.assertTrue(transport.session_cancelled)
                    self.assertFalse(transport.frames)

    async def test_a_decision_the_sdk_does_not_know_cancels_the_run_unapproved(self):
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                with self.subTest(provider=provider, choice=choice):
                    session = self.session(provider, choice, True)
                    transport = session._transport
                    decoder = InboundFrames(RUN, provider, frozenset({'workspace_trusted'}))
                    decoder.accept(json.dumps({'type': 'hello', 'protocol': 1, 'core_version': '0.18.0',
                                               'features': list(CURRENT)}).encode())
                    data = card('tool' if provider == 'claude' else 'command', policy_decision='allow_forever')
                    frame = decoder.accept(json.dumps(control(provider, 1, 'approval_request', **data)).encode())
                    async with asyncio.timeout(_BUDGET):
                        await session._on_control(frame, 100)
                        await asyncio.gather(*session._policy_tasks)
                    self.assertTrue(transport.session_cancelled)
                    self.assertFalse(transport.frames)

    async def test_missing_policy_bit_never_writes_request_or_launches_provider(self):
        import os
        from _binaries import fake_core
        from _scenarios import workspace_directory, install_sidecar, read_observations
        from agent_subprocess import Client, _core
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ('test-core.exe' if os.name == 'nt' else 'test-core')
                    install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                        {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=[*(n for n in CURRENT if n != 'approval_policy'), 'interactive_event_credit'])},
                        {'read_stdin': {'lines': 1}},
                    ]}, 'observed.jsonl')
                    evidence = (('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral'),)
                    policy = (('run', provider, _run_rules.host_os(), 'ask', 'ephemeral', choice),)
                    writes = []
                    original = _core.CoreTransport._write
                    def observe(owner, frame):
                        writes.append(frame)
                        return original(owner, frame)
                    with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}), patch.object(tables, 'RUN_EVIDENCE', evidence), patch.object(tables, 'POLICY_EVIDENCE', policy), patch.object(_core.CoreTransport, '_write', observe):
                        result = await Client().run(RunRequest(provider, root, Prompt.text('Synthetic'),
                            permissions='user_cli', workspace_trusted=True, approval_policy=choice))
                    self.assertEqual(result.error.code, 'core_error')
                    self.assertEqual(result.error.message, OLDER_CORE)
                    self.assertEqual(writes, [])
                    self.assertFalse(any(row['event'] == 'read' and row['hex'] for row in read_observations(root / 'observed.jsonl')))

    async def test_multiple_pending_eof_capacity_and_blocked_writes_settle(self):
        from agent_subprocess import RunResult, RunError
        from agent_subprocess._wire import Finished
        for provider in ('claude', 'codex'):
            for choice in ('auto_approve', 'auto_deny'):
                for credited in (False, True):
                    for shutdown in ('eof', 'capacity', 'blocked_write'):
                        with self.subTest(provider=provider, choice=choice, credited=credited, shutdown=shutdown):
                            session = self.session(provider, choice, credited)
                            transport = session._transport
                            transport.delay = True
                            count = 4
                            blocked = asyncio.Event()
                            async def writable():
                                blocked.set()
                                await asyncio.Future()
                            if shutdown == 'blocked_write':
                                transport.session_writable = writable
                            async with asyncio.timeout(_BUDGET):
                                for i in range(count):
                                    data = answered(choice, card('tool' if provider == 'claude' else 'command',
                                                                 request_id=f'pending-{i}'))
                                    await session._on_control(control(provider, i + 1, 'approval_request', **data), 100)
                                if shutdown == 'blocked_write':
                                    await blocked.wait()
                                else:
                                    await transport.ready.wait()
                                    self.assertEqual(len(transport.frames), count)
                                tasks = tuple(session._policy_tasks)
                                self.assertEqual(len(tasks), count)
                                if shutdown == 'capacity':
                                    # Exhaust protected control storage while consumption stays paused.
                                    with self.assertRaises(WireError) as caught:
                                        for i in range(tables.SESSION_QUEUE_FRAMES + 1):
                                            data = answered(choice, card(request_id=f'overflow-{i}'))
                                            await session._on_control(control(provider, count + i + 1, 'approval_request', **data), 100)
                                    self.assertEqual(caught.exception.code, 'consumer_stalled')
                                    tasks = tuple(session._policy_tasks)
                                frames = list(transport.frames)
                                session._publish(Finished(RunResult(session.run_id, provider, 'failed',
                                    error=RunError('core_error', 'Synthetic EOF without receipts.'))))
                                await asyncio.gather(*tasks, return_exceptions=True)
                                self.assertFalse(session._receipts)
                                self.assertFalse(session._policy_tasks)
                                self.assertFalse(session._approvals)
                                self.assertEqual(transport.frames, frames)
                                with self.assertRaises(SessionError):
                                    await session._reply('pending-0', 'deny')
                                self.assertEqual(transport.frames, frames)
