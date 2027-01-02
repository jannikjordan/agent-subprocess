"""Operation discovery is bound to the returned worker and candidate facts."""

import asyncio
import dataclasses
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

from _binaries import real_core
from _repository import CURRENT
from _scenarios import ScopedCoreTestMixin

from agent_subprocess import ProviderInfo, Client, _status
from agent_subprocess._models import _Origin
from agent_subprocess._codec.providers import _provider_info
from agent_subprocess._codec.errors import WireError
from test_wire import info

BITS = ('output_schema', 'reports', 'answer_deltas', 'session', 'interactive',
        'interactive_ephemeral', 'interactive_permission_modes')


class Listed(ProviderInfo):
    """A `ProviderInfo` as a core with the features of its origin listed it. The
    real core answers, told those features instead of the ones its hello names."""

    __slots__ = ()

    def feature_status(self, **query):
        origin = self._inventory.origin
        ask = _status.ask_core

        def as_listed(core, question, seconds):
            def told(hello):
                return question(dataclasses.replace(
                    hello, core_version=origin.core_version, features=origin.features))

            return ask(core, told, seconds)

        with patch.object(_status, 'ask_core', as_listed):
            return ProviderInfo.feature_status(self, **query)


# (listed banner, chat candidate's banner, chat floor) per provider: the core
# refuses facts that carry another provider's banner.
_CANDIDATES = {
    'codex': ('codex-cli 0.177.4', 'codex-cli 0.177.5', '0.177.4'),
    'claude': ('2.1.400 (Claude Code)', '2.1.401 (Claude Code)', '2.1.346'),
}


def entry(provider='codex', *, bits=BITS, missing=False, evidence=True):
    version, chat_version, chat_floor = _CANDIDATES[provider]
    raw = info(provider, executable=None if missing else '/synthetic/cli', version=version, compatible=not missing)
    raw['feature_checks'] = {
        'run': dict(source='base', version=raw['version'], compatible=not missing, problem=None,
                    capabilities={'output_schema': None, 'reports': None, 'persistent': None, 'resume': None},
                    evidence=[['reports', 'prompt_only', 'ephemeral']] if evidence else [],
                    session=evidence, route_checks={f'{profile}/{retention}{suffix}': None for profile in ('prompt_only', 'workspace_read') for retention in ('ephemeral', 'persistent', 'resume') for suffix in ('', '/output_schema', '/reports', '/answer_deltas')}, deferred=['account', 'workspace', 'runtime', 'credentials']),
        'interactive': dict(source='fallback', version=chat_version, compatible=True, problem=None,
                            evidence=['interactive', 'interactive_auto_review', 'interactive_full_access'],
                            minimum_version=chat_floor, ephemeral_error=None, route_checks={f'user_cli/{retention}': None for retention in ('ephemeral', 'persistent', 'resume')},
                            deferred=['account', 'workspace_trust', 'runtime', 'rpc', 'credentials']),
    }
    return on_real_core(_provider_info(raw, provider), bits)


def on_real_core(info, bits=None):
    """`info` as the real core answers for it, told `bits` or the features its
    own core listed."""
    if info._inventory is None:
        return info  # Built without a core: it asks the configured one.
    origin = info._inventory.origin
    if origin is None:
        origin = _Origin(real_core(), 'synthetic', (), sys.platform)
    origin = dataclasses.replace(origin, path=real_core(), features=origin.features if bits is None else tuple(bits))
    result = object.__new__(Listed)
    for member in dataclasses.fields(ProviderInfo):
        object.__setattr__(result, member.name, getattr(info, member.name))
    object.__setattr__(result, '_inventory', dataclasses.replace(info._inventory, origin=origin, answers={}))
    return result


def rows(info, operation='run'):
    """(name, available, code) of every row of one question."""
    return {(row.name, row.available, row.code) for row in info.feature_status(operation=operation)}


