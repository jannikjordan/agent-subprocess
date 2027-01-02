"""Explicit D follows packaged evidence; fake Claude streams prove live ordering."""

import dataclasses
import itertools
import json
import os
import pickle
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import _report_timing
from _asking import encode_run, own_rows, preflight
from _binaries import needs_debug_core, real_core
from _repository import host_os
from _scenarios import install_fake, observations
from agent_subprocess import Client, Prompt, ProviderInfo, RunRequest, RunSettingError, _client, _protocol_tables
from agent_subprocess._codec import errors as _errors, run_request as _run_request
from agent_subprocess._transport.locate import CORE_PATH_VARIABLE
from test_conformance import CONFINE_HOOK, FIXTURE_ACCOUNTS, HOOK_PREFIX
import test_run_preflight as _preflight_tests
from test_run_preflight import Poison, ID
from test_run_rules import expected_alternative, verified

# Independent expected literals, never taken from the evaluator or generated rules.
S = ('For structured output (output_schema), use permissions="prompt_only", workspace_trusted=False, '
     'session="ephemeral", omit resume_session_id, keep output_schema, omit reports, answer_deltas=False, '
     'omit approval_policy, omit approval_timeout_seconds.')
T = ('For task reports (reports), use permissions="prompt_only", workspace_trusted=False, '
     'session="ephemeral", omit resume_session_id, omit output_schema, keep reports, answer_deltas=False, '
     'omit approval_policy, omit approval_timeout_seconds.')
D = ('For live answer deltas (answer_deltas=True), use permissions="prompt_only", workspace_trusted=False, '
     'session="ephemeral", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, '
     'omit approval_policy, omit approval_timeout_seconds.')
CODEX_D = ('Requires a Codex build and worker advertising run_user_cli_answer_deltas for user_cli and fresh ephemeral. '
           'Only after approving the workspace and CLI setup, use permissions="user_cli", workspace_trusted=True, '
           'session="ephemeral", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, '
           'omit approval_policy, omit approval_timeout_seconds for live answer deltas (answer_deltas=True).')
SD = ('Claude cannot combine structured output (output_schema), live answer deltas (answer_deltas=True) in one run. '
      + S + ' ' + D)
LABELS = {'output_schema': 'structured output (output_schema)', 'reports': 'task reports (reports)',
          'answer_deltas': 'live answer deltas (answer_deltas=True)'}


def cases(os_name, eligible=verified):
    """All clean D profiles, retentions and S/T overlaps against packaged evidence."""
    os_label = {'darwin': 'macOS', 'linux': 'Linux', 'win32': 'Windows'}[os_name]
    for provider, profile, retention, extra in itertools.product(
        ('claude', 'codex'), ('prompt_only', 'workspace_read'), ('ephemeral', 'persistent', 'resume'),
        ((), ('output_schema',), ('reports',), ('output_schema', 'reports')),
    ):
        names = (*extra, 'answer_deltas')
        fields = dict(provider=provider, permissions=profile, answer_deltas=True)
        if retention != 'ephemeral':
            fields['session'] = 'persistent'
        if retention == 'resume':
            fields['resume_session_id'] = ID
        fields.update({name: {} for name in extra})
        reasons = []
        title = 'Claude' if provider == 'claude' else 'Codex'
        labels = ', '.join(LABELS[name] for name in names)
        if extra:
            reasons.append(f'{title} cannot combine {labels} in one run.')
        if provider == 'codex':
            if profile == 'workspace_read':
                reasons.append('Codex live answer deltas (answer_deltas=True) are unavailable with '
                               f'permissions="{profile}". A restricted Codex run streams on a thread without '
                               'a shell tool, which Codex needs to read the workspace.')
            if 'reports' in extra and retention != 'ephemeral':
                reasons.append('Codex task reports (reports) require fresh ephemeral exec instructions.')
        if profile == 'workspace_read' and os_name != 'darwin':
            reasons.append(f'{title} {labels} cannot use permissions="workspace_read" on {os_label}. '
                           'Workspace reads require macOS.')
        if not reasons:
            if all(eligible(name, provider, os_name, profile, retention) for name in names):
                yield fields, None
                continue
            retained = {'ephemeral': 'fresh ephemeral', 'persistent': 'fresh persistent', 'resume': 'persistent resume'}[retention]
            reasons.append(f'{title} live answer streaming (answer_deltas=True) is unverified for permissions="{profile}" '
                           f'with {retained} on {os_label} in this build.')
        for name in names:
            if (provider == 'codex' and name == 'answer_deltas'
                    and not eligible(name, provider, os_name, 'prompt_only')):
                qualified = all(eligible(feature, provider, os_name, 'user_cli')
                                for feature in ('run_user_cli', name))
                reasons.append(CODEX_D.split('. ', 1)[1] if qualified else CODEX_D)
                continue
            reasons.append(expected_alternative(name, provider, os_name,
                                                {'output_schema': S, 'reports': T, 'answer_deltas': D}[name],
                                                permissions=profile, eligible=eligible))
        yield fields, ' '.join(reasons)


