"""Exercise the update results and the official layouts through the public SDK."""

import json
import os
from contextlib import contextmanager
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipIf
from unittest.mock import patch

from _binaries import needs_debug_core, real_core
from _repository import REPOSITORY
from _scenarios import ScopedCoreTestMixin, workspace_directory
from _update_fixture import VERSIONS, FakeInstall, official_directory
from agent_subprocess import Client
from agent_subprocess._update import UpdateOperation
from agent_subprocess._wire import MissingCoreFeature, WireError

_PROVIDERS = ("codex", "claude")


def _operation(action):
    operation = UpdateOperation("codex", action, 30, False, operation_id="r1")
    operation.accept(json.dumps({
        "type": "hello", "protocol": 1, "core_version": "0.15.1", "features": ["cli_update"],
    }).encode())
    return operation


def _finished(row):
    return json.dumps({"type": "finished", "cli_update": {
        "operation_id": "r1", "provider": "codex", **row,
    }}).encode()


def _frames(name):
    return json.loads((REPOSITORY / "protocol/conformance" / name).read_text("utf-8"))


class UpdateFrameTest(IsolatedAsyncioTestCase):
    def test_every_case_of_the_result_tables_is_accepted(self):
        for row in _frames("update-valid-frames.json"):
            with self.subTest(row=row):
                result = _operation(row["action"]).accept(_finished(row)).result
                self.assertEqual(result.outcome, row["outcome"])

    def test_every_other_combination_is_rejected(self):
        for row in _frames("update-invalid-frames.json"):
            for action in [row["action"]] if "action" in row else ["check", "update"]:
                with self.subTest(row=row, action=action), self.assertRaises(WireError):
                    _operation(action).accept(_finished(row))

    def test_an_answer_for_the_other_action_is_rejected(self):
        for row in _frames("update-valid-frames.json"):
            other = "update" if row["action"] == "check" else "check"
            with self.subTest(row=row), self.assertRaises(WireError):
                _operation(other).accept(_finished(row))

    def test_old_core_is_refused_before_a_request(self):
        hello = {"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": ["install_cli"]}
        with self.assertRaises(MissingCoreFeature) as refused:
            UpdateOperation("codex", "check", 30, False).accept(json.dumps(hello).encode())
        self.assertEqual(refused.exception.code, "unsupported_setting")


