"""Phase 5 compatibility against externally supplied, frozen 0.6.0 artifacts.

AGENT_SUBPROCESS_FROZEN_060_SDK names its sdks/python/src directory.
AGENT_SUBPROCESS_PRIOR_CORE names its native core binary. No artifacts are vendored.
"""

import asyncio
import json
import os
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _repository import OLDER_CORE
from _binaries import fake_cli, fake_core, real_core
from _scenarios import ScopedCoreTestMixin, ANSWER, READ_PROMPT, codex_scenario, write_scenario, workspace_directory, install_sidecar, read_observations
from agent_subprocess import Client, Prompt, RunRequest, _client, _core, _protocol_tables, _run_rules

# Run imports in a fresh interpreter, so the frozen SDK cannot reuse current modules.
FROZEN_WORKER = '''
import asyncio, json, os
from agent_subprocess import Client, Prompt, RunRequest
async def main():
    settings = json.loads(os.environ['COMPAT_SETTINGS'])
    client = Client(executables={p: tuple(settings['argv']) for p in ('claude', 'codex')})
    if settings['operation'] == 'inventory':
        entries = await client.list_providers()
        print(json.dumps([entry.provider for entry in entries]))
    else:
        result = await client.run(RunRequest(settings['provider'], settings['cwd'], Prompt.text('Synthetic'), permissions=settings['permissions']))
        print(json.dumps({'status': result.status, 'text': result.text, 'code': None if result.error is None else result.error.code}))
asyncio.run(main())
'''


def artifact(name):
    """Require a supplied artifact without silently substituting the current build."""
    value = os.environ.get(name)
    if not value:
        raise unittest.SkipTest(f'{name} is unset; provide the frozen artifact to run mixed-version acceptance')
    path = Path(value).resolve()
    if not path.exists():
        raise AssertionError(f'{name} does not exist')
    return path


class ConfiguredVersionTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.scenario = self.root / 'provider.json'
        self.observed = self.root / 'provider.jsonl'
        write_scenario(self.scenario, codex_scenario(READ_PROMPT, *ANSWER), self.observed.name)
        self.argv = (str(fake_cli()), str(self.scenario))

    def no_launches(self):
        self.assertFalse(self.observed.exists(), 'a refusal launched a provider process')

    async def test_frozen_sdk_clean_inventory_and_bare_configured_request(self):
        sdk = artifact('AGENT_SUBPROCESS_FROZEN_060_SDK')
        self.assertIn('version = "0.6.0"', (sdk.parent / 'pyproject.toml').read_text())
        candidate = real_core()
        async def frozen(operation, provider='codex', permissions='prompt_only'):
            settings = dict(operation=operation, provider=provider, permissions=permissions, cwd=str(self.root), argv=self.argv)
            env = {**os.environ, 'PYTHONPATH': str(sdk), _core.CORE_PATH_VARIABLE: str(candidate), 'COMPAT_SETTINGS': json.dumps(settings)}
            child = await asyncio.create_subprocess_exec(sys.executable, '-c', FROZEN_WORKER, env=env, cwd=self.root, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            out, err = await asyncio.wait_for(child.communicate(), 30)
            self.assertEqual(child.returncode, 0, err.decode())
            return json.loads(out)
        self.assertEqual((await frozen('run'))['status'], 'succeeded')
        self.assertEqual(await frozen('inventory'), ['codex', 'claude'])
        self.observed.unlink(missing_ok=True)
        for provider in ('claude', 'codex'):
            result = await frozen('run', provider, 'user_cli')
            self.assertEqual(result['code'], 'invalid_request')
            self.no_launches()

    async def test_raw_wire_missing_consent_twin(self):
        for provider in ('claude', 'codex'):
            child = await asyncio.create_subprocess_exec(str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            hello = json.loads(await asyncio.wait_for(child.stdout.readline(), 10))
            self.assertIn('run_user_cli', hello['features'])
            frame = dict(type='run', run_id='compat', provider=provider, cwd=str(self.root), prompt='Synthetic', permissions='user_cli', deadline_seconds=5, executable=self.argv)
            child.stdin.write(json.dumps(frame).encode()+b'\n')
            await child.stdin.drain()
            async def terminal():
                lines = []
                while line := await child.stdout.readline():
                    lines.append(line)
                    if json.loads(line)['type'] == 'finished': return b''.join(lines)
                self.fail('missing terminal')
            out = await asyncio.wait_for(terminal(),15)
            _, err = await child.communicate()
            self.assertEqual(child.returncode, 0, err.decode())
            results = [json.loads(line) for line in out.splitlines() if json.loads(line)['type'] == 'finished']
            self.assertEqual(len(results), 1)
            self.assertEqual(results[0]['result']['error']['code'], 'invalid_request')
            self.no_launches()

    async def check_current(self, binary, *, baseline=True):
        with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}):
            client = Client(executables={'codex': self.argv, 'claude': self.argv})
            if baseline:
                async with self.core_scope():
                    result = await client.run(RunRequest('codex', self.root, Prompt.text('Synthetic')))
                # A core that lacks any required bit is old for every run, a plain one too.
                self.assertEqual((result.error.code, result.error.message), ('core_error', OLDER_CORE))
                self.observed.unlink(missing_ok=True)
                (self.root / "core.jsonl").unlink(missing_ok=True)
            for provider in ('claude', 'codex'):
                evidence = frozenset({('run_user_cli', provider, _run_rules.host_os(), 'user_cli', 'ephemeral')})
                writes = []
                original = _core.CoreTransport._write
                def observe(owner, frame):
                    writes.append(frame)
                    return original(owner, frame)
                with patch.object(_protocol_tables, 'RUN_EVIDENCE', evidence), patch.object(_core.CoreTransport, '_write', observe):
                    async with self.core_scope():
                        result = await client.run(RunRequest(provider, self.root, Prompt.text('Synthetic'), permissions='user_cli', workspace_trusted=True))
                self.assertEqual(result.error.code, 'core_error')
                self.assertEqual(writes, [], 'incompatible core stdin was touched')
                self.no_launches()

    async def test_current_sdk_against_actual_prior_core(self):
        await self.check_current(artifact('AGENT_SUBPROCESS_PRIOR_CORE'))

    async def test_current_sdk_each_missing_required_bit(self):
        # Ordinary configured manual runs require only run_user_cli. A2 and D2b
        # bits cannot become implicit dependencies of this compatibility gate.
        for bits in ([], ['interactive', 'approval_policy', 'answer_deltas']):
            async with self.case_directory():
                binary = self.root / ('scripted.exe' if os.name == 'nt' else 'scripted')
                install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': [
                    {'emit': dict(type='hello', protocol=1, core_version='0.6.0', features=bits)},
                    {'read_stdin': {'lines': 1}},
                    {'emit': dict(type='finished', result=dict(run_id='baseline', provider='codex', status='succeeded', text='Ready.', error=None))},
                    # Exit publishes another observation snapshot after finished.
                    {'sleep_ms': 100},
                ]}, 'core.jsonl')
                transports = []
                unlink = Path.unlink

                def track(*args, **kwargs):
                    transport = self.scoped_transport(*args, **kwargs)
                    transports.append(transport)
                    return transport

                def reset(path, *args, **kwargs):
                    if path == self.root / 'core.jsonl':
                        self.assertTrue(transports[0]._cleaned.done(),
                                        'baseline writer still owns the observation log')
                    return unlink(path, *args, **kwargs)

                with patch.object(_client.uuid, 'uuid4', return_value=SimpleNamespace(hex='baseline')), patch.object(
                    _client, 'CoreTransport', track
                ), patch.object(Path, 'unlink', reset):
                    await self.check_current(binary)
                records = read_observations(self.root / 'core.jsonl')
                self.assertFalse(any(row['event'] == 'read' and row['hex'] for row in records))
