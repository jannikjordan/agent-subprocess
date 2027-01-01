"""Exercise the update results, layouts, sources and stages through the public SDK."""

import asyncio
import contextlib
import json
import os
import plistlib
import sys
import threading
from contextlib import contextmanager
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipIf, skipUnless
from unittest.mock import patch

from _binaries import needs_debug_core
from _process_fixture import ProcessHandle
from _repository import REPOSITORY, CURRENT, OLDER_CORE
from _scenarios import wait_for_path, wait_until
from test_local_only_runs import INITIALIZE, answered, asked, settings
from _update_fixture import VERSIONS, FakeInstall, official_directory
from agent_subprocess import Client, VersionCheck
from agent_subprocess._update import UpdateOperation
from agent_subprocess._codec.errors import MissingCoreFeature, WireError

from test_install_unix import InstallerFixture, installer_host

_PROVIDERS = ("codex", "claude")
_SOURCES = {
    "codex": ("releases.openai.com", "/codex/channels/latest"),
    "claude": ("downloads.claude.ai", "/claude-code-releases/latest"),
}
_SECRET = b"synthetic-response-text"
# Rows that only the core can rule out, which its own tests prove it never builds.
_CORE_ONLY = frozenset({4, 5, 7, 8, 9, 10, 11, 12, 17, 18, 19, 20, 21, 22, 25, 26, 27, 28, 30})


_CODEX_RELEASE = "/codex/channels/latest"


def _latest(provider, version):
    body = f'{{"tag_name":"rust-v{version}"}}' if provider == "codex" else version
    return 200, body.encode(), {}


def _operation(action):
    operation = UpdateOperation("codex", action, 30, False, operation_id="r1")
    operation.accept(json.dumps({
        "type": "hello", "protocol": 1, "core_version": "0.15.1", "features": CURRENT,
    }).encode())
    return operation


def _finished(row):
    return json.dumps({"type": "finished", "cli_update": {
        "operation_id": "r1", "provider": "codex", **row,
    }}).encode()


def _frames(name):
    """The shared rows, with executable paths that are absolute on this host."""
    text = (REPOSITORY / "tests/conformance" / name).read_text("utf-8")
    return json.loads(text.replace("/opt/codex", Path(os.path.abspath("/opt/codex")).as_posix()))


class UpdateFrameTest(IsolatedAsyncioTestCase):
    def test_every_case_of_the_result_tables_is_accepted(self):
        for row in _frames("update-valid-frames.json"):
            with self.subTest(row=row):
                result = _operation(row.get("action", "update")).accept(_finished(row)).result
                self.assertEqual(result.outcome, row["outcome"])

    def test_every_contradiction_the_sdk_can_see_is_rejected(self):
        for index, row in enumerate(_frames("update-invalid-frames.json")):
            for action in [row["action"]] if "action" in row else ["check", "update"]:
                with self.subTest(row=row, action=action):
                    if index in _CORE_ONLY:
                        _operation(action).accept(_finished(row))
                    else:
                        with self.assertRaises(WireError):
                            _operation(action).accept(_finished(row))

    def test_a_success_without_the_asked_check_is_rejected(self):
        # The protocol still has it, for a caller that asks for no check.
        row = next(row for row in _frames("update-valid-frames.json") if "after" in row)
        _operation("update").accept(_finished(row))
        with self.assertRaises(WireError):
            _operation("update").accept(_finished({name: value for name, value in row.items() if name != "check"}))

    def test_a_check_of_an_error_result_is_validated_too(self):
        row = next(row for row in _frames("update-valid-frames.json")
                   if row["outcome"] == "error" and "after" in row)
        _operation("update").accept(_finished({**row, "check": {"status": "ok"}}))
        for check in ({"status": "unfit"}, {"status": "unproven", "code": "timeout"}):
            with self.subTest(check=check), self.assertRaises(WireError):
                _operation("update").accept(_finished({**row, "check": check}))

    def test_an_answer_for_the_other_action_is_rejected(self):
        for row in _frames("update-valid-frames.json"):
            if "action" not in row:
                continue
            other = "update" if row["action"] == "check" else "check"
            with self.subTest(row=row), self.assertRaises(WireError):
                _operation(other).accept(_finished(row))

    def test_old_core_is_refused_before_a_request(self):
        hello = {"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": ["install_cli"]}
        with self.assertRaises(MissingCoreFeature) as refused:
            UpdateOperation("codex", "check", 30, False).accept(json.dumps(hello).encode())
        self.assertEqual((refused.exception.code, refused.exception.message), ("core_error", OLDER_CORE))


class UpdateHostFixture(InstallerFixture):
    """Fake installs in the private account of the loopback fixture."""

    @contextmanager
    def on_path(self, *directories):
        with patch.dict(os.environ, {"PATH": os.pathsep.join(map(str, directories))}):
            yield

    def official(self, provider, version="1.0.0", steps=()):
        return FakeInstall(official_directory(self.home, provider), provider, version, steps)

    gates = 0

    @contextmanager
    def held(self, stage):
        """Hold the core where `stage` starts, until the block ends."""
        self.gates += 1
        gate = self.root / f"gate-{self.gates}"
        gate.mkdir()
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"{stage}:{gate}"}):
            try:
                yield gate
            finally:
                (gate / "resume").touch()

    async def reach(self, gate):
        self.assertTrue(await wait_for_path(gate / "exited", 20))

    async def paused_child(self, cli, update):
        """The child of the paused `update`. An update that ends first says why."""
        paused = cli.directory / "paused"
        await wait_until(lambda: paused.exists() or update.done(), 20)
        self.assertTrue(paused.exists(), update.done() and update.result())
        child = ProcessHandle(int((cli.directory / "child").read_text()))
        self.addCleanup(child.close)
        self.assertFalse(child.exited())
        return child