def statuses(entry, **kwargs):
    return {item.name: item for item in entry.feature_status(operation='run', **kwargs)}


SETUP_URLS = {"codex": "https://developers.openai.com/codex/cli/",
              "claude": "https://code.claude.com/docs/en/setup"}


class OperationDiscoveryTest(unittest.TestCase):
    def test_static_default_is_independent_and_immutable(self):
        a, b = ProviderInfo('codex'), entry(bits=())
        self.assertEqual(a.feature_status(), b.feature_status())
        self.assertEqual(len(a.feature_status()), 3)
        status = statuses(b)['reports']
        with self.assertRaises(dataclasses.FrozenInstanceError):
            status.available = True

    def test_reports_are_requestable_with_deferred_key_and_exact_missing_bit(self):
        a = entry()
        report = statuses(a)['reports']
        self.assertTrue(report.available)
        self.assertNotIn('reports', a.features)
        self.assertIn('developer_instructions', report.deferred_checks)
        self.assertEqual(report.message, 'Codex task reports (reports) are requestable. Codex checks developer_instructions at launch.')
        absent = statuses(entry(bits=tuple(x for x in BITS if x != 'reports')))['reports']
        self.assertEqual((absent.code, absent.message), ('core_error', 'Codex reports needs a worker advertising reports. Upgrade the SDK and bundled core together.'))
        missing = statuses(entry(missing=True))['reports']
        self.assertEqual((missing.code, missing.message), ('cli_missing', 'Install Codex CLI or select it with Client(executables=...).'))
        self.assertEqual(statuses(entry(evidence=False))['reports'].code, 'unsupported_setting')

    def test_static_exclusions_precede_hello_and_all_configured_options_stay_off(self):
        a = entry(bits=())
        self.assertEqual(statuses(a, permissions='workspace_read')['answer_deltas'].code, 'unsupported_setting')
        self.assertTrue(all(not x.available for x in statuses(a, permissions='user_cli').values()))
        self.assertEqual(statuses(a, selected=('output_schema',))['reports'].code, 'unsupported_setting')

    def test_chat_uses_its_own_version_floor_and_modes(self):
        a = entry()
        checks = {x.name: x for x in a.feature_status(operation='interactive', session='ephemeral')}
        self.assertTrue(checks['text'].available)
        self.assertTrue(checks['auto_review'].available)
        self.assertEqual(checks['text'].minimum_version, '0.177.4')
        self.assertFalse(checks['reports'].available)
        self.assertFalse(checks['auto_approve'].available)
        self.assertEqual(a.version, 'codex-cli 0.177.4')

    def test_chat_floor_refusal_and_contradictory_base_facts(self):
        a = entry()
        checks = a._inventory.facts['feature_checks']
        checks['interactive']['ephemeral_error'] = {'code': 'unsupported_setting', 'message': 'Codex ephemeral interactive session requires Codex CLI 0.177.4 or newer. Detected 0.177.3. Upgrade the CLI or select a compatible installation with Client(executables=...).'}
        del checks['run']
        status = {x.name: x for x in a.feature_status(operation='interactive', session='ephemeral')}['text']
        self.assertEqual(status.code, 'unsupported_setting')
        self.assertEqual(status.minimum_version, '0.177.4')
        self.assertIn('Detected 0.177.3.', status.message)
        b = entry()
        b._inventory.facts['feature_checks']['run']['version'] = 'codex-cli 0.177.5'
        self.assertEqual({(available, code) for _, available, code in rows(b)}, {(False, 'core_error')})

    def test_chat_defaults_and_command_admission_match_both_retentions(self):
        from agent_subprocess import SessionRequest
        a = entry(bits=('interactive',))
        default = {x.name: x for x in a.feature_status(operation='interactive')}
        self.assertEqual(SessionRequest('codex', '.', workspace_trusted=True).session, 'persistent')
        self.assertTrue(default['text'].available)
        for control in ('set_mode', 'set_title'):
            self.assertTrue(default[control].available)
        ephemeral = {x.name: x for x in entry().feature_status(operation='interactive', session='ephemeral')}
        for control in ('set_mode', 'set_title'):
            self.assertFalse(ephemeral[control].available)
            self.assertIn('session="persistent"', ephemeral[control].message)
        missing_bit = {x.name: x for x in a.feature_status(operation='interactive', session='ephemeral')}
        self.assertEqual(missing_bit['text'].code, 'core_error')
        self.assertIn('interactive_ephemeral', missing_bit['text'].message)
        self.assertEqual(len(a.feature_status()), 3)

    def test_old_core_and_old_pickles_have_safe_defaults(self):
        a = ProviderInfo('codex')
        self.assertEqual(statuses(a)['text'].code, 'unsupported_setting')
        del a  # An older pickle has no newly appended slots.
        a = object.__new__(ProviderInfo)
        a.__setstate__(['codex'])
        self.assertEqual(statuses(a)['text'].code, 'unsupported_setting')

    def test_known_bad_facts_refuse_and_unknown_additions_are_ignored(self):
        raw = info('codex', feature_checks={'run': {'source': 'other'}})
        bad = on_real_core(_provider_info(raw, 'codex'), BITS)
        self.assertEqual({(available, code) for _, available, code in rows(bad)}, {(False, 'core_error')})
        raw = info('codex', feature_checks={'future': {'anything': 1}})
        self.assertIsNone(_provider_info(raw, 'codex').error)

    def test_every_registered_feature_has_an_independent_expected_route(self):
        import sys
        expected_names = ('text', 'workspace_read', 'user_cli', 'output_schema', 'reports',
                          'answer_deltas', 'persistent', 'resume', 'approval_forwarding', 'timeout',
                          'auto_approve', 'auto_deny', 'interactive', 'ask', 'accept_edits', 'plan',
                          'auto_review', 'full_access', 'interrupt', 'set_mode', 'set_title', 'usage',
                          'run_usage', 'live_usage', 'max_turns')
        a = entry(bits=(*BITS, "turn_usage"))
        run = statuses(a)
        self.assertEqual(tuple(run), (*expected_names, 'usage_headroom', 'image_input', 'model_catalog', 'codex_model_aliases',
                                     'api_key_auth',
                                     'web_search', 'web_fetch', 'image_generation',
                                     'sub_agents', 'codex_browser_use', 'codex_computer_use',
                                     'codex_memories', 'codex_view_image'))
        self.assertEqual({name for name, value in run.items() if value.available},
                         {'text', 'reports', 'persistent', 'resume', 'timeout'} |
                         ({'workspace_read'} if sys.platform == 'darwin' else set()))
        chat = a.feature_status(operation='interactive', session='ephemeral')
        self.assertEqual(tuple(x.name for x in chat), (*expected_names[:-1], "turn_usage", "context_usage", "compact", "context_window", "max_turns", "codex_model_aliases"))
        self.assertEqual({x.name for x in chat if x.available},
                         set(expected_names) - {'workspace_read', 'output_schema', 'reports',
                                                'answer_deltas', 'auto_approve', 'auto_deny', 'set_mode', 'set_title',
                                                'run_usage', 'live_usage', 'max_turns'})

        checks = a._inventory.facts["feature_checks"]
        checks["interactive"]["evidence"].append("turn_usage/user_cli/persistent/ask")
        del checks["run"]
        for retention in ("persistent", "ephemeral"):
            status = next(item for item in a.feature_status(operation="interactive", session=retention)
                          if item.name == "turn_usage")
            self.assertEqual((status.available, status.live_verified), (retention == "persistent",) * 2)
        for bits, available in (((), False), (("chat_context",), True)):
            chat = entry(bits=(*BITS, *bits)).feature_status(operation="interactive", selected=("context_usage",))
            self.assertEqual({item.available for item in chat if item.name == "context_usage"}, {available})
        # An older core lists chat_context alone and takes neither of these.
        for bits, available in ((("chat_context",), False), (("chat_context", "chat_compact"), True)):
            names = ("compact", "context_window")
            chat = entry(bits=(*BITS, *bits)).feature_status(operation="interactive", selected=names)
            self.assertEqual({item.available for item in chat if item.name in names}, {available})

    def test_named_app_servers_require_the_app_tools_profile(self):
        for operation in ("run", "interactive"):
            options = entry("claude").feature_status(
                operation=operation, selected=("app_tools_multi_server",), session="ephemeral",
            )
            named = next(feature for feature in options if feature.name == "app_tools_multi_server")
            self.assertEqual((named.available, named.reason), (False, "unsupported_route"))

    def test_previous_provider_pickle_layout_restores_auth_inventory(self):
        previous_state = [
            "claude", None, None, False, "unknown", None, (), "not_requested", None, (),
            ("auth",), (("auth", (("auth_status", "Unavailable"),)),), "auth",
        ]
        restored = ProviderInfo.__new__(ProviderInfo)
        restored.__setstate__(previous_state)
        # Its facts are of no core of today: it loads as never probed.
        self.assertIsNone(restored._inventory)
        real_core()
        self.assertEqual(restored.feature_status(operation="auth"),
                         ProviderInfo("claude").feature_status(operation="auth"))

    def test_auth_detection_rejects_contradictory_evidence(self):
        for code, version in (("cli_missing", "codex-cli 0.177.9"),
                              ("unsupported_setting", "codex-cli 0.179.0"),
                              ("unsupported_setting", "0.177.9 (Claude Code)"),
                              ("unsupported_setting", "codex-cli 0.177.9-rc.1")):
            with self.subTest(code=code, version=version):
                listed = _provider_info(info("codex", executable="/test/codex", version=version,
                                             error={"code": code, "message": "Unavailable"},
                                             operation_facts_v1={"auth": {
                                                 "reason": "cli_too_old", "minimum_version": "0.178.0",
                                             }}), "codex")
                self.assertEqual({(available, code) for _, available, code in rows(on_real_core(listed, BITS), "auth")},
                                 {(False, "core_error")})

    def test_auth_detection_validates_outdated_build_metadata(self):
        for suffix, valid in (
            ("+build.1", True), ("+-build.001", True), ("+", False), ("+.build", False),
            ("+build.", False), ("+build+extra", False), ("+build..extra", False),
            ("+build_extra", False), ("+bუild", False),
        ):
            with self.subTest(suffix=suffix):
                raw = info("codex", executable="/test/codex", version=f"codex-cli 0.177.9{suffix}",
                           error={"code": "unsupported_setting", "message": "Unavailable"},
                           operation_facts_v1={"auth": {
                               "reason": "cli_too_old", "minimum_version": "0.178.0",
                           }})
                listed = _provider_info(raw, "codex")
                self.assertEqual(listed.error.code, "cli_too_old")
                refused = {code for _, _, code in rows(on_real_core(listed, BITS), "auth")} == {"core_error"}
                self.assertEqual(refused, not valid)

    def test_terminal_refusal_does_not_inherit_missing_cli_remedy(self):
        entry = _provider_info(info("claude", error={"code": "cli_missing", "message": "Install CLI."},
                                    feature_checks={"auth": {
                                        "auth_status": "Install CLI.", "terminal_sign_in": "Needs a terminal.",
                                    }}, operation_facts_v1={"auth": {
                                        "reason": "cli_missing", "minimum_version": "2.1.351",
                                    }}), "claude")
        status, terminal, gui = entry.feature_status(operation="auth")
        self.assertEqual((gui.name, gui.reason), ("gui_sign_in", "core_unavailable"))
        self.assertEqual(status.code, "cli_missing")
        self.assertTrue(status.remedy)
        self.assertEqual((terminal.code, terminal.message, terminal.remedy),
                         ("unsupported_setting", "Needs a terminal.", None))

    def test_old_reader_skips_optional_facts_and_known_duplicates_refuse(self):
        from agent_subprocess._codec import frame_reader as _frame_reader, inbound as _inbound
        raw = info('codex', feature_checks={'future': {}})
        finished = {'type': 'finished', 'providers': [raw, info('claude')]}
        hello = json.dumps({'type': 'hello', 'protocol': 1, 'core_version': '0.6.0', 'features': CURRENT},
                           separators=(',', ':')).encode()
        fields = {k: v for k, v in _frame_reader._PROVIDER_INFO.items() if k != 'feature_checks'}
        with patch.dict(_frame_reader._PROVIDER_INFO, fields, clear=True):
            stream = _inbound.InboundFrames()
            stream.accept(hello)
            result = stream.accept(json.dumps(finished).encode())
            self.assertNotIn('feature_checks', result.result[0]._inventory.facts)
        stream = _inbound.InboundFrames()
        stream.accept(hello)
        duplicate = json.dumps(finished).replace('"future": {}', '"run": {}, "run": {}')
        with self.assertRaises(WireError):
            stream.accept(duplicate.encode())


class HelloCaptureTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_auth_operation_facts_negotiation(self):
        from agent_subprocess import _client
        from _binaries import fake_core
        from _scenarios import install_sidecar, read_observations

        auth = dict.fromkeys(("auth_status", "device_sign_in", "sign_out"))
        auth.update(browser_sign_in="Browser unavailable.", terminal_sign_in="Terminal unavailable.")
        for mode in ("legacy", "valid", "missing", "malformed", "unsolicited",
                     "gui", "gui_missing", "gui_malformed", "gui_unsolicited"):
            with self.subTest(mode=mode):
                async with self.case_directory() as directory:
                    binary = directory / fake_core().name
                    observed = "auth-inventory.observed"
                    # The modes without a required bit are older cores, which get nothing.
                    lacking = {"legacy": "operation_facts_v1", "unsolicited": "operation_facts_v1",
                               "gui_unsolicited": "claude_gui_auth"}.get(mode)
                    features = [name for name in CURRENT if name != lacking]
                    providers = [info(provider, compatible=True, executable="/synthetic/cli", feature_checks={"auth": auth})
                                 for provider in ("codex", "claude")]
                    if mode in ("valid", "malformed", "unsolicited") or mode.startswith("gui"):
                        for entry, minimum in zip(providers, ("0.178.0", "2.1.351")):
                            entry["operation_facts_v1"] = {
                                "auth": {"reason": [] if mode == "malformed" else None,
                                         "minimum_version": minimum},
                            }
                            # A current core lists `install_cli`, so its auth facts carry it.
                            entry["operation_facts_v1"]["install_cli"] = {
                                "source": None, "reason": "custom_executable", "remedy": "update_override",
                                "setup_url": SETUP_URLS[entry["provider"]],
                            }
                            if mode in ("valid", "gui", "gui_malformed", "gui_unsolicited"):
                                entry["operation_facts_v1"]["gui_sign_in"] = {
                                    "reason": "unsupported_provider" if entry["provider"] == "codex"
                                    else ([] if mode == "gui_malformed" else None),
                                }
                    install_sidecar(fake_core(), binary, {"stdin": "on_demand", "steps": [
                        {"emit": {"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": features}},
                        {"read_stdin": {"lines": 1}},
                        {"emit": {"type": "finished", "providers": providers}},
                    ]}, observed)
                    with patch.object(_client, "CoreTransport",
                                      side_effect=lambda _, operation, sink: self.scoped_transport(binary, operation, sink)):
                        codex, claude = await Client().list_providers(operation="auth", include_models=True)
                    received = b"".join(bytes.fromhex(row["hex"])
                                        for row in read_observations(directory / observed) if row["event"] == "read")
                    if lacking:
                        self.assertEqual(received, b"", "an older core was sent something")
                        self.assertEqual((codex.error.code, claude.error.code), ("core_error", "core_error"))
                        continue
                    request = json.loads(received)
                    self.assertNotIn("include_models", request)
                    self.assertEqual(request.get("operation_facts_v1"),
                                     True if "operation_facts_v1" in features else None)
                    # A core that does not list it never gets the Windows opt-in.
                    self.assertEqual(request.get("windows_install"),
                                     True if "windows_install" in features else None)
                    if mode in ("valid", "gui"):
                        codex, claude = on_real_core(codex), on_real_core(claude)
                        self.assertTrue(codex.feature_status(operation="auth")[0].available)
                        self.assertEqual(codex._inventory.facts["operation_facts_v1"]["auth"],
                                         {"reason": None, "minimum_version": "0.178.0"})
                        gui = next(check for check in claude.feature_status(operation="auth")
                                   if check.name == "gui_sign_in")
                        self.assertEqual((gui.available, gui.reason), (True, None))
                    elif mode in ("malformed", "gui_malformed") and claude._inventory is not None:
                        # The listing keeps the facts; the core refuses them where it reads them.
                        claude = on_real_core(claude)
                        self.assertEqual({code for _, _, code in rows(claude, "auth")}, {"core_error"})
                    else:
                        self.assertEqual((codex.error.code, claude.error.code), ("core_error", "core_error"))

    async def test_overlapping_inventories_keep_their_own_hello_after_settlement(self):
        await self.overlapping_inventories()

    async def test_failed_inventory_still_closes_every_started_transport(self):
        with self.assertRaisesRegex(RuntimeError, 'injected inventory failure'):
            await self.overlapping_inventories(fail=True)

    async def overlapping_inventories(self, *, fail=False):
        """Exercise concurrent inventories and their cleanup on an injected failure."""
        # Exercise the actual transport frame reader with two scripted core processes.
        import os
        from agent_subprocess import _client
        from _binaries import fake_core
        from _scenarios import install_sidecar
        async with self.case_directory() as directory:
            binaries = []
            for i, bits in enumerate((CURRENT, tuple(x for x in CURRENT if x != 'reports'), CURRENT)):
                root = Path(directory, str(i))
                root.mkdir()
                binary = root / ('fake-core.exe' if os.name == 'nt' else 'fake-core')
                raw = info('codex', executable='/synthetic/cli', version='codex-cli 0.177.4', compatible=True)
                raw['feature_checks'] = {'run': entry()._inventory.facts['feature_checks']['run']}
                if i == 2:
                    raw.pop('feature_checks')
                steps = [
                    {'emit': {'type': 'hello', 'protocol': 1, 'core_version': '0.6.0', 'features': bits}},
                    {'read_stdin': {'lines': 1}}, {'sleep_ms': 100 if i == 0 else 10},
                    {'emit': {'type': 'finished', 'providers': [raw, info('claude')]}},
                ]
                install_sidecar(fake_core(), binary, {'stdin': 'on_demand', 'steps': steps}, 'observed.jsonl')
                binaries.append(binary)
            transports = []

            async def assert_closed():
                self.assertEqual(len(transports), 3)
                self.assertTrue(directory.is_dir(), 'removed before closure check')
                self.assertTrue(all(owner._cleaned.done() for owner in transports))

            # Registered first, so this assertion runs after every closed callback.
            self.addAsyncCleanup(assert_closed)

            def transport(_, operation, sink):
                value = self.scoped_transport(binaries[len(transports)], operation, sink)
                transports.append(value)
                if fail and len(transports) == 1:
                    async def failed_result():
                        raise RuntimeError('injected inventory failure')
                    value.result = failed_result
                return value

            with patch.object(_client, 'CoreTransport', transport):
                tasks = [asyncio.create_task(Client().list_providers(operation='run')) for _ in range(3)]
                try:
                    a, b, old = await asyncio.gather(*tasks)
                finally:
                    # Observe sibling results even when gather propagates a failure.
                    await asyncio.gather(*tasks, return_exceptions=True)
            for owner in transports:
                await owner.closed()
            # The core without a required feature is an older one: its entries keep the failure only.
            self.assertEqual((b[0]._inventory.failure, b[0]._inventory.origin), (b[0].error, None))
            hellos = [info._inventory.origin.features for info in (a[0], old[0])]
            a, b, old = ([on_real_core(info) for info in pair] for pair in (a, b, old))
            self.assertEqual(hellos, [CURRENT, CURRENT])
            self.assertTrue(statuses(a[0])['reports'].available, (a[0], statuses(a[0])['reports']))
            self.assertEqual(statuses(b[0])['reports'].code, 'core_error')
            self.assertTrue(statuses(a[0])['reports'].available, (a[0], statuses(a[0])['reports']))
            self.assertEqual(a[1]._inventory.origin.features, CURRENT)
            self.assertIn('Upgrade the SDK and bundled core together.', statuses(old[0])['text'].message)
            self.assertNotIn('Call list_providers', statuses(old[0])['text'].message)

    async def test_default_inventory_keeps_surfaces_unprobed(self):
        from _binaries import real_core
        from _scenarios import install_fake, codex_scenario, workspace_directory, launches
        real_core()
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            client = Client(executables={
                'codex': install_fake(root, 'codex', codex_scenario()),
                'claude': install_fake(root, 'claude', {'version': '2.1.350 (Claude Code)'}),
            })
            codex, _ = await client.list_providers()
            before = launches(root, 'codex')
            for operation in ('run', 'interactive'):
                status = {x.name: x for x in codex.feature_status(operation=operation)}['text']
                self.assertFalse(status.available)
                self.assertIn('surface was not probed', status.message)
                self.assertIn(f'list_providers(operation="{operation}")', status.message)
            self.assertEqual(launches(root, 'codex'), before)
            self.assertEqual([x['kind'] for x in before], ['help', 'help', 'account', 'version'])

    async def test_real_inventory_decodes_candidate_facts_without_inference(self):
        from _binaries import real_core
        from _scenarios import install_fake, codex_scenario, workspace_directory, launches
        real_core()
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            client = Client(executables={
                'codex': install_fake(root, 'codex', codex_scenario()),
                'claude': install_fake(root, 'claude', {'version': '2.1.350 (Claude Code)'}),
            })
            codex, claude = await client.list_providers(operation='run')
            self.assertTrue(statuses(codex)['reports'].available, codex.error)
            self.assertEqual(len(codex.feature_status()), 3)
            self.assertNotIn('reports', codex.features)
            self.assertTrue(all(not x.available for x in statuses(codex, permissions='user_cli').values()))
            for provider in ('codex', 'claude'):
                self.assertNotIn('run', {x['kind'] for x in launches(root, provider)})

    async def test_codex_search_is_unavailable_in_discovery(self):
        from _binaries import real_core
        from _scenarios import codex_scenario, install_fake, launches

        real_core()
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            client = Client(executables={
                "codex": install_fake(root, "codex", codex_scenario()),
                "claude": install_fake(root, "claude", {}),
            })
            codex, _ = await client.list_providers(operation="run")
            self.assertTrue(statuses(codex)["text"].available)
            routes = codex._inventory.facts["feature_checks"]["run"]["route_checks"]
            self.assertFalse(any(key.endswith("/web_search") for key in routes))
            for permissions in ("prompt_only", "workspace_read"):
                with self.subTest(permissions=permissions):
                    search = statuses(codex, permissions=permissions)["web_search"]
                    self.assertFalse(search.available)
                    self.assertEqual(search.code, "unsupported_setting")
                    self.assertEqual(search.reason, "unverified")
                    self.assertIn("Restricted Codex runs offer no web search", search.message)
            self.assertNotIn("run", {call["kind"] for call in launches(root, "codex")})

    async def test_missing_workspace_switch_is_unavailable(self):
        await self.missing_switch('--allowedTools')

    async def test_missing_ephemeral_switch_is_unavailable(self):
        await self.missing_switch('--no-session-persistence')

    async def missing_switch(self, switch):
        import sys
        from _binaries import real_core
        from _scenarios import install_fake, codex_scenario, workspace_directory
        real_core()
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            client = Client(executables={
                'codex': install_fake(root, 'codex', codex_scenario()),
                'claude': install_fake(root, 'claude', {'version': '2.1.350 (Claude Code)', 'help': {'omit': [switch]}}),
            })
            _, claude = await client.list_providers(operation='run' if switch == '--allowedTools' else 'interactive')
            if switch == '--allowedTools':
                if sys.platform != 'darwin':
                    return
                status = statuses(claude, permissions='workspace_read')['text']
            else:
                status = {x.name: x for x in claude.feature_status(operation='interactive', session='ephemeral')}['text']
                persistent = {x.name: x for x in claude.feature_status(operation='interactive', session='persistent')}['text']
                self.assertTrue(persistent.available, persistent)
            self.assertFalse(status.available)
            self.assertEqual(status.code, 'unsupported_setting')
            self.assertIn(switch + ' on claude', status.message)

    async def test_extra_probe_failures_keep_base_inventory_decodable(self):
        import os
        from _binaries import fake_cli, real_core
        from _scenarios import codex_scenario, install_sidecar, install_fake, workspace_directory
        real_core()
        for failure in ('slow_help', 'timeout', 'cli_missing'):
            if failure == 'cli_missing' and os.name == 'nt':
                continue  # Running executables cannot be removed on Windows.
            async with self.case_directory() as directory:
                root = Path(directory).resolve()
                binary = root / ('codex.exe' if os.name == 'nt' else 'codex')
                scenario = codex_scenario()
                if failure != 'cli_missing':
                    # Slow is above the 750 ms reserved for clean-up, and far enough
                    # below the deadline for a loaded computer.
                    scenario['help'] = {'nested_before': [{'sleep_ms': 1000 if failure == 'slow_help' else 60000}]}
                else:
                    scenario['account']['before'] = [{'remove_executable': True}]
                install_sidecar(fake_cli(), binary, scenario, 'codex.observations.jsonl')
                client = Client(executables={'codex': binary, 'claude': install_fake(root, 'claude', {})})
                codex, _ = await client.list_providers(operation='run', deadline_seconds=6)
                self.assertTrue(codex.compatible)
                self.assertEqual(codex.auth_status, 'signed_in')
                self.assertIsNone(codex.error)
                check = statuses(codex)['text']
                if failure == 'slow_help':
                    self.assertTrue(check.available, check)
                    continue
                self.assertFalse(check.available)
                self.assertEqual(check.code, failure)
                self.assertNotIn('invalid feature checks', check.message)

    async def test_base_account_failure_is_unchanged_by_operation_opt_in(self):
        from _binaries import real_core
        from _scenarios import codex_scenario, install_fake, workspace_directory
        real_core()
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            scenario = codex_scenario()
            scenario['account']['result'] = {'account': None, 'requiresOpenaiAuth': True}
            client = Client(executables={'codex': install_fake(root, 'codex', scenario),
                                         'claude': install_fake(root, 'claude', {})})
            plain, _ = await client.list_providers()
            explicit, _ = await client.list_providers(operation='run')
            self.assertEqual(explicit, plain)
            self.assertEqual(explicit.auth_status, 'signed_out')
            self.assertEqual(explicit.error.code, 'auth_required')
