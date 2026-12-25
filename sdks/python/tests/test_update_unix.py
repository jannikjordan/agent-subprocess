"""Exercise version sources, the channel and interrupted updates against a loopback server."""

import asyncio
import contextlib
import os
import threading
from unittest.mock import patch

from _scenarios import wait_for_path, wait_until
from _update_fixture import VERSIONS, FakeInstall, official_directory
from test_install_unix import InstallerFixture, installer_host

_SOURCES = {
    "codex": ("releases.openai.com", "/codex/channels/latest"),
    "claude": ("downloads.claude.ai", "/claude-code-releases/latest"),
}
_SECRET = b"synthetic-response-text"


def _latest(provider, version):
    body = f'{{"tag_name":"rust-v{version}"}}' if provider == "codex" else version
    return 200, body.encode(), {}


def _pause(*switch):
    """Steps that stop an update at a known point, with a child of its own."""
    child = [{"write_pid": "child"}, {"wait_for_file": "never", "timeout_ms": 30000}]
    # The child starts first: a switch can take away the file it is started from.
    return [{"spawn": {"steps": child}}, {"wait_for_file": "child"}, *switch, {"touch": "paused"},
            {"wait_for_file": "never", "timeout_ms": 30000}]


def _gone(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


@installer_host
class UpdateUnixTest(InstallerFixture):
    def official(self, provider, version="1.0.0"):
        cli = FakeInstall(official_directory(self.home, provider), provider, version)
        self.enterContext(patch.dict(os.environ, {"PATH": str(cli.directory)}))
        return cli

    async def check(self, provider="codex", deadline=15):
        return await self.client.check_cli_update(provider, deadline_seconds=deadline)

    async def update(self, provider="codex", deadline=20):
        return await self.client.update_cli(provider, deadline_seconds=deadline)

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
        with self.subTest(case="no network"):
            self.ca.rename(self.root / "untrusted.pem")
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

    async def interrupt(self, cli):
        """Cancel an update at its pause and prove that nothing keeps running."""
        task = asyncio.create_task(self.update(cli.provider))
        try:
            self.assertTrue(await wait_for_path(cli.directory / "paused", 10))
            self.assertEqual((await self.update(cli.provider)).error.code, "installer_busy")
            self.assertEqual((await self.client.install_cli(cli.provider)).error.code, "installer_busy")
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
        self.assert_stopped(cli)

    def assert_stopped(self, cli):
        self.assertTrue(_gone(int((cli.directory / "child").read_text())))
        for name in ("child", "paused"):
            (cli.directory / name).unlink()

    async def test_stopped_during_download_leaves_the_old_version_and_retry_works(self):
        for provider in _SOURCES:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                self.reply = _latest(provider, "1.1.0")
                cli.script("1.0.0", *_pause())
                await self.interrupt(cli)
                self.assertEqual((await self.check(provider)).installed.version,
                                 VERSIONS[provider].format("1.0.0"))
                expired = await self.update(provider, deadline=5)
                self.assertEqual(expired.error.code, "timeout", expired)
                self.assertEqual(expired.before.version, VERSIONS[provider].format("1.0.0"))
                self.assert_stopped(cli)
                cli.script("1.0.0", cli.stage("1.1.0"))
                self.assertEqual((await self.update(provider)).outcome, "updated")

    async def test_stopped_during_the_switch_reports_cli_missing_until_reinstalled(self):
        for provider in _SOURCES:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                cli.script("1.0.0", *_pause({"rename": [cli.binary.name, "old"]}))
                await self.interrupt(cli)
                self.assertEqual((await self.check(provider)).error.code, "cli_missing")
                # install_cli also asks for a CLI that is new enough to sign in.
                native = self.offer(provider, VERSIONS[provider].format(
                    "2.1.354" if provider == "claude" else "0.179.0"))
                installed = await self.client.install_cli(provider, deadline_seconds=15)
                self.assertEqual(installed.outcome, "installed", installed)
                self.assertEqual(installed.destination.executable, native)

    async def test_stopped_after_the_switch_leaves_the_new_version(self):
        for provider in _SOURCES:
            with self.subTest(provider=provider):
                cli = self.official(provider)
                self.reply = _latest(provider, "1.1.0")
                cli.script("1.0.0", *_pause(cli.stage("1.1.0")))
                await self.interrupt(cli)
                check = await self.check(provider)
                self.assertEqual(check.installed.version, VERSIONS[provider].format("1.1.0"))
                self.assertFalse(check.update_available)