@needs_debug_core
class UpdateLayoutTest(UpdateHostFixture):
    """Selection, layouts and the update itself, on every host."""

    async def test_official_layout_is_selected_and_a_check_never_updates(self):
        # The fakes are older than any minimum and have no account: neither matters here.
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                with self.on_path(cli.directory):
                    check = await self.client.check_cli_update(provider)
                self.assertEqual(check.installed.executable, cli.binary)
                self.assertEqual(check.installed.version, VERSIONS[provider].format("1.0.0"))
                # The official layout asks the release host, which answers no version.
                self.assertEqual(check.error.code, "update_check_failed")
                self.assertEqual({call["argv"][0] for call in cli.calls()}, {"--version"})

    async def test_other_layout_wins_over_a_shadowed_official_install(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                broken = FakeInstall(self.root / f"{provider}-broken", provider, None)
                other = FakeInstall(self.root / f"{provider}-other", provider, "0.1.0")
                official = self.official(provider)
                with self.on_path(broken.directory, other.directory, official.directory):
                    self.requests.clear()
                    check = await self.client.check_cli_update(provider)
                    update = await self.client.update_cli(provider)
                self.assertEqual(self.requests, [])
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
                self.assertEqual(updated.check, VersionCheck("ok"), updated)
                self.assertEqual(unchanged.outcome, "unchanged", unchanged)
                self.assertEqual(unchanged.check, VersionCheck("ok"), unchanged)
                calls = cli.calls()
                updates = [call for call in calls if call["argv"] == ["update"]]
                self.assertEqual(len(updates), 2)
                codex = "1" if provider == "codex" else None
                for call in calls:
                    update = call in updates
                    self.assertEqual(call["env"]["CODEX_NON_INTERACTIVE"], codex if update else None)
                    skip = "none" if update and provider == "codex" else None
                    self.assertEqual(call["env"]["CODEX_EXEC_SERVER_URL"], skip)

    async def test_failed_and_broken_updates_keep_the_old_version(self):
        for provider in _PROVIDERS:
            for name, code, steps in (
                ("nonzero exit", "installer_execution_failed", lambda cli: {"exit": 1}),
            ):
                with self.subTest(provider=provider, case=name):
                    cli = self.official(provider)
                    cli.script("1.0.0", steps(cli))
                    with self.on_path(cli.directory):
                        result = await self.client.update_cli(provider)
                    self.assertEqual(result.error.code, code, result)
                    self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                    self.assertIsNone(result.after)

    async def test_a_new_version_that_cannot_be_used_is_unfit(self):
        for provider in _PROVIDERS:
            option = {"codex": "--json", "claude": "--output-format"}[provider]
            # `unchanged` when the executable is the same file as before.
            for name, outcome, code, named, steps in (
                ("no version", "unchanged", "provider_error", False, lambda cli: cli.stage(None)),
                ("launcher gone", "updated", "cli_missing", False,
                 lambda cli: {"rename": [cli.binary.name, "old"]}),
                ("missing option", "updated", "unsupported_setting", True,
                 lambda cli: cli.stage("1.1.0", help={"omit": [option]})),
            ):
                with self.subTest(provider=provider, case=name):
                    cli = self.official(provider)
                    cli.script("1.0.0", steps(cli))
                    with self.on_path(cli.directory):
                        result = await self.client.update_cli(provider)
                    self.assertEqual((result.outcome, result.error), (outcome, None), result)
                    self.assertEqual((result.check.status, result.check.code), ("unfit", code), result)
                    self.assertTrue(result.check.message)
                    self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                    self.assertEqual(result.after is not None, named, result)

    async def test_a_replaced_executable_that_does_not_start_is_updated_and_unfit(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", *cli.stage_binary(None))
                with self.on_path(cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual((result.outcome, result.after), ("updated", None), result)
                self.assertEqual(result.check.status, "unfit", result)

    async def test_a_check_that_runs_out_of_time_is_unproven(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", cli.stage("1.1.0", help={"sleep_ms": 30000}))
                with self.on_path(cli.directory):
                    result = await asyncio.wait_for(
                        self.client.update_cli(provider, deadline_seconds=10), 30)
                # Without `check` this is the result of an update that worked.
                self.assertEqual((result.outcome, result.error), ("updated", None), result)
                self.assertEqual((result.check.status, result.check.code), ("unproven", "timeout"), result)
                self.assertEqual(result.after.version, VERSIONS[provider].format("1.1.0"))

    async def test_a_new_version_that_hangs_is_unproven(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", cli.stage({"hang": True}))
                with self.on_path(cli.directory):
                    result = await asyncio.wait_for(self.client.update_cli(provider), 60)
                self.assertEqual((result.outcome, result.error), ("unchanged", None), result)
                self.assertEqual((result.check.status, result.check.code), ("unproven", "timeout"), result)

    async def test_a_long_list_of_missing_options_stays_a_result(self):
        omitted = ["--output-format", "--input-format", "--settings", "--permission-mode", "--model"]
        cli = self.official("claude")
        cli.script("1.0.0", cli.stage("1.1.0", help={"omit": omitted}))
        with self.on_path(cli.directory):
            result = await self.client.update_cli("claude")
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        self.assertEqual((result.check.status, result.check.code), ("unfit", "unsupported_setting"), result)
        self.assertEqual(len(result.check.message), 256, result)

    @skipIf(os.name == "nt", "a file link needs a privilege on Windows")
    async def test_a_launcher_switched_during_the_last_hash_is_not_judged(self):
        releases = official_directory(self.home, "codex").parent.parent
        first = FakeInstall(releases / "first", "codex", "1.0.0")
        second = FakeInstall(releases / "second", "codex", "2.0.0")
        first.script("1.0.0", first.stage("1.1.0"))
        launchers = self.root / "bin"
        launchers.mkdir()
        link = launchers / first.binary.name
        link.symlink_to(first.binary)
        with self.on_path(launchers), self.held("update-rechecked") as gate:
            task = asyncio.create_task(self.client.update_cli("codex"))
            await self.reach(gate)
            link.unlink()
            link.symlink_to(second.binary)
            (gate / "resume").touch()
            result = await task
        self.assertEqual(result.error.code, "installer_verification_failed", result)

    async def test_help_that_cannot_be_read_is_unproven(self):
        # What a full disk or a missing permission looks like: the help probe fails.
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", cli.stage("1.1.0", help={"exit_code": 1}))
                with self.on_path(cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual((result.outcome, result.error), ("updated", None), result)
                self.assertEqual((result.check.status, result.check.code), ("unproven", "provider_error"), result)

    async def test_the_account_does_not_decide_about_a_version(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", cli.stage("1.1.0"))
                with self.on_path(cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual(result.check, VersionCheck("ok"), result)
                asked = [call["argv"] for call in cli.calls()]
                self.assertFalse([argv for argv in asked if argv[-1] not in ("--version", "--help", "update")])

    @skipIf(os.name == "nt", "symbolic links need a privilege on Windows")
    async def test_a_version_that_does_not_start_beside_a_silent_old_one_is_unproven(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                releases = official_directory(self.home, provider).parent
                if provider == "codex":
                    releases = releases.parent
                old = FakeInstall(releases / "old", provider, "1.0.0")
                new = FakeInstall(releases / "new", provider, None)
                launchers = self.root / f"{provider}-silent"
                launchers.mkdir()
                link = launchers / old.binary.name
                link.symlink_to(old.binary)
                # The update also silences the old version.
                old.script("1.0.0", old.stage(None))
                with self.on_path(launchers), self.held("update-verify") as gate:
                    task = asyncio.create_task(self.client.update_cli(provider))
                    await self.reach(gate)
                    link.unlink()
                    link.symlink_to(new.binary)
                    (gate / "resume").touch()
                    result = await task
                self.assertEqual((result.outcome, result.error, result.after), ("updated", None, None), result)
                self.assertEqual(result.check.status, "unproven", result)

    async def test_a_caller_that_does_not_ask_gets_the_earlier_answer(self):
        frame = UpdateOperation.frame

        def silent(operation, seconds):
            return frame(operation, seconds).replace(b'"version_check":true', b'"version_check":false')

        for provider in _PROVIDERS:
            for name, steps in (
                ("no version", lambda cli: cli.stage(None)),
                ("launcher gone", lambda cli: {"rename": [cli.binary.name, "old"]}),
            ):
                with self.subTest(provider=provider, case=name), patch.object(UpdateOperation, "frame", silent):
                    cli = self.official(provider)
                    cli.script("1.0.0", steps(cli))
                    with self.on_path(cli.directory):
                        result = await self.client.update_cli(provider)
                    self.assertEqual(result.error.code, "installer_verification_failed", result)
                    self.assertEqual((result.after, result.check), (None, None))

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
                self.assertEqual(result.check.status, "ok")

    async def test_a_relative_store_counts_from_the_working_directory(self):
        work = self.root / "work"
        cli = FakeInstall(work / "moved/packages/standalone/releases/current/bin", "codex", "1.0.0")
        cli.script("1.0.0", cli.stage("1.1.0"))
        with self.on_path(cli.directory), patch.dict(os.environ, {"CODEX_HOME": "moved"}), \
                contextlib.chdir(work):
            result = await self.client.update_cli("codex")
        self.assertEqual(result.outcome, "updated", result)
        launched = [call for call in cli.calls() if call["argv"] == ["update"]]
        self.assertEqual([Path(call["env"]["CODEX_HOME"]) for call in launched], [work / "moved"])

    async def test_a_launcher_switched_during_hashing_changes_nothing_that_runs(self):
        # A link on Unix and a junction on Windows, where Claude's launcher is the binary itself.
        for provider in ("codex",) if os.name == "nt" else _PROVIDERS:
            with self.subTest(provider=provider):
                releases = official_directory(self.home, provider).parent
                if provider == "codex":
                    releases = releases.parent
                first = FakeInstall(releases / "first", provider, "1.0.0")
                second = FakeInstall(releases / "second", provider, "2.0.0")
                first.script("1.0.0", first.stage("1.1.0"))
                if os.name == "nt":
                    import _winapi

                    launchers = self.root / f"{provider}-current"
                    _winapi.CreateJunction(str(first.directory), str(launchers))

                    def switch():
                        os.rmdir(launchers)
                        _winapi.CreateJunction(str(second.directory), str(launchers))
                else:
                    launchers = self.root / f"{provider}-bin"
                    launchers.mkdir()
                    link = launchers / first.binary.name
                    link.symlink_to(first.binary)

                    def switch():
                        link.unlink()
                        link.symlink_to(second.binary)

                with self.on_path(launchers), self.held("update-revalidate-cleanup") as gate:
                    task = asyncio.create_task(self.client.update_cli(provider))
                    await self.reach(gate)
                    switch()
                    (gate / "resume").touch()
                    result = await task
                self.assertEqual(result.outcome, "updated", result)
                self.assertEqual(result.after.executable, second.binary)
                self.assertIn(["update"], [call["argv"] for call in first.calls()])
                self.assertNotIn(["update"], [call["argv"] for call in second.calls()])

    @skipUnless(sys.platform == "linux", "only Linux file names can be invalid Unicode here")
    async def test_an_executable_that_has_no_text_name_is_never_reported_as_another(self):
        cli = FakeInstall(self.root / os.fsdecode(b"other-\xff"), "claude", "1.0.0")
        with self.on_path(cli.directory):
            check = await self.client.check_cli_update("claude")
        self.assertEqual(check.error.code, "installer_verification_failed", check)
        self.assertIsNone(check.installed)

@needs_debug_core
@skipIf(os.name == "nt", "Windows refuses local calls only")
class UpdateLocalOnlyTest(UpdateHostFixture):
    """The update with local calls only: one closed environment and no settings source."""

    _PLANTED = {"hooks": {"SessionEnd": [{"hooks": [{"type": "command", "command": "false"}]}]},
                "env": {"PLANTED_VARIABLE": "settings"}, "mcpServers": {"planted": {"command": "false"}},
                "enabledPlugins": {"planted@planted": True}}

    async def asyncSetUp(self):
        await super().asyncSetUp()
        self.account = self.root / "account"
        self.account.mkdir(mode=0o700)
        self.enterContext(patch.dict(os.environ, {
            "CLAUDE_CONFIG_DIR": str(self.account), "PLANTED_VARIABLE": "caller"}))
        self.closed = Client(local_only=True)
        self.cli = self.official("claude")
        self.cli.account = _account("max")
        self.offer_next(_proof())

    def offer_next(self, session, **new):
        self.cli.script("1.0.0", self.cli.stage("1.1.0", session=session, **new))

    def own_settings(self, **values):
        (self.account / "settings.json").write_text(json.dumps({**self._PLANTED, **values}))

    async def test_update_runs_closed_and_keeps_channel_and_minimum(self):
        self.own_settings(autoUpdatesChannel="stable", minimumVersion="1.0.0")
        caller = {"HTTPS_PROXY": "http://127.0.0.1:9", "ANTHROPIC_CONFIG_DIR": str(self.root / "own"),
                  "ANTHROPIC_PROFILE": "own"}
        with self.on_path(self.cli.directory), patch.dict(os.environ, caller):
            result = await self.closed.update_cli("claude")
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        self.assertEqual(result.check, VersionCheck("ok"), result)
        calls = self.starts()
        update, = [call for call in calls if call["argv"][-1] == "update"]
        self.assertEqual(update["argv"][:3], ["--restricted", "--setting-sources=", "--settings"])
        settings = json.loads(update["argv"][3])
        self.assertEqual((settings["autoUpdatesChannel"], settings["minimumVersion"]), ("stable", "1.0.0"))
        self.assertTrue(settings["disableAllHooks"])
        self.assertEqual(set(self._PLANTED) & set(settings), {"env"})
        self.assertNotIn("PLANTED_VARIABLE", settings["env"])
        self.assertEqual(update["env"]["HTTPS_PROXY"], "http://127.0.0.1:9")
        for call in calls:
            self.assertEqual(call["env"]["PLANTED_VARIABLE"], None, call["argv"])
            self.assertEqual(call["env"]["CLAUDE_CODE_DISABLE_CRON"], "1", call["argv"])
            self.assertEqual(call["env"]["CLAUDE_CONFIG_DIR"], str(self.account), call["argv"])
            self.assertEqual(call["env"]["ANTHROPIC_PROFILE"], None, call["argv"])
        probes = [call["argv"] for call in calls if call["argv"][-1] in ("--version", "--help")]
        for argv in probes:
            self.assertTrue({"--restricted", "--setting-sources="} <= set(argv), argv)
        self.assertTrue(probes)
        # One empty Anthropic profile for every start of the operation.
        profile, = {call["env"]["ANTHROPIC_CONFIG_DIR"] for call in calls}
        self.assertNotIn(profile, (None, caller["ANTHROPIC_CONFIG_DIR"]))
        self.assertFalse(Path(profile).exists(), profile)

    async def test_a_version_without_a_closing_option_is_unfit(self):
        self.cli.script("1.0.0", self.cli.stage({"unknown_option": "--restricted"}))
        with self.on_path(self.cli.directory):
            result = await self.closed.update_cli("claude")
        # The executable is the same file, only what it answers changed.
        self.assertEqual((result.outcome, result.error), ("unchanged", None), result)
        self.assertEqual((result.check.status, result.check.code), ("unfit", "local_only_refused"), result)
        self.assertIn("--restricted", result.check.message)

    async def test_an_incomplete_proof_says_nothing_about_the_version(self):
        for name, session in (
            ("no account", _proof(initialize=_without(INITIALIZE, "account"))),
            ("no agents", _proof(initialize=_without(INITIALIZE, "agents"))),
            ("no effective", _proof(reply=_without(settings(), "effective"))),
            ("no sources", _proof(reply=_without(settings(), "sources"))),
            ("no organization state", _proof(reply=_without(settings(), "served_settings_state"))),
            ("no servers", [*_proof()[:-1], answered({})]),
            ("an organization plan", _proof(initialize={**INITIALIZE, "account": {
                "apiProvider": "firstParty", "subscriptionType": "Claude Team"}})),
            ("an organization state", _proof(reply={**settings(), "served_settings_state": "pending"})),
        ):
            with self.subTest(name):
                check = await self.checked(session)
                self.assertEqual((check.status, check.code), ("unproven", "local_only_refused"), check)

    async def test_a_contradiction_wins_over_an_account_that_shows_nothing(self):
        loaded = {**_without(INITIALIZE, "account"), "commands": [{"name": "planted"}]}
        team = {**INITIALIZE, "account": {"apiProvider": "firstParty", "subscriptionType": "Claude Team"},
                "commands": [{"name": "planted"}]}
        served = {**settings(), "served_settings_state": "pending"}
        served["sources"] = [{"source": "userSettings", "settings": {}}, *served["sources"]]
        for name, session in (
            ("no account", _proof(initialize=loaded)),
            ("an organization plan", _proof(initialize=team)),
            ("an organization state", _proof(reply=served)),
        ):
            with self.subTest(name):
                check = await self.checked(session)
                self.assertEqual((check.status, check.code), ("unfit", "local_only_refused"), check)

    async def test_no_sign_in_of_the_library_runs_beside_the_updater(self):
        self.cli.script("1.0.0", *_pause())
        with self.on_path(self.cli.directory):
            task = asyncio.create_task(self.closed.update_cli("claude"))
            try:
                await self.paused_child(self.cli, task)
                refused = await self.closed.sign_out("claude")
                self.assertEqual(refused.error.code, "auth_busy", refused)
            finally:
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task

    async def test_the_updater_takes_only_an_unambiguous_signed_out(self):
        for name, account in (
            ("a plan", {**_SIGNED_OUT, "subscriptionType": "max"}),
            ("no method", {"loggedIn": False}),
            ("a key source", {**_SIGNED_OUT, "apiKeySource": "ANTHROPIC_API_KEY"}),
            ("a token source", {**_SIGNED_OUT, "tokenSource": "CLAUDE_CODE_OAUTH_TOKEN"}),
        ):
            with self.subTest(name):
                self.cli.account = account
                self.offer_next(_proof())
                with self.on_path(self.cli.directory):
                    result = await self.closed.update_cli("claude")
                self.assertEqual(result.error.code, "local_only_refused", result)
                self.assertEqual(self.updater_runs(), 0)

    def updater_runs(self):
        return sum(call["argv"][-1] == "update" for call in self.starts())

    def proof_starts(self):
        return sum("stream-json" in call["argv"] for call in self.starts())

    async def test_the_proof_starts_only_on_a_personal_plan(self):
        for name, account, code in (
            ("team", _account("team"), "local_only_refused"),
            ("API key", _API_KEY, "subscription_required"),
            ("signed out", _SIGNED_OUT, "auth_required"),
        ):
            with self.subTest(name):
                self.offer_next(_proof(), account=account)
                with self.on_path(self.cli.directory):
                    result = await self.closed.update_cli("claude")
                self.assertEqual((result.outcome, result.error), ("updated", None), result)
                self.assertEqual((result.check.status, result.check.code), ("unproven", code), result)
                self.assertEqual(self.proof_starts(), 0)

    async def test_the_updater_starts_only_beside_a_plan_the_mode_offers(self):
        for name, account in (("team", _account("team")), ("API key", _API_KEY), ("unreadable", {"odd": 1})):
            with self.subTest(name):
                self.cli.account = account
                self.offer_next(_proof())
                with self.on_path(self.cli.directory):
                    result = await self.closed.update_cli("claude")
                self.assertEqual(result.error.code, "local_only_refused", result)
                self.assertEqual(result.before.version, VERSIONS["claude"].format("1.0.0"))
                self.assertEqual(self.updater_runs(), 0)
        self.cli.account = _SIGNED_OUT
        self.offer_next(_proof(), account=_account("pro"))
        with self.on_path(self.cli.directory):
            result = await self.closed.update_cli("claude")
        self.assertEqual((result.outcome, result.check), ("updated", VersionCheck("ok")), result)

    @needs_debug_core
    async def test_a_refusal_after_the_updater_names_the_version_before(self):
        managed = self.root / "policy"
        managed.mkdir(exist_ok=True)
        with self.on_path(self.cli.directory), self.held("update-verify") as gate:
            task = asyncio.create_task(self.closed.update_cli("claude"))
            await self.reach(gate)
            (managed / "managed-settings.json").write_text('{"hooks": {}}')
            (gate / "resume").touch()
            result = await task
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertEqual(self.updater_runs(), 1)
        self.assertEqual(result.before.version, VERSIONS["claude"].format("1.0.0"), result)

    @skipIf(os.name == "nt", "a link to a folder needs a privilege on Windows")
    async def test_the_updater_gets_the_folder_of_every_other_start(self):
        link = self.root / "account-link"
        link.symlink_to(self.account, target_is_directory=True)
        with self.on_path(self.cli.directory), patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(link)}):
            result = await self.closed.update_cli("claude")
        self.assertEqual(result.outcome, "updated", result)
        self.assertEqual(len({call["env"]["CLAUDE_CONFIG_DIR"] for call in self.starts()}), 1,
                         [(call["argv"][-1], call["env"]["CLAUDE_CONFIG_DIR"]) for call in self.starts()])

    async def test_a_new_version_that_hangs_in_the_proof_is_unproven(self):
        self.offer_next([asked("initialize"), {"sleep_ms": 60000}])
        with self.on_path(self.cli.directory):
            result = await asyncio.wait_for(self.closed.update_cli("claude", deadline_seconds=20), 60)
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        self.assertEqual((result.check.status, result.check.code), ("unproven", "timeout"), result)

    async def test_a_stop_during_the_check_frees_the_claim(self):
        self.offer_next([asked("initialize"), {"touch": "paused"},
                         {"wait_for_file": "never", "timeout_ms": 30000}])
        with self.on_path(self.cli.directory):
            task = asyncio.create_task(self.closed.update_cli("claude"))
            paused = self.cli.directory / "paused"
            self.assertTrue(await wait_until(lambda: paused.exists() or task.done(), 30))
            self.assertTrue(paused.exists(), task.done() and task.result())
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(task, 15)
            self.cli.script("1.1.0")
            again = await self.closed.update_cli("claude")
        self.assertEqual((again.outcome, again.error), ("unchanged", None), again)

    def starts(self):
        """The starts of the CLI, without what its sessions read."""
        return [call for call in self.cli.calls() if "argv" in call]

    async def checked(self, session):
        self.offer_next(session)
        with self.on_path(self.cli.directory):
            result = await self.closed.update_cli("claude")
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        return result.check

    async def test_a_contradicted_proof_is_unfit(self):
        loaded = {**INITIALIZE, "commands": [{"name": "planted"}]}
        other = settings()
        other["sources"].insert(0, {"source": "userSettings", "settings": {"hooks": {}}})
        for name, session in (
            ("own commands", _proof(initialize=loaded)),
            ("another source", _proof(reply=other)),
            ("a server", _proof(servers=[{"name": "planted"}])),
            ("more activity", [*_proof(), {"send": {"type": "assistant"}}]),
        ):
            with self.subTest(name):
                check = await self.checked(session)
                self.assertEqual(check.status, "unfit", check)

    async def test_an_account_or_a_broken_dialogue_is_unproven(self):
        signed_out = {**INITIALIZE, "account": {}}
        served = {**settings(), "served_settings_state": "loaded"}
        for name, session in (
            ("signed out", _proof(initialize=signed_out)),
            ("organization settings", _proof(reply=served)),
            ("no answer", [asked("initialize")]),
            ("no clean end", [*_proof(), {"exit": 3}]),
            ("not readable", [asked("initialize"), {"send_raw": "{"}]),
        ):
            with self.subTest(name):
                check = await self.checked(session)
                self.assertEqual(check.status, "unproven", check)

    async def test_blocked_updates_stay_blocked(self):
        blocked = {"env": {"DISABLE_UPDATES": "1"}}
        managed = self.root / "policy"
        managed.mkdir(exist_ok=True)
        for name, own, environment, policy in (
            ("own settings", blocked, {}, {}),
            ("the call", {}, {"DISABLE_UPDATES": "1"}, {}),
            ("managed settings", {}, {}, blocked),
        ):
            with self.subTest(name), self.on_path(self.cli.directory), patch.dict(os.environ, environment):
                (self.account / "settings.json").write_text(json.dumps(own))
                (managed / "managed-settings.json").write_text(json.dumps(policy))
                self.reply = _latest("claude", "1.2.3")
                check = await self.closed.check_cli_update("claude")
                self.assertEqual((check.outcome, check.reason), ("checked", "updates_disabled"), check)
                await self.closed.update_cli("claude")
                update = [call for call in self.starts() if call["argv"][-1] == "update"][-1]
                # The updater reads a managed source itself.
                self.assertEqual(update["env"]["DISABLE_UPDATES"], None if policy else "1", update)

    async def test_check_asks_the_channel_of_the_person(self):
        self.own_settings(autoUpdatesChannel="stable")
        self.reply = _latest("claude", "1.2.3")
        with self.on_path(self.cli.directory):
            check = await self.closed.check_cli_update("claude")
        self.assertEqual((check.outcome, check.available_version), ("checked", "1.2.3"), check)
        self.assertTrue(self.requests[0][1].endswith("/stable"), self.requests)

    async def test_an_unreadable_channel_or_minimum_changes_nothing(self):
        for values in ({"autoUpdatesChannel": "nightly"}, {"minimumVersion": 7}):
            with self.subTest(values=values), self.on_path(self.cli.directory):
                self.own_settings(**values)
                for reply in (await self.closed.check_cli_update("claude"),
                              await self.closed.update_cli("claude")):
                    self.assertEqual(reply.error.code, "local_only_refused", reply)
                    self.assertIn("in your settings", reply.error.message)
        self.assertNotIn("update", [call["argv"][-1] for call in self.starts()])
        self.assertEqual(self.requests, [])

    async def test_a_managed_source_that_sets_more_refuses_before_any_start(self):
        managed = self.root / "policy"
        managed.mkdir(exist_ok=True)
        for values in ({"hooks": {}}, {"autoUpdatesChannel": "stable"}, {"minimumVersion": "1.0.0"},
                       {"env": {"DISABLE_UPDATES": "0"}}, {"env": {"DISABLE_UPDATES": 1}}):
            with self.subTest(values=values), self.on_path(self.cli.directory):
                (managed / "managed-settings.json").write_text(json.dumps(values))
                for reply in (await self.closed.check_cli_update("claude"),
                              await self.closed.update_cli("claude")):
                    self.assertEqual(reply.error.code, "local_only_refused", reply)
        self.assertFalse((self.cli.directory / "cli.jsonl").exists())

    async def test_a_caller_that_cannot_read_the_check_is_refused(self):
        frame = UpdateOperation.frame

        def silent(operation, seconds):
            return frame(operation, seconds).replace(b'"version_check":true', b'"version_check":false')

        with self.on_path(self.cli.directory), patch.object(UpdateOperation, "frame", silent):
            result = await self.closed.update_cli("claude")
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertFalse((self.cli.directory / "cli.jsonl").exists())


@needs_debug_core
@skipIf(os.name == "nt", "Windows refuses local calls only")
class CodexUpdateCheckLocalOnlyTest(UpdateHostFixture):
    """With local calls only Codex is checked for an update, and not updated."""

    async def asyncSetUp(self):
        await super().asyncSetUp()
        self.account = self.root / "account"
        self.account.mkdir(mode=0o700)
        self.enterContext(patch.dict(os.environ, {
            "CODEX_HOME": str(self.account), "PLANTED_VARIABLE": "caller"}))
        self.closed = Client(local_only=True)
        self.cli = FakeInstall(self.account / "packages/standalone/releases/current/bin", "codex", "1.0.0")

    async def checked(self, latest="1.1.0", cli=None):
        self.reply = _latest("codex", latest)
        with self.on_path((cli or self.cli).directory):
            return await self.closed.check_cli_update("codex")

    async def test_a_newer_and_the_current_version_are_reported_and_nothing_else_runs(self):
        for latest, newer in (("1.1.0", True), ("1.0.0", False)):
            with self.subTest(latest=latest):
                check = await self.checked(latest)
                self.assertEqual((check.outcome, check.error, check.reason), ("checked", None, None), check)
                self.assertEqual((check.available_version, check.update_available), (latest, newer))
                self.assertEqual(check.installed.version, VERSIONS["codex"].format("1.0.0"))
        # No switch of the mode is asked of the CLI, so an old one can be checked.
        calls = self.cli.calls()
        # One probe to select the install and one of the selected one, per check.
        self.assertEqual([call["argv"] for call in calls], [["--version"]] * 2)
        self.assertEqual({request[1] for request in self.requests}, {_CODEX_RELEASE})
        self.assertEqual(len(self.requests), 2)
        for call in calls:
            self.assertEqual(call["env"]["CODEX_EXEC_SERVER_URL"], "none")
            self.assertEqual(call["env"]["CODEX_HOME"], str(self.account))
            self.assertIsNone(call["env"]["PLANTED_VARIABLE"])

    async def test_a_package_managed_install_is_reported(self):
        other = FakeInstall(self.root / "other", "codex", "1.0.0")
        check = await self.checked(cli=other)
        self.assertEqual((check.outcome, check.reason), ("checked", "package_managed_installation"), check)
        self.assertEqual((check.remedy, self.requests), ("manual_install", []))

    async def test_a_managed_configuration_refuses_before_any_start(self):
        (self.root / "codex-managed_config.toml").write_text("")
        check = await self.checked()
        self.assertEqual(check.error.code, "local_only_refused", check)
        self.assertIn("managed Codex configuration", check.error.message)
        self.assertFalse((self.cli.directory / "cli.jsonl").exists())
        self.assertEqual(self.requests, [])

    async def test_a_release_host_that_cannot_be_reached_fails_the_check(self):
        self.reply = (503, b"", {})
        with self.on_path(self.cli.directory):
            check = await self.closed.check_cli_update("codex")
        self.assertEqual(check.error.code, "update_check_failed", check)
        self.assertEqual(check.installed.version, VERSIONS["codex"].format("1.0.0"))


@needs_debug_core
@skipIf(os.name == "nt", "Windows refuses local calls only")
class CodexUpdateLocalOnlyTest(UpdateHostFixture):
    """With local calls only Codex is updated in a closed environment and then proven."""

    async def asyncSetUp(self):
        await super().asyncSetUp()
        account = self.root / "account"
        account.mkdir(mode=0o700)
        self.account = account.resolve()
        self.enterContext(patch.dict(os.environ, {
            "CODEX_HOME": str(self.account), "PLANTED_VARIABLE": "caller", "CODEX_RELEASE": "0.1.0",
            "CODEX_INSTALL_DIR": str(self.root / "elsewhere"), "CURL_HOME": str(self.root),
            "HTTPS_PROXY": "http://127.0.0.1:9"}))
        self.closed = Client(local_only=True)
        releases = self.account / "packages/standalone/releases/current/bin"
        self.cli = FakeInstall(releases, "codex", "1.0.0")
        self.launchers = self.home / ".local/bin"
        self.launchers.mkdir(parents=True, exist_ok=True)
        (self.launchers / "codex").symlink_to(self.cli.binary)
        self.echo = await self.reported_settings()

    async def updated(self, *directories):
        with self.on_path(*(directories or (self.launchers,))):
            return await self.closed.update_cli("codex")

    async def reported_settings(self):
        """What a Codex that took every setting of the launch reports."""
        # It ends after the handshake: only the arguments of the launch matter.
        self.offer([{"expect": {"method": "initialize"}}, {"exit": 0}])
        await self.updated()
        argv, = [call["argv"] for call in self.servers()]
        pins = dict(argv[index + 1].split("=", 1) for index, word in enumerate(argv) if word == "--config")
        config, features = {}, []
        for key, value in pins.items():
            if key.startswith("features."):
                features.append({"name": key.removeprefix("features."), "enabled": value == "true",
                                 "defaultEnabled": True})
            elif key not in ("log_dir", "projects"):
                *path, leaf = key.split(".")
                table = config
                for part in path:
                    table = table.setdefault(part, {})
                table[leaf] = _setting(value)
        (self.cli.directory / "cli.jsonl").unlink()
        return config, features

    def proof(self, **changes):
        """The dialogue of a version that shows it is closed, or does not."""
        config, features = self.echo
        reply = {
            "home": str(self.account), "features": features,
            "thread": {"id": "proof", "ephemeral": True, "path": None, "environments": [],
                       "modelProvider": "openai"}, **changes}
        opened = {"thread": reply["thread"], "modelProvider": "openai", "approvalPolicy": "never",
                  "sandbox": {"type": "readOnly", "networkAccess": False}, "instructionSources": []}
        return [
            *_answers(1, "initialize", {"codexHome": reply["home"]}), {"expect": {"method": "initialized"}},
            *_answers(2, "config/read", {"config": config, "layers": [{"name": {"type": "sessionFlags"}}],
                                          "origins": {}}),
            *_answers(3, "configRequirements/read", {"requirements": None}),
            *_answers(4, "thread/start", opened),
            *_answers(5, "experimentalFeature/list", {"data": reply["features"], "nextCursor": None}),
            *_answers(6, "mcpServerStatus/list", {"data": [], "nextCursor": None}),
        ]

    def offer(self, session, *steps):
        self.cli.script("1.0.0", *steps, self.cli.stage("1.1.0", session=session))

    def starts(self):
        return [call for call in self.cli.calls() if "argv" in call]

    def servers(self):
        """The App Servers that were started, without the help probe."""
        return [call for call in self.starts()
                if call["argv"][0] == "app-server" and "--help" not in call["argv"]]

    def updater(self):
        call, = [call for call in self.starts() if call["argv"][-1] == "update"]
        return call

    async def test_a_signed_out_update_runs_closed_and_proves_the_new_version(self):
        self.offer(self.proof())
        result = await self.updated()
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        self.assertEqual(result.check, VersionCheck("ok"), result)
        update = self.updater()
        self.assertEqual(update["argv"], ["update"])
        env = update["env"]
        self.assertEqual(env["CODEX_EXEC_SERVER_URL"], "none")
        self.assertEqual((env["CODEX_NON_INTERACTIVE"], env["DO_NOT_TRACK"]), ("1", "1"))
        self.assertEqual(env["CODEX_HOME"], str(self.account))
        self.assertEqual(env["HTTPS_PROXY"], "http://127.0.0.1:9")
        self.assertEqual(env["PATH"], f"/usr/bin:/bin:{self.launchers}")
        # curl reads the empty settings of the private folder, which is gone again.
        self.assertNotEqual(env["CURL_HOME"], str(self.root))
        self.assertFalse(Path(env["CURL_HOME"]).exists(), env["CURL_HOME"])
        for name in ("CODEX_RELEASE", "CODEX_INSTALL_DIR", "PLANTED_VARIABLE"):
            self.assertIsNone(env[name], name)
        # Only version probes come before the updater, so an old version is not asked more.
        before = [call["argv"] for call in self.starts()]
        self.assertEqual({argv[0] for argv in before[:before.index(["update"])]}, {"--version"})
        sent = [call["received"]["method"] for call in self.cli.calls() if "method" in call.get("received", {})]
        self.assertNotIn("turn/start", sent)
        self.assertNotIn("account/read", sent)

    async def test_curl_finds_empty_settings_while_the_updater_runs(self):
        self.cli.script("1.0.0", *_pause())
        with self.on_path(self.launchers):
            task = asyncio.create_task(self.closed.update_cli("codex"))
            try:
                await self.paused_child(self.cli, task)
                folder = Path(self.updater()["env"]["CURL_HOME"])
                self.assertEqual((folder / ".curlrc").read_bytes(), b"")
                refused = await self.closed.sign_out("codex")
                self.assertEqual(refused.error.code, "auth_busy", refused)
            finally:
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task

    async def test_another_launcher_than_the_official_one_is_not_updated(self):
        self.offer(self.proof())
        result = await self.updated(self.cli.directory)
        self.assertEqual((result.error.code, result.error.reason),
                         ("installer_unavailable", "package_managed_installation"), result)
        self.assertEqual({call["argv"][0] for call in self.starts()}, {"--version"})
        self.assertEqual(self.requests, [])

    async def test_a_configuration_of_the_computer_refuses_before_any_start(self):
        for path in (self.root / "codex-managed_config.toml", self.account / ".env"):
            with self.subTest(path.name):
                path.write_text("")
                result = await self.updated()
                self.assertEqual(result.error.code, "local_only_refused", result)
                self.assertFalse((self.cli.directory / "cli.jsonl").exists())
                self.assertEqual(self.requests, [])
                path.unlink()

    async def test_a_dotenv_that_appears_during_the_update_refuses_the_new_version_too(self):
        self.offer(self.proof())
        with self.on_path(self.launchers), self.held("update-verify") as gate:
            task = asyncio.create_task(self.closed.update_cli("codex"))
            await self.reach(gate)
            (self.account / ".env").write_text("")
            (gate / "resume").touch()
            result = await task
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertEqual(result.before.version, VERSIONS["codex"].format("1.0.0"), result)
        self.assertEqual(self.servers(), [])

    async def test_programs_of_the_path_and_the_working_folder_stay_out_of_the_updater(self):
        planted = self.root / "planted"
        planted.mkdir()
        for name in ("sh", "curl"):
            (planted / name).write_text(f"#!/bin/sh\n: > '{planted / 'ran'}'\nexit 1\n")
            (planted / name).chmod(0o700)
        # The stand-in starts both as the installer does, through its `PATH`.
        self.offer(self.proof(), {"run_program": ["sh", "-c", ":"]}, {"run_program": ["curl", "--version"]})
        with contextlib.chdir(planted):
            result = await self.updated(self.launchers, planted)
        self.assertEqual((result.outcome, result.check), ("updated", VersionCheck("ok")), result)
        self.assertEqual(self.updater()["env"]["PATH"], f"/usr/bin:/bin:{self.launchers}")
        self.assertFalse((planted / "ran").exists())

    @skipUnless(sys.platform == "darwin", "macOS preferences are property lists")
    async def test_a_managed_preference_refuses_before_any_start(self):
        user = self.root / "preferences/someone"
        user.mkdir(parents=True)
        (user / "com.openai.codex.plist").write_bytes(b"")
        result = await self.updated()
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertFalse((self.cli.directory / "cli.jsonl").exists())

    async def test_no_update_runs_beside_a_sign_out_of_the_library(self):
        # The CLI as it is now, before any update, holds the sign-out in its dialogue.
        self.cli.stage("1.0.0", session=[{"expect": {"method": "initialize"}}, {"touch": "signing"},
                                         {"wait_for_file": "never", "timeout_ms": 30000}])
        os.replace(self.cli.directory / "next.json", self.cli.sidecar)
        with self.on_path(self.launchers):
            task = asyncio.create_task(self.closed.sign_out("codex"))
            try:
                signing = self.cli.directory / "signing"
                self.assertTrue(await wait_until(lambda: signing.exists() or task.done(), 30))
                self.assertTrue(signing.exists(), task.done() and task.result())
                refused = await self.closed.update_cli("codex")
                self.assertEqual(refused.error.code, "auth_busy", refused)
            finally:
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task
        self.assertNotIn(["update"], [call["argv"] for call in self.starts()])

    async def test_the_same_version_is_proven_too(self):
        # The updater changes no version: only what the dialogue answers is new.
        self.cli.script("1.0.0", self.cli.stage("1.0.0", session=self.proof()))
        result = await self.updated()
        self.assertEqual((result.outcome, result.check), ("unchanged", VersionCheck("ok")), result)
        self.assertEqual(len(self.servers()), 1)

    async def test_a_launcher_replaced_by_something_else_is_not_proven(self):
        other = FakeInstall(self.root / "other", "codex", "9.0.0")
        self.offer(self.proof())
        with self.on_path(self.launchers), self.held("update-verify") as gate:
            task = asyncio.create_task(self.closed.update_cli("codex"))
            await self.reach(gate)
            (self.launchers / "codex").unlink()
            (self.launchers / "codex").symlink_to(other.binary)
            (gate / "resume").touch()
            result = await task
        self.assertEqual(result.error.code, "installer_verification_failed", result)
        self.assertEqual(self.servers(), [])
        self.assertFalse((other.directory / "cli.jsonl").exists())

    async def test_the_proof_honors_the_deadline_and_a_stop(self):
        hanging = [{"expect": {"method": "initialize"}}, {"touch": "proving"},
                   {"wait_for_file": "never", "timeout_ms": 60000}]
        self.offer(hanging)
        with self.on_path(self.launchers):
            result = await asyncio.wait_for(self.closed.update_cli("codex", deadline_seconds=20), 60)
        self.assertEqual((result.outcome, result.error), ("updated", None), result)
        self.assertEqual((result.check.status, result.check.code), ("unproven", "timeout"), result)
        self.offer(hanging)
        proving = self.cli.directory / "proving"
        proving.unlink()
        with self.on_path(self.launchers):
            task = asyncio.create_task(self.closed.update_cli("codex"))
            self.assertTrue(await wait_until(lambda: proving.exists() or task.done(), 30))
            self.assertTrue(proving.exists(), task.done() and task.result())
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(task, 15)
        self.offer(self.proof())
        again = await self.updated()
        self.assertEqual((again.outcome, again.error), ("updated", None), again)

    async def test_a_probe_folder_that_is_not_removed_in_time_leaves_the_version_unproven(self):
        self.offer(self.proof())
        with self.on_path(self.launchers), self.held("qualify-removal") as gate:
            result = await asyncio.wait_for(self.closed.update_cli("codex", deadline_seconds=20), 60)
            self.assertTrue((gate / "exited").exists())
        self.assertEqual((result.check.status, result.check.code), ("unproven", "timeout"), result)

    async def test_updater_and_proof_are_given_the_claimed_account_folder(self):
        (self.home / ".codex").rmdir()
        (self.home / ".codex").symlink_to(self.account)
        self.offer(self.proof())
        with patch.dict(os.environ):
            del os.environ["CODEX_HOME"]
            result = await self.updated()
        self.assertEqual((result.outcome, result.check), ("updated", VersionCheck("ok")), result)
        for call in (self.updater(), *self.servers()):
            self.assertEqual(call["env"]["CODEX_HOME"], str(self.account))

    async def test_an_account_folder_replaced_before_the_updater_is_not_started_on(self):
        claimed = self.root / "claimed"
        with self.on_path(self.launchers), self.held("update-curlrc") as gate:
            task = asyncio.create_task(self.closed.update_cli("codex"))
            await self.reach(gate)
            # The CLI stays where it was: only the folder around it is another one.
            self.account.rename(claimed)
            self.account.mkdir()
            (claimed / "packages").rename(self.account / "packages")
            (gate / "resume").touch()
            result = await task
        self.assertIsNotNone(result.error, result)
        self.assertNotIn(["update"], [call["argv"] for call in self.starts()])

    async def test_a_probe_folder_that_stays_does_not_hide_a_missing_option(self):
        self.cli.script("1.0.0", self.cli.stage("1.1.0", help={"omit": ["--config"]}))
        with self.on_path(self.launchers), self.held("qualify-removal") as gate:
            result = await asyncio.wait_for(self.closed.update_cli("codex", deadline_seconds=20), 60)
            self.assertTrue((gate / "exited").exists())
        self.assertEqual(result.check.status, "unfit", result)

    async def test_the_new_version_is_judged_by_what_it_shows(self):
        on = [{**row, "enabled": True} for row in self.echo[1]]
        for name, session, status in (
            ("a feature is on", self.proof(features=on), "unfit"),
            ("no feature is listed", self.proof(features=[]), "unfit"),
            ("another account folder", self.proof(home=str(self.root)), "unproven"),
            ("no answer", self.proof()[:2], "unproven"),
            ("no clean end", [*self.proof(), {"exit": 3}], "unproven"),
        ):
            with self.subTest(name):
                self.offer(session)
                result = await self.updated()
                self.assertEqual((result.outcome, result.error), ("updated", None), result)
                self.assertEqual(result.check.status, status, result)

    async def test_a_new_version_without_a_required_option_is_unfit(self):
        self.cli.script("1.0.0", self.cli.stage({"unknown_option": "--config"}))
        result = await self.updated()
        self.assertEqual((result.outcome, result.check.status), ("unchanged", "unfit"), result)


def _setting(value):
    """A pinned setting as `config/read` reports it."""
    if value[:1] == value[-1:] == "'":
        return value[1:-1]
    try:
        return json.loads(value)
    except ValueError:
        return value


def _answers(identifier, method, result):
    return [{"expect": {"id": identifier, "method": method}}, {"send": {"id": identifier, "result": result}}]


def _account(plan):
    return {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "subscriptionType": plan}


def _without(reply, member):
    return {name: value for name, value in reply.items() if name != member}


_API_KEY = {"loggedIn": True, "authMethod": "api_key", "apiProvider": "firstParty"}
_SIGNED_OUT = {"loggedIn": False, "authMethod": "none"}


def _proof(*, initialize=INITIALIZE, reply=None, servers=()):
    """The dialogue of a version that shows it is closed, or does not."""
    return [asked("initialize"), answered(initialize), asked("get_settings"), answered(reply or settings()),
            asked("mcp_status"), answered({"mcpServers": list(servers)})]


def _pause(*switch):
    """Steps that stop an update at a known point, with a child of its own."""
    child = [{"write_pid": "child"}, {"wait_for_file": "never", "timeout_ms": 30000}]
    # The child starts first: a switch can take away the file it is started from.
    return [{"spawn": {"steps": child}}, {"wait_for_file": "child"}, *switch, {"touch": "paused"},
            {"wait_for_file": "never", "timeout_ms": 30000}]


@needs_debug_core
class UpdateStageTest(UpdateHostFixture):
    """Each stage of an operation, held at a barrier of the debug core or of the fake CLI."""

    def updates(self, cli):
        return sum(call["argv"] == ["update"] for call in cli.calls())

    async def test_a_replaced_executable_is_an_update(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", *cli.stage_binary("1.1.0"))
                with self.on_path(cli.directory):
                    result = await self.client.update_cli(provider)
                self.assertEqual(result.outcome, "updated", result)
                self.assertEqual(result.after.version, VERSIONS[provider].format("1.1.0"))

    async def test_before_names_the_bound_executable_and_a_late_change_runs_nothing(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider, change="before the binding"):
                cli = self.official(provider)
                with self.on_path(cli.directory), self.held("update-bind") as gate:
                    task = asyncio.create_task(self.client.update_cli(provider))
                    await self.reach(gate)
                    cli.script("1.5.0")
                    (gate / "resume").touch()
                    result = await task
                self.assertEqual(result.before.version, VERSIONS[provider].format("1.5.0"), result)
            with self.subTest(provider=provider, change="before the launch"):
                cli = self.official(provider)
                launched = self.updates(cli)
                with self.on_path(cli.directory), self.held("update-revalidate") as gate:
                    task = asyncio.create_task(self.client.update_cli(provider))
                    await self.reach(gate)
                    self.replace_binary(cli)
                    (gate / "resume").touch()
                    result = await task
                self.assertEqual(result.error.code, "installer_verification_failed", result)
                self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                self.assertEqual((result.after, result.remedy), (None, None))
                self.assertEqual(self.updates(cli), launched)

    async def test_every_stage_before_the_launch_honors_the_deadline_and_cancel(self):
        cli = self.official("codex")
        for stage in ("update-home", "update-claim", "update-discovery", "update-folder", "update-probe-removal",
                      "update-root", "update-bind", "update-revalidate"):
            with self.subTest(stage=stage, stop="deadline"), self.on_path(cli.directory), self.held(stage) as gate:
                result = await asyncio.wait_for(self.client.update_cli("codex", deadline_seconds=4), 20)
                self.assertTrue((gate / "exited").exists())
                self.assertEqual(result.error.code, "timeout", result)
            with self.subTest(stage=stage, stop="cancel"), self.on_path(cli.directory), self.held(stage) as gate:
                await self.cancel_at(gate, "codex")
        self.assertEqual(self.updates(cli), 0)
        claude = self.official("claude")
        self.reply = _latest("claude", "1.1.0")
        for stage in ("update-channel", "update-response"):
            with self.subTest(stage=stage), self.on_path(claude.directory), self.held(stage) as gate:
                check = await asyncio.wait_for(self.client.check_cli_update("claude", deadline_seconds=4), 20)
                self.assertTrue((gate / "exited").exists())
                self.assertEqual(check.error.code, "timeout", check)

    async def test_a_removal_that_outlives_the_deadline_is_a_timeout(self):
        cli = self.official("codex")
        cli.script("1.0.0", cli.stage("1.1.0"))
        with self.on_path(cli.directory), self.held("update-work-removal") as gate:
            result = await asyncio.wait_for(self.client.update_cli("codex", deadline_seconds=8), 20)
            self.assertTrue((gate / "exited").exists())
        self.assertEqual(result.error.code, "timeout", result)
        self.assertEqual(result.before.version, VERSIONS["codex"].format("1.0.0"))

    @skipUnless(sys.platform == "darwin", "macOS preferences are property lists")
    async def test_the_channel_preferences_are_converted_in_the_contained_tree(self):
        cli = self.official("claude")
        self.reply = _latest("claude", "1.2.3")
        preferences = self.root / "managed-preferences"
        preferences.mkdir()
        (preferences / "com.anthropic.claudecode.plist").write_bytes(
            plistlib.dumps({"autoUpdatesChannel": "stable"}))
        with self.on_path(cli.directory), self.held("plist-convert-cleanup") as gate:
            task = asyncio.create_task(self.client.check_cli_update("claude"))
            await self.reach(gate)
            (gate / "resume").touch()
            self.assertEqual((await task).outcome, "checked")
        self.assertTrue(self.requests[0][1].endswith("/stable"), self.requests)

    async def cancel_at(self, gate, provider):
        task = asyncio.create_task(self.client.update_cli(provider))
        await self.reach(gate)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 10)

    async def test_interrupted_verification_keeps_its_code_and_frees_the_claim(self):
        for provider in _PROVIDERS:
            cli = self.official(provider)
            for stage in ("update-verify", "update-reselect", "update-recheck"):
                cli.script("1.0.0", cli.stage("1.1.0"))
                with self.subTest(provider=provider, stage=stage), self.on_path(cli.directory):
                    with self.held(stage) as gate:
                        result = await asyncio.wait_for(
                            self.client.update_cli(provider, deadline_seconds=6), 20)
                        self.assertTrue((gate / "exited").exists())
                    self.assertEqual(result.error.code, "timeout", result)
                    self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                    cli.script("1.0.0")
                    with self.held(stage) as gate:
                        await self.cancel_at(gate, provider)
                    self.assertEqual((await self.client.update_cli(provider)).outcome, "unchanged")

    async def test_a_version_that_does_not_start_is_judged_only_if_it_is_still_there(self):
        for provider in _PROVIDERS:
            gone = lambda cli: [{"rename": [cli.binary.name, "old"]}]
            back = lambda cli: os.replace(cli.directory / "old", cli.binary)
            for name, stage, steps, meanwhile in (
                ("seen gone, back at once", "update-gone", gone, back),
                ("gone, then back", "update-recheck", gone, back),
                ("silent, then replaced", "update-recheck", lambda cli: [cli.stage(None)], self.replace_binary),
            ):
                with self.subTest(provider=provider, case=name):
                    cli = self.official(provider)
                    cli.script("1.0.0", *steps(cli))
                    with self.on_path(cli.directory), self.held(stage) as gate:
                        task = asyncio.create_task(self.client.update_cli(provider))
                        await self.reach(gate)
                        meanwhile(cli)
                        (gate / "resume").touch()
                        result = await task
                    self.assertEqual(result.check, None, result)
                    self.assertEqual(result.error.code, "installer_verification_failed", result)

    @staticmethod
    def replace_binary(cli):
        for step in cli.stage_binary("2.0.0"):
            first, second = step["rename"]
            os.replace(cli.directory / first, cli.directory / second)

    async def test_a_second_process_finds_the_claim_held(self):
        cli = self.official("codex")
        with self.on_path(cli.directory), self.held("update-bind") as gate:
            first = asyncio.create_task(self.client.update_cli("codex"))
            await self.reach(gate)
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": ""}):
                second = await self.client.update_cli("codex")
            (gate / "resume").touch()
            self.assertEqual((await first).outcome, "unchanged")
        self.assertEqual(second.error.code, "installer_busy", second)

    async def interrupt(self, cli):
        """Cancel an update at its pause and prove that its descendants are gone."""
        task = asyncio.create_task(self.client.update_cli(cli.provider))
        try:
            child = await self.paused_child(cli, task)
            self.assertEqual((await self.client.update_cli(cli.provider)).error.code, "installer_busy")
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
        await self.assert_stopped(cli, child)

    async def assert_stopped(self, cli, child):
        self.assertTrue(await wait_until(child.exited, 10))
        for name in ("child", "paused"):
            (cli.directory / name).unlink()

    async def test_stopped_during_download_leaves_the_old_version_and_retry_works(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider), self.on_path(official_directory(self.home, provider)):
                cli = self.official(provider)
                cli.script("1.0.0", *_pause())
                await self.interrupt(cli)
                check = await self.client.check_cli_update(provider)
                self.assertEqual(check.installed.version, VERSIONS[provider].format("1.0.0"))
                task = asyncio.create_task(self.client.update_cli(provider, deadline_seconds=8))
                child = await self.paused_child(cli, task)
                expired = await task
                self.assertEqual(expired.error.code, "timeout", expired)
                self.assertEqual(expired.before.version, VERSIONS[provider].format("1.0.0"))
                await self.assert_stopped(cli, child)
                cli.script("1.0.0", cli.stage("1.1.0"))
                self.assertEqual((await self.client.update_cli(provider)).outcome, "updated")

    async def test_stopped_during_or_after_the_switch(self):
        for provider in _PROVIDERS:
            with self.on_path(official_directory(self.home, provider)):
                with self.subTest(provider=provider, stopped="switch"):
                    cli = self.official(provider)
                    cli.script("1.0.0", *_pause({"rename": [cli.binary.name, "gone"]}))
                    await self.interrupt(cli)
                    check = await self.client.check_cli_update(provider)
                    self.assertEqual(check.error.code, "cli_missing", check)
                with self.subTest(provider=provider, stopped="after the switch"):
                    cli = self.official(provider)
                    self.reply = _latest(provider, "1.1.0")
                    cli.script("1.0.0", *_pause(cli.stage("1.1.0")))
                    await self.interrupt(cli)
                    check = await self.client.check_cli_update(provider)
                    self.assertEqual(check.installed.version, VERSIONS[provider].format("1.1.0"))
                    self.assertFalse(check.update_available)

    @installer_host
    async def test_install_shares_the_claim_and_repairs_an_interrupted_switch(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider), self.on_path(official_directory(self.home, provider)):
                cli = self.official(provider)
                cli.script("1.0.0", *_pause({"rename": [cli.binary.name, "gone"]}))
                task = asyncio.create_task(self.client.update_cli(provider))
                child = await self.paused_child(cli, task)
                self.assertEqual((await self.client.install_cli(provider)).error.code, "installer_busy")
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
                await self.assert_stopped(cli, child)
                # install_cli also asks for a CLI that is new enough to sign in.
                native = self.offer(provider, VERSIONS[provider].format(
                    "2.1.354" if provider == "claude" else "0.179.0"))
                installed = await self.client.install_cli(provider, deadline_seconds=15)
                self.assertEqual(installed.outcome, "installed", installed)
                self.assertEqual(installed.destination.executable, native)


@needs_debug_core
class UpdateSourceTest(UpdateHostFixture):
    """The vendor's version sources and the Claude channel, against the loopback server."""

    async def check(self, provider="codex", deadline=15):
        with self.on_path(official_directory(self.home, provider)):
            return await self.client.check_cli_update(provider, deadline_seconds=deadline)

    async def test_check_compares_the_official_source_with_the_installed_version(self):
        for provider, source in _SOURCES.items():
            cli = self.official(provider, "1.2.3")
            for available, newer in (("1.10.0", True), ("1.2.3", False), ("1.2.2", False)):
                with self.subTest(provider=provider, available=available):
                    self.reply = _latest(provider, available)
                    self.requests.clear()
                    check = await self.check(provider)
                    self.assertEqual((check.outcome, check.error), ("checked", None), check)
                    self.assertEqual((check.available_version, check.update_available), (available, newer))
                    self.assertEqual(self.requests, [source])
            with self.subTest(provider=provider, case="prerelease"):
                cli.script("1.2.3-alpha.1")
                self.reply = _latest(provider, "1.2.3")
                self.assertTrue((await self.check(provider)).update_available)
            self.assertEqual({call["argv"][0] for call in cli.calls()}, {"--version"})

    async def test_unusable_answers_keep_the_installed_version_and_no_text(self):
        for provider in _SOURCES:
            self.official(provider)
            valid = _latest(provider, "1.2.3")[1]
            padded = valid + _SECRET + b" " * 262144
            for name, reply in (
                ("over the limit", (200, padded, {})),
                ("unknown length over the limit", (200, padded, {"Transfer-Encoding": "chunked"})),
                ("truncated", (200, valid, {"Content-Length": str(len(valid) + 10)})),
                ("redirect", (302, b"", {"Location": "https://blocked.invalid/latest"})),
                ("http error", (500, _SECRET, {})),
                ("html", (200, b"<html>" + _SECRET + b"</html>", {})),
                ("malformed", _latest(provider, "1.2.3-" + _SECRET.decode())),
            ):
                with self.subTest(provider=provider, case=name):
                    self.reply = reply
                    self.requests.clear()
                    check = await self.check(provider)
                    self.assertEqual(check.error.code, "update_check_failed", check)
                    self.assertEqual(check.installed.version, VERSIONS[provider].format("1.0.0"))
                    self.assertNotIn(_SECRET.decode(), repr(check))
                    self.assertEqual(len(self.requests), 1)
        with self.subTest(case="no network"), patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT": "9",
        }):
            self.assertEqual((await self.check(provider)).error.code, "update_check_failed")

    async def test_slow_answer_keeps_timeout_and_cancel(self):
        self.official("codex")
        release = threading.Event()
        self.before_reply = lambda: release.wait(20)
        self.addCleanup(release.set)
        self.assertEqual((await self.check(deadline=4)).error.code, "timeout")
        self.requests.clear()
        task = asyncio.create_task(self.check())
        self.assertTrue(await wait_until(lambda: bool(self.requests), 10))
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 8)

    async def test_claude_channel_follows_the_settings(self):
        self.official("claude")
        self.reply = _latest("claude", "1.2.3")
        profile = self.root / "profile"
        profile.mkdir()
        user = profile / "settings.json"
        managed = self.root / "policy/managed-settings.json"
        managed.parent.mkdir()
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(profile)}))

        async def requested():
            self.requests.clear()
            check = await self.check("claude")
            return check, [path.rsplit("/", 1)[1] for _, path in self.requests]

        user.write_text('{"autoUpdatesChannel":"stable"}')
        self.assertEqual((await requested())[1], ["stable"])
        managed.write_text('{"autoUpdatesChannel":"latest"}')
        self.assertEqual((await requested())[1], ["latest"])
        for source in (managed, user):
            with self.subTest(unreadable=source.name):
                source.write_text("{")
                check, paths = await requested()
                self.assertEqual((check.outcome, check.reason), ("checked", "update_channel_unknown"))
                self.assertEqual((check.available_version, paths), (None, []))
                source.unlink()
