"""Exercise the update results and the official layouts through the public SDK."""

import asyncio
import contextlib
import json
import os
from contextlib import contextmanager
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipIf
from unittest.mock import patch

from _binaries import needs_debug_core, real_core
from _repository import REPOSITORY
from _scenarios import Handler, ScopedCoreTestMixin, serve, wait_for_path, workspace_directory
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
    """The shared rows, with executable paths that are absolute on this host."""
    text = (REPOSITORY / "protocol/conformance" / name).read_text("utf-8")
    return json.loads(text.replace("/opt/codex", Path(os.path.abspath("/opt/codex")).as_posix()))


class UpdateFrameTest(IsolatedAsyncioTestCase):
    def test_every_case_of_the_result_tables_is_accepted(self):
        for row in _frames("update-valid-frames.json"):
            with self.subTest(row=row):
                result = _operation(row.get("action", "update")).accept(_finished(row)).result
                self.assertEqual(result.outcome, row["outcome"])

    def test_every_other_combination_is_rejected(self):
        for row in _frames("update-invalid-frames.json"):
            for action in [row["action"]] if "action" in row else ["check", "update"]:
                with self.subTest(row=row, action=action), self.assertRaises(WireError):
                    _operation(action).accept(_finished(row))

    def test_the_outcome_follows_from_the_two_versions(self):
        # A schema cannot compare two members, so only the SDK checks this.
        rows = _frames("update-valid-frames.json")
        for row in rows:
            if row["outcome"] not in ("updated", "unchanged"):
                continue
            wrong = "unchanged" if row["outcome"] == "updated" else "updated"
            with self.subTest(outcome=wrong), self.assertRaises(WireError):
                _operation("update").accept(_finished({**row, "outcome": wrong}))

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
        self.assertEqual(refused.exception.code, "unsupported_setting")


class UpdateHostFixture(ScopedCoreTestMixin, IsolatedAsyncioTestCase):
    """A private account with fake installs and, unless a case starts one, no release server."""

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
                    skip = "none" if update and provider == "codex" else None
                    self.assertEqual(call["env"]["CODEX_EXEC_SERVER_URL"], skip)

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

    async def test_a_relative_store_is_the_same_folder_for_every_stage(self):
        cli = FakeInstall(official_directory(self.home, "codex").parents[5] / "moved"
                          / "packages/standalone/releases/current/bin", "codex", "1.0.0")
        cli.script("1.0.0", cli.stage("1.1.0"))
        with self.on_path(cli.directory), patch.dict(os.environ, {"CODEX_HOME": "moved"}):
            result = await self.client.update_cli("codex")
        self.assertEqual(result.outcome, "updated", result)
        launched = [call for call in cli.calls() if call["argv"] == ["update"]]
        self.assertEqual([Path(call["env"]["CODEX_HOME"]) for call in launched], [self.home / "moved"])


def _pause(*before):
    return [*before, {"touch": "paused"}, {"wait_for_file": "never", "timeout_ms": 30000}]


@needs_debug_core
class UpdateStageTest(UpdateHostFixture):
    """Each stage of an operation, held at a barrier of the debug core."""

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

    def updates(self, cli):
        return sum(call["argv"] == ["update"] for call in cli.calls())

    @contextmanager
    def release_server(self, body):
        requests = []

        class Release(Handler):
            def do_GET(self):
                requests.append((self.headers["Host"], self.path))
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        with serve(Release) as port, patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT": str(port),
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PLAIN": "1",
        }):
            yield requests

    async def test_check_succeeds_against_the_release_server(self):
        for provider, body in (("codex", b'{"tag_name":"rust-v1.1.0"}'), ("claude", b"1.1.0")):
            with self.subTest(provider=provider):
                cli = self.official(provider)
                with self.on_path(cli.directory), self.release_server(body) as requests:
                    check = await self.client.check_cli_update(provider)
                self.assertEqual((check.outcome, check.error), ("checked", None), check)
                self.assertEqual((check.available_version, check.update_available), ("1.1.0", True))
                self.assertEqual(len(requests), 1)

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
                    for step in cli.stage_binary("2.0.0"):
                        first, second = step["rename"]
                        os.replace(cli.directory / first, cli.directory / second)
                    (gate / "resume").touch()
                    result = await task
                self.assertEqual(result.error.code, "installer_selection_mismatch", result)
                self.assertEqual(result.before.version, VERSIONS[provider].format("1.0.0"))
                self.assertEqual((result.after, result.remedy), (None, None))
                self.assertEqual(self.updates(cli), launched)

    async def test_every_stage_before_the_launch_honors_the_deadline_and_cancel(self):
        cli = self.official("codex")
        for stage in ("update-home", "update-claim", "update-discovery", "update-root",
                      "update-bind", "update-revalidate"):
            with self.subTest(stage=stage, stop="deadline"), self.on_path(cli.directory), self.held(stage) as gate:
                result = await asyncio.wait_for(self.client.update_cli("codex", deadline_seconds=4), 20)
                self.assertTrue((gate / "exited").exists())
                self.assertEqual(result.error.code, "timeout", result)
            with self.subTest(stage=stage, stop="cancel"), self.on_path(cli.directory), self.held(stage) as gate:
                await self.cancel_at(gate, "codex")
        self.assertEqual(self.updates(cli), 0)
        with self.subTest(stage="update-channel"):
            claude = self.official("claude")
            with self.on_path(claude.directory), self.held("update-channel") as gate:
                check = await asyncio.wait_for(self.client.check_cli_update("claude", deadline_seconds=4), 20)
                self.assertTrue((gate / "exited").exists())
                self.assertEqual(check.error.code, "timeout", check)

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

    async def test_a_cancelled_update_recovers(self):
        for provider in _PROVIDERS:
            for stopped, before, code in (
                ("download", lambda cli: (), None),
                ("switch", lambda cli: ({"rename": [cli.binary.name, "gone"]},), "cli_missing"),
            ):
                with self.subTest(provider=provider, stopped=stopped):
                    cli = self.official(provider)
                    cli.script("1.0.0", *_pause(*before(cli)))
                    with self.on_path(cli.directory):
                        task = asyncio.create_task(self.client.update_cli(provider))
                        self.assertTrue(await wait_for_path(cli.directory / "paused", 20))
                        task.cancel()
                        with self.assertRaises(asyncio.CancelledError):
                            await asyncio.wait_for(task, 10)
                        check = await self.client.check_cli_update(provider)
                        self.assertEqual(check.error.code, code or "update_check_failed", check)
                        (cli.directory / "paused").unlink()
                        with contextlib.suppress(FileNotFoundError):
                            (cli.directory / "gone").unlink()
                        # A cancelled switch is repaired by installing again.
                        cli = self.official(provider)
                        cli.script("1.0.0", cli.stage("1.1.0"))
                        self.assertEqual((await self.client.update_cli(provider)).outcome, "updated")
