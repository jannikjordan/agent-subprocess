"""Local calls only through the public client and the real core.

A refusal must come before anything is started, so the launcher every client
names here writes a marker if it ever runs.
"""

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import real_core
from _repository import CURRENT
from agent_subprocess import (
    Client,
    Prompt,
    RunRequest,
    RunSettingError,
    SessionRequest,
    WorkspaceTrustError,
)

PROVIDERS = ("claude", "codex")
CODE = "local_only_refused"
WINDOWS = sys.platform == "win32"


@unittest.skipIf(WINDOWS, "Windows refuses the options; see OnWindows.")
class Refused(unittest.IsolatedAsyncioTestCase):
    """Every operation, with the options of one client."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.folder = str(Path(directory.name).resolve())
        self.marker = Path(self.folder, "started")
        launcher = Path(self.folder, "cli")
        launcher.write_text(f"#!/bin/sh\n: > '{self.marker}'\n")
        launcher.chmod(0o700)
        # Cached organization settings refuse every Claude process the mode would
        # start, so that the offered Claude calls end before the launcher too.
        Path(self.folder, "remote-settings.json").write_text('{"hooks": {}}')
        # An account folder of its own, so that none of the host counts.
        self.codex_home = Path(self.folder, "codex")
        self.codex_home.mkdir()
        patcher = patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(real_core()),
                                          "CLAUDE_CONFIG_DIR": self.folder,
                                          "CODEX_HOME": str(self.codex_home)})
        patcher.start()
        self.addCleanup(patcher.stop)
        self.launcher = str(launcher)
        # Codex has no settings on disk that stop it, so its program takes an
        # extra argument, which the mode refuses.
        self.executables = {"claude": self.launcher, "codex": (self.launcher, "-x")}

    def client(self, **options) -> Client:
        return Client(executables=self.executables, **(options or {"local_only": True}))

    def assert_nothing_started(self):
        self.assertFalse(self.marker.exists(), "a CLI was started")

    async def test_a_run_of_every_profile(self):
        for provider in PROVIDERS:
            for options in ({}, {"permissions": "workspace_read"},
                            {"permissions": "user_cli", "workspace_trusted": True}):
                with self.subTest(provider=provider, **options):
                    result = await self.client().run(RunRequest(provider, self.folder, Prompt.text("Hi"), **options))
                    # Only macOS offers Claude's workspace reads, so the others answer as
                    # they do without the mode.
                    elsewhere = (provider, options.get("permissions")) == ("claude", "workspace_read")
                    code = "unsupported_setting" if elsewhere and sys.platform != "darwin" else CODE
                    self.assertEqual((result.status, result.error.code), ("failed", code))
        self.assert_nothing_started()

    async def test_a_dotenv_file_in_the_codex_account_folder(self):
        Path(self.codex_home, ".env").write_text("PATH=/planted\n")
        self.executables["codex"] = self.launcher
        client = self.client()
        results = [
            (await client.run(RunRequest("codex", self.folder, Prompt.text("Hi")))).error,
            (await client.sign_out("codex")).error,
        ]
        for error in results:
            self.assertEqual(error.code, CODE)
            self.assertIn("`.env` in the Codex account folder", error.message)
            self.assertNotIn(str(self.codex_home), error.message)
        self.assert_nothing_started()

    async def test_a_chat(self):
        for provider in PROVIDERS:
            session = await self.client().open_session(
                SessionRequest(provider, self.folder, workspace_trusted=True))
            events = [event async for event in session.events()]
            result = events[-1].result
            self.assertEqual((result.status, result.error.code), ("failed", CODE))
        self.assert_nothing_started()

    async def test_status_sign_out_and_sign_in(self):
        for provider in PROVIDERS:
            client = self.client()
            results = [await client.auth_status(provider), await client.sign_out(provider)]
            # Codex has no window sign-in; Claude's stops at the settings cached here.
            for method in ("code", "gui"):
                async with client.start_sign_in(provider, method=method) as attempt:
                    results.append(await attempt.wait())
            for result in results:
                self.assertEqual(result.error.code, CODE, result)
        self.assert_nothing_started()

    async def test_listing_reports_each_provider_as_refused(self):
        entries = await self.client().list_providers(include_usage=True, include_models=True, operation="run")
        self.assertEqual([(entry.provider, entry.error.code) for entry in entries],
                         [("codex", CODE), ("claude", CODE)])
        self.assertIn("extra arguments", entries[0].error.message)
        for entry in entries:
            statuses = entry.feature_status(permissions="prompt_only", session=None, resume=False,
                                            selected=(), operation="run")
            self.assertFalse(any(status.available for status in statuses))
        self.assert_nothing_started()

    async def test_the_sign_in_facts_of_a_listing(self):
        entries = await self.client().list_providers(operation="auth")
        for entry in entries:
            self.assertEqual(entry.installer.reason, "local_only")
            codes = {status.name: status.code for status in entry.feature_status(operation="auth")}
            self.assertEqual(codes["browser_sign_in"], CODE, entry.provider)
        self.assertEqual((entries[0].provider, entries[0].error.code), ("codex", CODE))
        self.assert_nothing_started()

    async def test_feature_status_gives_the_reason_of_the_start(self):
        # Codex text runs are offered, so its program is one word and the listing starts it.
        client = Client(executables={"codex": self.launcher}, local_only=True)
        entries = await client.list_providers(operation="run")
        entry = next(entry for entry in entries if entry.provider == "codex")
        self.assertNotEqual(entry.error.code, CODE, entry.error)
        self.marker.unlink()
        for asked, run in (({"permissions": "workspace_read"}, {"permissions": "workspace_read"}),
                           ({"selected": ("max_turns",)}, {"max_turns": 1})):
            with self.subTest(**asked):
                result = await client.run(RunRequest("codex", self.folder, Prompt.text("Hi"), **run))
                rows = {status.name: status for status in entry.feature_status(operation="run", **asked)}
                self.assertEqual((rows["text"].code, rows["text"].message), (CODE, result.error.message))
        self.assert_nothing_started()

    async def test_the_check_before_a_run_answers_as_the_start(self):
        # Codex takes no turn limit, which raises a setting error where the mode is off.
        request = RunRequest("codex", self.folder, Prompt.text("Hi"), max_turns=1)
        with self.assertRaises(RunSettingError):
            await Client(executables=self.executables).run(request)
        result = await self.client().run(request)
        self.assertEqual(result.error.code, CODE)
        self.assert_nothing_started()

    async def test_maintenance_and_trust(self):
        client = self.client()
        for provider in PROVIDERS:
            installed = await client.install_cli(provider)
            checked = await client.check_cli_update(provider)
            updated = await client.update_cli(provider)
            self.assertEqual(installed.error.code, CODE, installed)
            # Where the mode offers the action, a custom executable answers as without it.
            for result, offered in ((checked, True), (updated, provider == "claude")):
                answered = result.error.reason if offered else result.error.code
                self.assertEqual(answered, "custom_executable" if offered else CODE, result)
            with self.assertRaises(WorkspaceTrustError) as raised:
                await client.inspect_workspace_trust(provider, self.folder, maintenance_window=True)
            self.assertEqual(raised.exception.result.code, CODE)
        self.assert_nothing_started()

    async def test_the_status_of_the_mode(self):
        status = await self.client().local_only_status()
        self.assertEqual((status.on, status.source), (True, "client"))
        states = {row.name: row.state for row in status.functions}
        self.assertEqual(states["remote_control"], "closed_by_switch")
        self.assertEqual(states["other_processes"], "not_checked")
        off = await Client(executables=self.executables).local_only_status()
        self.assertEqual((off.on, off.source), (False, None))

    async def test_a_required_policy_that_the_host_does_not_set(self):
        if Path("/etc/agent-subprocess/policy.toml").exists():
            self.skipTest("This host has a policy file.")
        client = self.client(require_local_only=True)
        with self.assertRaises(RunSettingError) as raised:
            await client.local_only_status()
        self.assertEqual(raised.exception.code, "local_only_required")
        result = await client.run(RunRequest("claude", self.folder, Prompt.text("Hi")))
        self.assertEqual(result.error.code, "local_only_required")
        self.assert_nothing_started()


class OlderCore(unittest.IsolatedAsyncioTestCase):
    """A core without the feature is never sent a request of such a client."""

    @unittest.skipIf(WINDOWS, "The stand-in core is a script.")
    async def test_it_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            core = Path(folder, "core")
            seen = Path(folder, "seen")
            hello = {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": [name for name in CURRENT if name != "local_only"]}
            core.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            f"print(json.dumps({hello!r}), flush=True)\n"
                            f"open({str(seen)!r}, 'w').write(sys.stdin.read())\n")
            core.chmod(0o700)
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(core)}):
                for options in ({"local_only": True}, {"require_local_only": True}):
                    client = Client(**options)
                    result = await client.auth_status("claude")
                    self.assertEqual(result.error.code, CODE, options)
                    run = await client.run(RunRequest("claude", folder, Prompt.text("Hi")))
                    self.assertEqual(run.error.code, CODE, options)
                    self.assertEqual(seen.read_text() if seen.exists() else "", "")
                    with self.assertRaises(RunSettingError):
                        await client.local_only_status()


class Options(unittest.TestCase):
    def test_only_booleans(self):
        for name in ("local_only", "require_local_only"):
            with self.assertRaises(ValueError):
                Client(**{name: 1})


@unittest.skipUnless(WINDOWS, "Windows only.")
class OnWindows(unittest.IsolatedAsyncioTestCase):
    async def test_both_options_refuse_with_their_reason(self):
        refused = await Client(local_only=True).auth_status("claude")
        self.assertEqual(refused.error.code, CODE)
        self.assertIn("Windows", refused.error.message)
        # There is no policy file, so none turned the mode on.
        required = await Client(require_local_only=True).auth_status("claude")
        self.assertEqual(required.error.code, "local_only_required")


if __name__ == "__main__":
    unittest.main()