@needs_debug_core
class UpdateLayoutTest(ScopedCoreTestMixin, IsolatedAsyncioTestCase):
    """Selection, layouts and the update itself, on every host, without a release server."""

    async def asyncSetUp(self):
        await super().asyncSetUp()
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home = self.root / "home"
        for directory in (self.home / ".codex", self.home / ".claude"):
            directory.mkdir(parents=True)
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
            "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS": str(self.root / "system"),
            "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS": str(self.root / "Applications"),
            # No release server: a version request of an official install fails.
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT": "9",
            "HOME": str(self.home),
            "USERPROFILE": str(self.home),
            "PATH": "",
            "CODEX_HOME": str(self.home / ".codex"),
            "CLAUDE_CONFIG_DIR": str(self.home / ".claude"),
        }))
        self.client = Client()

    @contextmanager
    def on_path(self, *directories):
        with patch.dict(os.environ, {"PATH": os.pathsep.join(map(str, directories))}):
            yield

    def official(self, provider, version="1.0.0", steps=()):
        return FakeInstall(official_directory(self.home, provider), provider, version, steps)

    async def test_official_layout_is_selected_and_a_check_never_updates(self):
        # The fakes are older than any minimum and have no account: neither matters here.
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                with self.on_path(cli.directory):
                    check = await self.client.check_cli_update(provider)
                self.assertEqual(check.installed.executable, cli.binary)
                self.assertEqual(check.installed.version, VERSIONS[provider].format("1.0.0"))
                # The official layout asks the release host, which is down here.
                self.assertEqual(check.error.code, "update_check_failed")
                self.assertEqual({call["argv"][0] for call in cli.calls()}, {"--version"})

    async def test_other_layout_wins_over_a_shadowed_official_install(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                broken = FakeInstall(self.root / f"{provider}-broken", provider, None)
                other = FakeInstall(self.root / f"{provider}-other", provider, "0.1.0")
                official = self.official(provider)
                with self.on_path(broken.directory, other.directory, official.directory):
                    check = await self.client.check_cli_update(provider)
                    update = await self.client.update_cli(provider)
                self.assertEqual((check.outcome, check.reason), ("checked", "package_managed_installation"))
                self.assertEqual(check.installed.executable, other.binary)
                self.assertEqual((check.remedy, check.available_version), ("manual_install", None))
                self.assertEqual(update.error.code, "installer_unavailable")
                self.assertEqual(update.error.reason, "package_managed_installation")
                self.assertEqual((update.remedy, update.setup_url), (check.remedy, check.setup_url))
                self.assertIsNone(update.before)
                for cli in (other, official):
                    self.assertLessEqual({call["argv"][0] for call in cli.calls()}, {"--version"})

    async def test_custom_executable_and_missing_cli(self):
        client = Client(executables={name: self.root / name for name in _PROVIDERS})
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                for reply in (await client.check_cli_update(provider), await client.update_cli(provider)):
                    self.assertEqual(reply.error.reason, "custom_executable")
                    self.assertEqual(reply.remedy, "update_override")
                for reply in (await self.client.check_cli_update(provider),
                              await self.client.update_cli(provider)):
                    self.assertEqual(reply.error.code, "cli_missing")

    async def test_update_reports_updated_and_unchanged(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", cli.stage("1.1.0"))
                with self.on_path(cli.directory):
                    updated = await self.client.update_cli(provider)
                    unchanged = await self.client.update_cli(provider)
                self.assertEqual(updated.outcome, "updated", updated)
                self.assertEqual(updated.before.version, VERSIONS[provider].format("1.0.0"))
                self.assertEqual(updated.after.version, VERSIONS[provider].format("1.1.0"))
                self.assertEqual(updated.after.executable, cli.binary)
                self.assertEqual(unchanged.outcome, "unchanged", unchanged)
                calls = cli.calls()
                updates = [call for call in calls if call["argv"] == ["update"]]
                self.assertEqual(len(updates), 2)
                codex = "1" if provider == "codex" else None
                for call in calls:
                    update = call in updates
                    self.assertEqual(call["env"]["CODEX_NON_INTERACTIVE"], codex if update else None)
                    self.assertEqual(call["env"]["CODEX_EXEC_SERVER_URL"] is not None,
                                     update and provider == "codex")

    async def test_failed_and_broken_updates_keep_the_old_version(self):
        for provider in _PROVIDERS:
            for name, code, steps in (
                ("nonzero exit", "installer_execution_failed", lambda cli: {"exit": 1}),
                ("unreadable version", "installer_verification_failed", lambda cli: cli.stage(None)),
                ("launcher gone", "installer_verification_failed",
                 lambda cli: {"rename": [cli.binary.name, "old"]}),
            ):
                with self.subTest(provider=provider, case=name):
                    cli = self.official(provider)
                    cli.script("1.0.0", steps(cli))
                    with self.on_path(cli.directory):
                        result = await self.client.update_cli(provider)
                    self.assertEqual(result.error.code, code, result)
                    self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                    self.assertIsNone(result.after)

    @skipIf(os.name == "nt", "symbolic links need a privilege on Windows")
    async def test_a_launcher_that_leaves_the_root_and_a_second_copy_are_detected(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider, case="other root"):
                outside = FakeInstall(self.root / f"{provider}-outside", provider, "2.0.0")
                cli = self.official(provider)
                (cli.directory / "link").symlink_to(outside.binary)
                cli.script("1.0.0", {"rename": ["link", cli.binary.name]})
                with self.on_path(cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual(result.error.code, "installer_verification_failed", result)
                cli.binary.unlink()
            with self.subTest(provider=provider, case="selection mismatch"):
                cli = self.official(provider)
                spare = FakeInstall(cli.directory / "spare", provider, "2.0.0")
                spare.binary.rename(cli.directory / "spare-binary")
                spare.sidecar.rename(cli.directory / "other.scenario.json")
                # The first PATH entry dangles until the update puts a file there.
                early = self.root / f"{provider}-early"
                early.mkdir()
                (early / cli.binary.name).symlink_to(cli.directory / "other")
                cli.script("1.0.0", {"rename": ["spare-binary", "other"]})
                with self.on_path(early, cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual(result.error.code, "installer_selection_mismatch", result)
                self.assertEqual(result.remedy, "use_verified_executable")
                self.assertEqual(result.after.executable, cli.binary)
                self.assertEqual(result.selected.executable, cli.directory / "other")
