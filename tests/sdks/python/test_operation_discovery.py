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
from agent_subprocess._wire import _provider_info, WireError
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
    listed = _provider_info(raw, provider)
    object.__setattr__(listed, '_inventory', dataclasses.replace(
        listed._inventory, origin=_Origin(real_core(), 'synthetic', tuple(bits), sys.platform)))
    result = object.__new__(Listed)
    for member in dataclasses.fields(ProviderInfo):
        object.__setattr__(result, member.name, getattr(listed, member.name))
    return result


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
        self.assertEqual(statuses(a)['answer_deltas'].code, 'unsupported_setting')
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
        facts = dict(a._feature_checks)
        chat = dict(facts['interactive'])
        chat['ephemeral_error'] = ('unsupported_setting', 'Codex ephemeral interactive session requires Codex CLI 0.177.4 or newer. Detected 0.177.3. Upgrade the CLI or select a compatible installation with Client(executables=...).')
        object.__setattr__(a, '_feature_checks', (('interactive', tuple(chat.items())),))
        status = {x.name: x for x in a.feature_status(operation='interactive', session='ephemeral')}['text']
        self.assertEqual(status.code, 'unsupported_setting')
        self.assertEqual(status.minimum_version, '0.177.4')
        self.assertIn('Detected 0.177.3.', status.message)
        run = dict(facts['run'])
        run.update(version='codex-cli 0.177.5', capabilities=dict(run['capabilities']), route_checks=dict(run['route_checks']),
                   evidence=list(map(list, run['evidence'])), deferred=list(run['deferred']))
        raw = info('codex', version='codex-cli 0.177.4', compatible=True, feature_checks={'run': run})
        with self.assertRaises(WireError):
            _provider_info(raw, 'codex')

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
        with self.assertRaises(WireError):
            _provider_info(raw, 'codex')
        raw = info('codex', feature_checks={'future': {'anything': 1}})
        self.assertEqual(_provider_info(raw, 'codex')._feature_checks, ())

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
                                     'web_search', 'web_fetch', 'image_generation',
                                     'sub_agents', 'codex_browser_use', 'codex_computer_use',
                                     'codex_memories', 'codex_view_image'))
        self.assertEqual({name for name, value in run.items() if value.available},
                         {'text', 'reports', 'persistent', 'resume', 'timeout'} |
                         ({'workspace_read'} if sys.platform == 'darwin' else set()))
        chat = a.feature_status(operation='interactive', session='ephemeral')
        self.assertEqual(tuple(x.name for x in chat), (*expected_names[:-1], "turn_usage", "max_turns"))
        self.assertEqual({x.name for x in chat if x.available},
                         set(expected_names) - {'workspace_read', 'output_schema', 'reports',
                                                'answer_deltas', 'auto_approve', 'auto_deny', 'set_mode', 'set_title',
                                                'run_usage', 'live_usage', 'max_turns'})

        facts = dict(a._feature_checks)
        interactive = dict(facts["interactive"])
        interactive["evidence"] += ("turn_usage/user_cli/persistent/ask",)
        object.__setattr__(a, "_feature_checks", (("interactive", tuple(interactive.items())),))
        for retention in ("persistent", "ephemeral"):
            status = next(item for item in a.feature_status(operation="interactive", session=retention)
                          if item.name == "turn_usage")
            self.assertEqual((status.available, status.live_verified), (retention == "persistent",) * 2)

    def test_named_app_servers_require_the_app_tools_profile(self):
        for operation in ("run", "interactive"):
            options = entry("claude").feature_status(
                operation=operation, selected=("app_tools_multi_server",), session="ephemeral",
            )
            named = next(feature for feature in options if feature.name == "app_tools_multi_server")
            self.assertEqual((named.available, named.reason), (False, "unsupported_route"))

    def test_admission_discovery_separates_policy_from_live_evidence(self):
        from agent_subprocess import _run_rules

        candidate = entry(bits=(*BITS, "usage_headroom", "image_input"))
        facts = dict(candidate._feature_checks)
        run = dict(facts["run"])
        run["route_checks"] = (*run["route_checks"], ("prompt_only/ephemeral/usage_headroom", None))
        facts["run"] = tuple(run.items())
        object.__setattr__(candidate, "_feature_checks", tuple(facts.items()))
        def usage(*windows):
            rows = tuple(("usage_headroom", "codex", _run_rules.host_os(), "prompt_only", "ephemeral", window, floor)
                         for window, floor in zip(("session", "weekly"), windows))
            with patch.object(_run_rules._tables, "ADMISSION_ROUTES", rows):
                return statuses(candidate)["usage_headroom"]

        closed = usage(None, None)
        self.assertEqual((closed.available, closed.live_verified, closed.code), (False, False, "limit_unsupported"))
        newer = usage(None, (999, 0, 0))
        self.assertEqual((newer.available, newer.minimum_version), (False, "999.0.0"))
        weekly = usage(None, (0, 1, 0))
        self.assertEqual((weekly.available, weekly.live_verified, weekly.message),
                         (True, True, "Only the weekly window is live-verified."))
        self.assertIn("account", weekly.deferred_checks)
        self.assertIsNone(usage((0, 1, 0), (0, 1, 0)).message)
        self.assertEqual(statuses(candidate)["image_input"].code, "unsupported_input")
        self.assertFalse(statuses(candidate, selected=("image_input",))["usage_headroom"].available)
        self.assertEqual(statuses(candidate, permissions="user_cli")["usage_headroom"].code, "limit_unsupported")

    def test_codex_images_need_a_row_and_a_new_enough_version(self):
        from agent_subprocess import _run_rules

        candidate = entry(bits=(*BITS, "image_input"))
        facts = dict(candidate._feature_checks)
        run = dict(facts["run"])

        def images(floor, problem=None):
            run["route_checks"] = (("prompt_only/ephemeral/image_input", problem),)
            facts["run"] = tuple(run.items())
            object.__setattr__(candidate, "_feature_checks", tuple(facts.items()))
            row = ("image_input", "codex", _run_rules.host_os(), "prompt_only", "ephemeral", "", floor)
            with patch.object(_run_rules._tables, "ADMISSION_ROUTES", (row,)):
                return statuses(candidate)["image_input"]

        verified = images((0, 1, 0))
        self.assertEqual((verified.available, verified.live_verified, verified.minimum_version), (True, True, "0.1.0"))
        self.assertEqual(verified.deferred_checks,
                         ("account", "model", "image_validation", "held_acceptance", "cleanup"))
        older = images((999, 0, 0))
        self.assertEqual((older.available, older.code, older.message, older.minimum_version),
                         (False, "unsupported_input", "Image input requires Codex CLI 999.0.0 or newer.", "999.0.0"))
        refused = "Image input has no live-qualified route for this request."
        for closed in (images(None), images((0, 1, 0), refused)):
            self.assertEqual((closed.available, closed.code, closed.message, closed.minimum_version),
                             (False, "unsupported_input", refused, None))

    def test_windows_combined_route_requires_trigger_delivery_proof(self):
        from agent_subprocess import _run_rules

        candidate = entry('claude', bits=(*BITS, 'usage_headroom', 'image_input'))
        facts = dict(candidate._feature_checks)
        run = dict(facts['run'])
        names = ('usage_headroom', 'image_input')
        run['route_checks'] = (*run['route_checks'], *(
            (f'prompt_only/ephemeral/{name}', None) for name in names
        ))
        facts['run'] = tuple(run.items())
        object.__setattr__(candidate, '_feature_checks', tuple(facts.items()))
        rows = tuple((name, 'claude', 'win32', 'prompt_only', 'ephemeral', window, (0, 100, 0))
                     for name, window in [('usage_headroom', 'session'), ('usage_headroom', 'weekly'),
                                          ('image_input', ''), ('usage_headroom_with_images', '')])
        with patch.object(_run_rules, 'host_os', return_value='win32'), patch.object(_run_rules._tables, 'ADMISSION_ROUTES', rows):
            self.assertTrue(statuses(candidate)['image_input'].available)
            combined = statuses(candidate, selected=('usage_headroom',))['image_input']
        self.assertFalse(combined.available)
        self.assertEqual(combined.code, 'unsupported_input')

    def test_previous_provider_pickle_layout_restores_auth_inventory(self):
        previous_state = [
            "claude", None, None, False, "unknown", None, (), "not_requested", None, (),
            ("auth",), (("auth", (("auth_status", "Unavailable"),)),), "auth",
        ]
        restored = ProviderInfo.__new__(ProviderInfo)
        restored.__setstate__(previous_state)
        self.assertEqual(restored._requested_operation, "auth")
        self.assertIsNone(restored._auth_detection)
        self.assertEqual(restored.feature_status(operation="auth")[0].message, "Unavailable")

    def test_auth_detection_rejects_contradictory_evidence(self):
        for code, version in (("cli_missing", "codex-cli 0.177.9"),
                              ("unsupported_setting", "codex-cli 0.179.0"),
                              ("unsupported_setting", "0.177.9 (Claude Code)"),
                              ("unsupported_setting", "codex-cli 0.177.9-rc.1")):
            with self.subTest(code=code, version=version), self.assertRaises(WireError):
                _provider_info(info("codex", executable="/test/codex", version=version,
                                    error={"code": code, "message": "Unavailable"},
                                    operation_facts_v1={"auth": {
                                        "reason": "cli_too_old", "minimum_version": "0.178.0",
                                    }}), "codex")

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
                if valid:
                    self.assertEqual(_provider_info(raw, "codex").error.code, "cli_too_old")
                else:
                    with self.assertRaises(WireError):
                        _provider_info(raw, "codex")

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
        from agent_subprocess import _wire
        raw = info('codex', feature_checks={'future': {}})
        finished = {'type': 'finished', 'providers': [raw, info('claude')]}
        hello = json.dumps({'type': 'hello', 'protocol': 1, 'core_version': '0.6.0', 'features': CURRENT},
                           separators=(',', ':')).encode()
        fields = {k: v for k, v in _wire._PROVIDER_INFO.items() if k != 'feature_checks'}
        with patch.dict(_wire._PROVIDER_INFO, fields, clear=True):
            stream = _wire.InboundFrames()
            stream.accept(hello)
            result = stream.accept(json.dumps(finished).encode())
            self.assertEqual(result.result[0]._feature_checks, ())
        stream = _wire.InboundFrames()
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
                    providers = [info(provider, compatible=True, feature_checks={"auth": auth})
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
                        self.assertTrue(codex.feature_status(operation="auth")[0].available)
                        self.assertEqual(codex._auth_detection, (None, "0.178.0"))
                        gui = next(check for check in claude.feature_status(operation="auth")
                                   if check.name == "gui_sign_in")
                        self.assertEqual((gui.available, gui.reason), (True, None))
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
                facts = dict(entry()._feature_checks)
                run = dict(facts['run'])
                run.update(capabilities=dict(run['capabilities']), route_checks=dict(run['route_checks']), evidence=list(map(list, run['evidence'])), deferred=list(run['deferred']))
                raw['feature_checks'] = {'run': run}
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
            self.assertTrue(statuses(a[0])['reports'].available, (a[0], statuses(a[0])['reports']))
            self.assertEqual(statuses(b[0])['reports'].code, 'core_error')
            self.assertTrue(statuses(a[0])['reports'].available, (a[0], statuses(a[0])['reports']))
            self.assertEqual(a[1]._hello_features, CURRENT)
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
            routes = dict(dict(codex._feature_checks)["run"])["route_checks"]
            self.assertFalse(any(key.endswith("/web_search") for key, _ in routes))
            for permissions in ("prompt_only", "workspace_read"):
                with self.subTest(permissions=permissions):
                    search = statuses(codex, permissions=permissions)["web_search"]
                    self.assertFalse(search.available)
                    self.assertEqual(search.code, "unsupported_setting")
                    self.assertEqual(search.reason, "unverified")
                    self.assertIn("verify that the local exec tool is absent", search.message)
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
                    scenario['help'] = {'nested_before': [{'sleep_ms': 2500 if failure == 'slow_help' else 60000}]}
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
