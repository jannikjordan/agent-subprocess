"""Pair the real core's install and update answers with the tables this SDK holds.

The SDK has no sentence of its own for these: it holds the sources, the setup
pages and which remedy goes with which failure. Every answer below also passes
its decoder, which would turn a disagreement into `core_error`.
"""

import os
import sys
from pathlib import Path
from unittest import skipUnless
from unittest.mock import patch

from _binaries import needs_debug_core
from _scenarios import install_sidecar
from _update_fixture import FakeInstall, official_directory
from test_install_unix import InstallerFixture, installer_host
import test_install_windows as windows

from agent_subprocess import Client, _install
from agent_subprocess import _protocol_tables as tables

_PROVIDERS = ("claude", "codex")


class Pairing:
    """The cases every system with a recipe runs."""

    def assert_answer(self, provider, reply, code, reason=None):
        """`reply` failed with `code`, and offers what the SDK's tables say for it."""
        self.assertIsNotNone(reply.error, reply)
        self.assertEqual((reply.error.code, reply.error.reason), (code, reason), reply)
        self.assertIn(code, (*_install._CODES, "cli_missing", "update_check_failed"))
        self.assertTrue(reason is None or reason in _install._REASONS)
        setup = remedy = None
        if code == "installer_unavailable":
            setup = tables.INSTALL_SOURCES[provider][1]
            remedy = "update_override" if reason == "custom_executable" else "manual_install"
        elif code == "installer_selection_mismatch":
            remedy = "use_verified_executable"
        self.assertEqual((reply.remedy, reply.setup_url), (remedy, setup), reply)

    async def test_offered_sources_are_those_of_this_system(self):
        inventory = await self.client.list_providers(operation="auth")
        self.assertEqual({entry.provider for entry in inventory}, set(_PROVIDERS))
        for entry in inventory:
            with self.subTest(provider=entry.provider):
                sources, setup = tables.INSTALL_SOURCES[entry.provider]
                offered = entry.installer
                self.assertEqual((offered.source, offered.setup_url, offered.reason, offered.remedy),
                                 (sources[os.name == "nt"], setup, None, None))

    async def test_refusals_name_the_remedy_and_the_setup_page(self):
        custom = Client(executables={name: self.root / name for name in _PROVIDERS})
        unavailable, reason = (
            ({"AGENT_SUBPROCESS_CORE_TEST_INSTALL_ELEVATED": "1"}, "elevated_context") if os.name == "nt"
            else ({"HOME": str(self.root / "absent")}, "unsafe_home"))
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                for reply in (await custom.install_cli(provider), await custom.check_cli_update(provider),
                              await custom.update_cli(provider)):
                    self.assert_answer(provider, reply, "installer_unavailable", "custom_executable")
                with patch.dict(os.environ, unavailable):
                    self.assert_answer(provider, await self.client.install_cli(provider),
                                       "installer_unavailable", reason)
                self.assert_answer(provider, await self.client.update_cli(provider), "cli_missing")

    async def test_a_package_managed_install_is_left_to_the_user(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                other = FakeInstall(self.root / f"{provider}-other", provider, "0.1.0")
                setup = tables.INSTALL_SOURCES[provider][1]
                with patch.dict(os.environ, {"PATH": str(other.directory)}):
                    check = await self.client.check_cli_update(provider)
                    update = await self.client.update_cli(provider)
                self.assertEqual((check.reason, check.remedy, check.setup_url),
                                 ("package_managed_installation", "manual_install", setup))
                self.assert_answer(provider, update, "installer_unavailable",
                                   "package_managed_installation")

    async def test_failures_offer_no_remedy(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                cli = FakeInstall(official_directory(self.home, provider), provider, "1.0.0")
                cli.script("1.0.0", {"exit": 1})
                self.reply = (500, b"", {})
                with patch.dict(os.environ, {"PATH": str(cli.directory)}):
                    check = await self.client.check_cli_update(provider)
                    self.assert_answer(provider, check, "update_check_failed")
                    self.assertEqual(check.installed.executable, cli.binary)
                    update = await self.client.update_cli(provider)
                    self.assert_answer(provider, update, "installer_execution_failed")
                    self.assertIsNotNone(update.before)


@installer_host
class UnixPairingTest(Pairing, InstallerFixture):
    async def test_a_failed_download_and_a_second_copy(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                self.reply = (500, b"", {})
                self.assert_answer(provider, await self.client.install_cli(provider),
                                   "installer_download_failed")
        first = self.path / "codex"
        install_sidecar(self.cli, first, self.scenario("codex", "codex-cli 0.179.0"), "path.jsonl")
        self.offer("codex", "codex-cli 0.180.0")
        result = await self.client.install_cli("codex")
        self.assert_answer("codex", result, "installer_selection_mismatch")
        self.assertEqual(result.selected.executable, first)


@needs_debug_core
@skipUnless(sys.platform == "win32", "the Windows recipes")
class WindowsPairingTest(Pairing, InstallerFixture):
    asyncSetUp = windows.WindowsInstallTest.asyncSetUp
    powershell = windows.WindowsInstallTest.powershell
    cli_file = windows.WindowsInstallTest.cli_file
    serve_script = windows.WindowsInstallTest.serve_script
    offer = windows.WindowsInstallTest.offer
    fail = windows.WindowsInstallTest.fail

    async def test_a_failed_installer_and_a_second_copy(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                self.fail(provider)
                self.assert_answer(provider, await self.client.install_cli(provider),
                                   "installer_execution_failed")
                self.offer(provider)
                other = self.cli_file(self.path, provider, "0.0.1")
                result = await self.client.install_cli(provider)
                self.assert_answer(provider, result, "installer_selection_mismatch")
                self.assertEqual(result.selected.executable, other)
                other.unlink()
