"""Configured D qualification, capability negotiation and public event delivery."""

import asyncio
import itertools
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import _report_timing as timing
from _asking import evidence_off, own_rows, preflight
from _binaries import needs_debug_core
from _repository import CURRENT
from _binaries import fake_core
from _scenarios import ScopedCoreTestMixin, install_sidecar, read_observations, checked_steps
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


def closed_rows(provider, *, ordinary=True, delta=True):
    """The evidence rows of `provider` that a selection takes away."""
    return [f'{provider}:{feature}' for feature, enabled in (('run_user_cli', ordinary), ('answer_deltas', delta))
            if not enabled]


@needs_debug_core
class SelectionTest(unittest.TestCase):
    def test_independent_provider_os_and_ordinary_qualification(self):
        for provider, system, ordinary, delta in itertools.product(
            PROVIDERS, own_rows(*SYSTEMS), (False, True), (False, True),
        ):
            # Only `provider` is qualified, as far as this selection goes.
            rows = closed_rows(provider, ordinary=ordinary, delta=delta) + [
                row for other in PROVIDERS if other != provider
                for row in closed_rows(other, ordinary=False, delta=False)]
            with self.subTest(provider=provider, system=system, ordinary=ordinary, delta=delta), evidence_off(*rows):
                if ordinary and delta:
                    preflight(request(provider))
                else:
                    with self.assertRaises(RunSettingError):
                        preflight(request(provider))
                for other in PROVIDERS:
                    if other != provider:
                        with self.assertRaises(RunSettingError):
                            preflight(request(other))
                if ordinary:
                    preflight(RunRequest(provider, '.', Prompt.text('Synthetic'), permissions='user_cli', workspace_trusted=True))

    def test_clean_codex_remedy_requires_build_only_without_configured_qualification(self):
        for ordinary, delta in itertools.product((False, True), repeat=2):
            with evidence_off(*closed_rows('codex', ordinary=ordinary, delta=delta)):
                with self.assertRaises(RunSettingError) as caught:
                    preflight(RunRequest('codex', '.', Prompt.text('Synthetic'), answer_deltas=True))
                self.assertEqual('Requires a Codex build' in caught.exception.message, not (ordinary and delta))
                self.assertIn('permissions="user_cli", workspace_trusted=True', caught.exception.message)
                self.assertIn('omit approval_policy, omit approval_timeout_seconds', caught.exception.message)

    def test_unsolicited_configured_delta_is_rejected(self):
        from agent_subprocess._wire import InboundFrames, WireError
        decoder = InboundFrames('r', 'claude', opt_ins=frozenset({'workspace_trusted'}))
        decoder.accept(json.dumps(dict(type='hello', protocol=1, core_version='0.6.0', features=CURRENT)).encode())
        with self.assertRaises(WireError):
            decoder.accept(json.dumps(dict(type='event', run_id='r', provider='claude', sequence=1, kind='answer_delta', text='Unsolicited')).encode())

    def test_configured_discard_notice_preserves_cancelled_terminal(self):
        from agent_subprocess._wire import InboundFrames
        decoder = InboundFrames('r', 'codex', opt_ins=frozenset({'workspace_trusted', 'answer_deltas'}))
        def accept(frame):
            return decoder.accept(json.dumps(frame).encode())
        accept(dict(type='hello', protocol=1, core_version='0.6.0', features=CURRENT))
        notice = accept(dict(type='session_event', session_ref='r', provider='codex', sequence=1,
                             turn_id=None, kind='notice', data=dict(reason='events_discarded', count=2)))
        self.assertEqual(notice['data']['count'], 2)
        result = accept(dict(type='finished', result=dict(run_id='r', provider='codex', status='cancelled',
                        text=None, error=dict(code='cancelled', message='Cancelled.'))))
        self.assertEqual(result.result.status, 'cancelled')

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


class PublicTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_all_four_required_bit_combinations(self):
        for provider, run_bit, delta_bit in itertools.product(PROVIDERS, (False, True), (False, True)):
            with self.subTest(provider=provider, run_bit=run_bit, delta_bit=delta_bit):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ('core.exe' if os.name == 'nt' else 'core')
                    missing = {bit for bit, enabled in (('run_user_cli', run_bit), ('answer_deltas', delta_bit)) if not enabled}
                    bits = [bit for bit in CURRENT if bit not in missing]
                    install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                        {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=bits)},
                        *([] if missing else checked_steps('d', True)),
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
                        self.assertIs(json.loads(sent.splitlines()[-1])['answer_deltas'], True)
                    else:
                        self.assertEqual(result.error.code, 'core_error')
                        self.assertEqual(sent, b'', 'incompatible core stdin was touched')

    async def test_public_delta_credit_snapshot_and_cancel(self):
        # The core's native adapter/barrier proof lives in one_turn/tests.rs.
        # This checks the SDK transport and iteration with the same one-frame window.
        for provider, cancel in itertools.product(PROVIDERS, (False, True)):
            with self.subTest(provider=provider, cancel=cancel):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ('core.exe' if os.name == 'nt' else 'core')
                    def event(sequence, kind, text):
                        return dict(type='event', run_id='d', provider=provider, sequence=sequence, kind=kind, text=text)
                    steps = [
                        {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=[*CURRENT, 'interactive_event_credit'])},
                        *checked_steps('d', True),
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
                                    self.assertEqual(item.run_id, 'd')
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

    def test_commentary_and_unopened_items_never_enter_observations(self):
        for phase, opened in (("commentary", True), ("final_answer", False)):
            with self.subTest(phase=phase, opened=opened):
                messages = timing.Messages()
                params = dict(threadId='t', turnId='u', item=dict(id='a', type='agentMessage', phase=phase))
                if opened:
                    self.assertIsNone(messages.completion(dict(method='item/started', params=params)))
                self.assertIsNone(messages.delta(dict(method='item/agentMessage/delta', params=dict(threadId='t', turnId='u', itemId='a', delta='text'))))
                self.assertIsNone(messages.completion(dict(method='item/completed', params=params)))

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
        spec = importlib.util.spec_from_file_location('d2b_generator', repository / 'scripts/checks/gen_protocol_tables.py')
        generator = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(generator)
        original = json.loads((repository / 'src/protocol/run-evidence.json').read_text())
        for provider, system in itertools.product(PROVIDERS, SYSTEMS):
            with self.subTest(provider=provider, system=system), tempfile.TemporaryDirectory() as directory:
                rows = json.loads(json.dumps(original))
                rows['usage_routes'] = []
                for row in rows['configured_routes']:
                    row.update(status='PROVISIONAL', enabled=False)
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


class NativePublicTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_native_completion_waits_for_public_iteration(self):
        """The typed Rust fixture starts this test against its real serve loop."""
        raw = os.environ.get('AGENT_SUBPROCESS_D2B_BRIDGE')
        if raw is None:
            self.skipTest('run by the candidate core configured_deltas_public_python_native_barrier test')
        descriptor = json.loads(raw)
        root = Path(descriptor['root'])
        provider, cancel = descriptor['provider'], descriptor['cancel']
        log = root / 'public-observer.jsonl'
        executable = timing.install(root, descriptor['argv'], log)
        # Relay bytes only. The Rust fixture supplies the candidate core, not a
        # scripted hello/event producer. Keep this transport shim outside production.
        read_fd, write_fd = os.dup(sys.stdin.fileno()), os.dup(sys.stdout.fileno())
        os.set_inheritable(read_fd, True)
        os.set_inheritable(write_fd, True)
        handles = (read_fd, write_fd)
        if os.name == 'nt':
            import msvcrt
            handles = tuple(msvcrt.get_osfhandle(fd) for fd in handles)
        self.addCleanup(os.close, read_fd)
        self.addCleanup(os.close, write_fd)
        relay = """
import os, sys, threading
read, write = map(int, sys.argv[1:])
if os.name == 'nt':
    import msvcrt
    read = msvcrt.open_osfhandle(read, os.O_RDONLY | os.O_BINARY)
    write = msvcrt.open_osfhandle(write, os.O_WRONLY | os.O_BINARY)
def input():
    try:
        while data := os.read(0, 65536):
            view = memoryview(data)
            while view: view = view[os.write(write, view):]
    except OSError: pass
    finally: os.close(write)
threading.Thread(target=input, daemon=True).start()
while data := os.read(read, 65536):
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()
"""
        relay_processes, relay_stderr = [], bytearray()
        receive_data = _core._CorePipe.data_received

        def capture_stderr(pipe, data):
            if pipe._fd == 2:
                relay_stderr.extend(data)
            receive_data(pipe, data)

        def connect(core):
            import subprocess
            argv = [sys.executable, '-c', relay, *(str(h) for h in handles)]
            options = dict(close_fds=False, bufsize=0, **_core._NEW_GROUP)
            if os.name == 'nt':
                child, pipes = _core._spawn_overlapped(argv, **options)
            else:
                child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                         stderr=subprocess.PIPE, **options)
                pipes = (child.stdin, child.stdout, child.stderr)
            relay_processes.append(child)
            return child, pipes
        delivered, snapshots, events = [], [], []
        watchdog = descriptor['deadline_seconds'] + _core.WATCHDOG_SECONDS
        selected = RunRequest(provider, descriptor['cwd'], Prompt.text('Synthetic\n"escaped"'),
                              permissions='user_cli', workspace_trusted=True, answer_deltas=True,
                              model=descriptor['model'], effort=descriptor['effort'],
                              deadline_seconds=descriptor['deadline_seconds'])
        with patch.object(tables, 'RUN_EVIDENCE', evidence(provider)), patch.object(
            _core, '_spawn_core', connect
        ), patch.object(_core._CorePipe, 'data_received', capture_stderr), patch.dict(
            os.environ, {_core.CORE_PATH_VARIABLE: sys.executable}
        ):
            async with Client(executables={provider: tuple(executable)}).start(selected) as run:
                async with asyncio.timeout(watchdog):
                    async for event in run.events():
                        events.append(event.kind)
                        if event.kind == 'answer_delta':
                            self.assertEqual(event.text, 'Answer')
                            native = timing.read_deltas(log)
                            self.assertEqual(len(native), 1)
                            identity, received = native[0]
                            at = timing.record_delivery(log, identity)
                            self.assertTrue(timing.precedes(received, at))
                            self.assertEqual(timing.read_completions(log), [])
                            self.assertFalse((root / 'delta-completed').exists())
                            delivered.append((identity, at))
                            if cancel:
                                await run.cancel()
                            else:
                                (root / 'delta-release').touch()
                        elif event.kind == 'answer_snapshot':
                            snapshots.append(event.text)
                    result = await run.wait()
                await asyncio.wait_for(run._transport.closed(), watchdog)
        self.assertEqual(len(relay_processes), 1)
        self.assertEqual(relay_processes[0].returncode, 0, bytes(relay_stderr))
        self.assertEqual(bytes(relay_stderr), b'')
        self.assertEqual(len(delivered), 1, f'suppressed or delayed native delta: {result!r}, events={events!r}')
        self.assertEqual(events.count('finished'), 1)
        self.assertEqual(result.status, 'cancelled' if cancel else 'succeeded', result.error)
        if not cancel:
            self.assertEqual((result.text, snapshots), ('Answer', ['Answer']))
            self.assertEqual(timing.delta_verdict(timing.read_completions(log), delivered), timing.PASS)