class RefusalTest(unittest.IsolatedAsyncioTestCase):
    assert_entry_failure = _preflight_tests.EntryTest.assert_entry_failure
    wire = _preflight_tests.WireTest.wire

    async def test_process_conformance_delta_remedy_matches_all_worker_oses(self):
        path = Path(__file__).resolve().parents[3] / 'tests/conformance/cases/errors/codex_answer_deltas.json'
        case = json.loads(path.read_text())
        self.assertNotIn('tags', case)
        wire = case['request']
        request = RunRequest(wire['provider'], '.', Prompt.text(wire['prompt']['text']),
                             permissions=wire['permissions'], answer_deltas=wire['answer_deltas'])
        for host in own_rows('darwin', 'linux', 'win32'):
            with self.subTest(host=host):
                with self.assertRaises(RunSettingError) as caught:
                    preflight(request)
                expected = case['expect']['result']['error']
                self.assertEqual(caught.exception.code, expected['code'])
                self.assertIn(expected['message_contains'], caught.exception.message)

    async def test_every_clean_d_selection_and_overlap_on_three_entry_paths(self):
        for os_name in ('darwin', 'linux', 'win32'):
            for fields, message in cases(os_name):
                if message is None:
                    continue
                with self.subTest(os=os_name, fields=fields):
                    fields = dict(fields)
                    provider = fields.pop('provider')
                    for name in ('output_schema', 'reports'):
                        if name in fields:
                            fields[name] = Poison()
                    request = RunRequest(provider, '.', Prompt.text('Synthetic.'), **fields)
                    await self.assert_entry_failure(request, 'unsupported_setting', message, os=os_name)

    def test_verified_clean_d_selections_pass_preflight_and_encoding(self):
        for os_name in own_rows('darwin', 'linux', 'win32'):
            for fields, message in cases(os_name):
                if message is not None:
                    continue
                with self.subTest(os=os_name, fields=fields):
                    request = RunRequest(**fields, cwd='.', prompt=Prompt.text('Synthetic.'))
                    preflight(request)
                    self.assertIs(json.loads(encode_run('r', request))['answer_deltas'], True)

    async def test_attributed_wire_refuses_unverified_host_cells_without_any_cli_launch(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            (root / ".codex").mkdir()
            for fields, message in cases(host_os()):
                if message is None:
                    continue
                with self.subTest(fields=fields):
                    provider = fields['provider']
                    argv = install_fake(root, provider, {'run': {'steps': []}})
                    error = await self.wire(fields | {'cwd': str(root), 'executable': argv})
                    self.assertEqual(error, {'code': 'unsupported_setting', 'message': message})
                    self.assertEqual(observations(root, provider), [], 'a CLI, including a probe, launched')

    @needs_debug_core
    async def test_malformed_s_plus_d_has_the_plan_literal_on_all_four_paths(self):
        request = RunRequest('claude', '.', Poison(), output_schema=Poison(), answer_deltas=True)
        await self.assert_entry_failure(request, 'unsupported_setting', SD, os='darwin')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            argv = install_fake(root, 'claude', {'run': {'steps': []}})
            hooks = {HOOK_PREFIX + 'FIXTURE_CLI': argv[0], CONFINE_HOOK: str(root)}
            with patch.dict(os.environ, hooks):
                self.assertEqual(await self.wire({'output_schema': [], 'answer_deltas': True, 'executable': argv}),
                                 {'code': 'unsupported_setting', 'message': SD})
            self.assertEqual(observations(root, 'claude'), [])

    async def test_selector_and_frame_errors_precede_d(self):
        base = RunRequest('codex', '.', Prompt.text('Synthetic.'), answer_deltas=True)
        for fields, message in (
            ({'deadline_seconds': False}, 'The deadline must be a finite number of seconds above zero.'),
            ({'permissions': None}, 'Invalid permissions. Expected prompt_only, workspace_read or user_cli.'),
            ({'session': None}, 'Invalid session. Expected ephemeral or persistent.'),
            ({'resume_session_id': False}, 'Invalid resume_session_id. Expected a lowercase UUID.'),
            ({'answer_deltas': 1}, 'Invalid answer_deltas. Expected a boolean.'),
            ({'resume_session_id': ID, 'answer_deltas': None}, 'Invalid answer_deltas. Expected a boolean.'),
            ({'resume_session_id': ID}, 'resume_session_id requires session="persistent". Remove resume_session_id to start fresh.'),
        ):
            with self.subTest(fields=fields):
                await self.assert_entry_failure(dataclasses.replace(base, **fields), 'invalid_request', message)
                self.assertEqual(await self.wire({'provider': 'codex', 'answer_deltas': True} | fields),
                                 {'code': 'invalid_request', 'message': message})
        invalid = {'code': 'invalid_request', 'message': 'The SDK sent an invalid protocol frame.'}
        self.assertEqual(await self.wire({'answer_deltas': True, 'prompt': None}), invalid)
        for members in ('"answer_deltas":true,"answer_deltas":false',
                        '"answer_deltas":1e1000,"answer_\\u0064eltas":true'):
            raw = ('{"type":"run","run_id":"preflight","provider":"codex","cwd":".",'
                   '"prompt":"Synthetic.","permissions":"prompt_only","deadline_seconds":20,' + members + '}')
            self.assertEqual(await self.wire({}, raw=raw), invalid)
        for value in (None, 0, 1, 'true', [], {}):
            self.assertEqual(await self.wire({'answer_deltas': value}),
                             {'code': 'invalid_request', 'message': 'Invalid answer_deltas. Expected a boolean.'})

    @needs_debug_core
    async def test_disabled_d_evidence_wins_over_the_fixture_route(self):
        os_name = host_os()
        message = next(message for fields, message in cases(os_name, eligible=lambda *_: False) if fields == {
            'provider': 'claude', 'permissions': 'prompt_only', 'answer_deltas': True})
        request = RunRequest('claude', '.', Prompt.text('Synthetic.'), answer_deltas=True)
        await self.assert_entry_failure(request, 'unsupported_setting', message, os=os_name, eligible=False)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            argv = install_fake(root, 'claude', {'run': {'steps': []}})
            hooks = {HOOK_PREFIX + 'FIXTURE_CLI': argv[0], CONFINE_HOOK: str(root),
                     HOOK_PREFIX + 'EVIDENCE_OFF': 'claude:answer_deltas'}
            with patch.dict(os.environ, hooks):
                self.assertEqual(await self.wire({'answer_deltas': True, 'executable': argv}),
                                 {'code': 'unsupported_setting', 'message': message})
            self.assertEqual(observations(root, 'claude'), [])

    async def test_wire_false_d_keeps_the_legacy_result_path(self):
        self.assertEqual(await self.wire({'answer_deltas': False}), await self.wire({}))

    async def test_feature_status_includes_d_and_selected_combinations(self):
        for os_name in own_rows('darwin', 'linux', 'win32'):
            for fields, message in cases(os_name):
                info = ProviderInfo(fields['provider'])
                selected = tuple(name for name in ('output_schema', 'reports') if name in fields)
                with self.subTest(os=os_name, fields=fields):
                    status = info.feature_status(permissions=fields['permissions'], session=fields.get('session', 'ephemeral'),
                                                 resume='resume_session_id' in fields, selected=selected)[2]
                    self.assertEqual((status.name, status.available, status.code, status.message),
                                     ('answer_deltas', message is None, None if message is None else 'unsupported_setting', message))


class EncodingTest(unittest.TestCase):
    def test_non_boolean_d_uses_the_generated_selector_domain(self):
        expected = ('invalid_request', 'Invalid answer_deltas. Expected a true or false selector.')
        with patch.dict(_protocol_tables.RUN_SELECTOR_DOMAINS, answer_deltas='a true or false selector'):
            request = RunRequest('claude', '.', Prompt.text('Synthetic.'), answer_deltas=1)
            with self.assertRaises(_errors.WireError) as encoder:
                encode_run('r', request)
            self.assertEqual((encoder.exception.code, encoder.exception.message), expected)
        # The entry's answer is the core's, with the domain both were built with.
        with self.assertRaises(RunSettingError) as refused:
            preflight(request)
        domain = _protocol_tables.RUN_SELECTOR_DOMAINS['answer_deltas']
        self.assertEqual((refused.exception.code, refused.exception.message),
                         ('invalid_request', f'Invalid answer_deltas. Expected {domain}.'))

    def test_false_keeps_baseline_bytes_and_old_slots_default_to_false(self):
        old = RunRequest('claude', '.', Prompt.text('Synthetic.'))
        self.assertFalse(old.answer_deltas)
        self.assertNotIn(b'answer_deltas', encode_run('r', old))
        explicit = dataclasses.replace(old, answer_deltas=False)
        self.assertEqual(encode_run('r', old), encode_run('r', explicit))
        restored = RunRequest.__new__(RunRequest)
        restored.__setstate__(old.__getstate__()[:-1])
        self.assertEqual(restored, old)
        self.assertEqual(pickle.loads(pickle.dumps(dataclasses.replace(old, answer_deltas=True))).answer_deltas, True)
        encoded = _run_request.prepare_run('r', dataclasses.replace(old, answer_deltas=True), None)
        self.assertIs(json.loads(encoded)['answer_deltas'], True)


class DeliveryTest(unittest.IsolatedAsyncioTestCase):
    @needs_debug_core
    async def test_native_delta_precedes_same_message_completion_and_matches_snapshot(self):
        await self.observe(explicit=True, cancel=False)

    @needs_debug_core
    async def test_multiblock_messages_keep_final_message_deltas(self):
        for shape in ('thinking_first', 'split_text'):
            with self.subTest(shape=shape):
                await self.observe(explicit=True, cancel=False, shape=shape)

    @needs_debug_core
    async def test_cancel_after_native_delta(self):
        await self.observe(explicit=True, cancel=True)

    @needs_debug_core
    async def test_default_claude_streaming_keeps_its_native_deltas(self):
        await self.observe(explicit=False, cancel=False)

    @needs_debug_core
    async def test_restricted_codex_snapshots_carry_the_run_id(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            workspace = root / 'workspace'
            workspace.mkdir()
            message = lambda text: {'emit': {'type': 'item.completed', 'item': {'type': 'agent_message', 'text': text}}}
            run = {'steps': [{'emit': {'type': 'thread.started', 'thread_id': 'native'}}, {'emit': {'type': 'turn.started'}},
                             message('First.'), message('Second.'), {'emit': {'type': 'turn.completed'}}]}
            argv = install_fake(root, 'codex', {'account': {'result': FIXTURE_ACCOUNTS['codex']}, 'run': run})
            hooks = {CORE_PATH_VARIABLE: str(real_core()), HOOK_PREFIX + 'FIXTURE_CLI': argv[0], CONFINE_HOOK: str(root)}
            request = RunRequest('codex', workspace, Prompt.text('Synthetic.'), deadline_seconds=20)
            with patch.dict(os.environ, hooks):
                async with Client(executables={'codex': tuple(argv)}).start(request) as handle:
                    events = [event async for event in handle.events()]
                    result = await handle.wait()
            self.assertEqual((result.status, result.text), ('succeeded', 'Second.'), result.error)
            self.assertEqual([(event.run_id, event.kind, event.text) for event in events if event.kind.startswith('answer')],
                             [(handle.run_id, 'answer_snapshot', 'First.'), (handle.run_id, 'answer_snapshot', 'Second.')])
            self.assertEqual({event.run_id for event in events} | {result.run_id}, {handle.run_id})

    async def observe(self, *, explicit, cancel, shape='plain'):
        """Repeat delivery with fine, 15.6 ms and constant diagnostic clock samples."""
        for quantum in (1, 15_600_000, 10**30):
            with self.subTest(quantum=quantum):
                await self.observe_clock(explicit=explicit, cancel=cancel, quantum=quantum, shape=shape)

    async def observe_clock(self, *, explicit, cancel, quantum, shape):
        """Hold completion until public iteration records causal delivery."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            workspace = root / 'workspace'
            workspace.mkdir()
            stream = lambda event: {'emit': {'type': 'stream_event', 'parent_tool_use_id': None, 'event': event}}
            text = 'Synthetic answer.'
            def assistant(identity, block):
                return {'emit': {'type': 'assistant', 'parent_tool_use_id': None,
                                 'message': {'id': identity, 'content': [block]}}}

            steps = [
                {'emit': {'type': 'system', 'subtype': 'init', 'tools': [], 'mcp_servers': []}},
                stream({'type': 'message_start', 'message': {'id': 'primary'}}),
            ]
            thinking = shape == 'thinking_first'
            if thinking:
                steps += [stream({'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'thinking'}}),
                          assistant('primary', {'type': 'thinking', 'thinking': 'Synthetic.'}),
                          stream({'type': 'content_block_stop', 'index': 0})]
            chunks = ['Synthetic ', 'answer.'] if shape == 'split_text' else [text]
            for number, chunk in enumerate(chunks):
                index = number + int(thinking)
                steps += [stream({'type': 'content_block_start', 'index': index, 'content_block': {'type': 'text'}}),
                          stream({'type': 'content_block_delta', 'index': index, 'delta': {'type': 'text_delta', 'text': chunk}}),
                          {'wait_for_file': f'release-{number}', 'timeout_ms': 15000},
                          assistant('primary', {'type': 'text', 'text': chunk}),
                          stream({'type': 'content_block_stop', 'index': index})]
            steps += [stream({'type': 'message_stop'}),
                      {'emit': {'type': 'result', 'subtype': 'success', 'is_error': False, 'result': text}}]
            run = {'expect_argv': {'contains': ['--include-partial-messages'],
                                  'absent': ['--json-schema', '--append-system-prompt']}, 'steps': steps}
            # Both preflight and the debug core require the explicit confined fake route.
            argv = list(install_fake(root, 'claude', {'account': {'result': FIXTURE_ACCOUNTS['claude']}, 'run': run}))
            log = root / 'observer.jsonl'
            executable = _report_timing.install(root, argv, log, clock_quantum_ns=quantum)
            hooks = {CORE_PATH_VARIABLE: str(real_core()), HOOK_PREFIX + 'FIXTURE_CLI': executable[0], CONFINE_HOOK: str(root)}
            request = RunRequest('claude', workspace, Prompt.text('Synthetic.'), deadline_seconds=20, answer_deltas=explicit)
            delivered, events = [], []
            with patch.dict(os.environ, hooks):
                async with Client(executables={'claude': tuple(executable)}).start(request) as handle:
                    async for event in handle.events():
                        events.append(event)
                        if event.kind == 'answer_delta':
                            self.assertEqual(event.text, chunks[len(delivered)])
                            native = _report_timing.read_deltas(log)
                            self.assertEqual(len(native), len(delivered) + 1)
                            message, forwarded_at = native[-1]
                            at = _report_timing.record_delivery(log, message)
                            self.assertTrue(_report_timing.precedes(forwarded_at, at))
                            delivered.append((message, at))
                            if quantum == 10**30:
                                self.assertEqual((forwarded_at.timestamp_ns, at.timestamp_ns), (0, 0))
                            self.assertEqual(_report_timing.read_completions(log), [], 'completion crossed the barrier too early')
                            if cancel:
                                await handle.cancel()
                            else:
                                (root / f'release-{len(delivered) - 1}').touch()
                    result = await handle.wait()
                    self.assertIs(result, await handle.wait())
            self.assertEqual(len(delivered), len(chunks))
            self.assertEqual(''.join(event.text for event in events if event.kind == 'answer_delta'), text)
            self.assertEqual([event.sequence for event in events], list(range(1, len(events) + 1)))
            self.assertIs(events[-1].result, result)
            if cancel:
                self.assertEqual(result.status, 'cancelled')
                self.assertEqual(_report_timing.read_completions(log), [])
            else:
                self.assertEqual((result.status, result.text), ('succeeded', text), result.error)
                self.assertEqual([event.text for event in events if event.kind == 'answer_snapshot'], [text])
                completions = _report_timing.read_completions(log)
                self.assertEqual([message for message, _ in completions], [1])
                self.assertEqual({message for message, _ in delivered}, {completions[-1][0]})
                if quantum == 10**30:
                    self.assertEqual({stamp.timestamp_ns for _, stamp in completions}, {0})
                self.assertEqual(_report_timing.delta_verdict(completions, delivered), _report_timing.PASS)
