"""Exercise the Windows recipes: real cmd.exe and curl, a stand-in PowerShell.

The fixture serves install.cmd over loopback, so no test reaches a vendor.
"""

import asyncio
import contextlib
import json
import os
from pathlib import Path
from unittest import skipUnless
from unittest.mock import patch

from _binaries import needs_debug_core
from _process_fixture import ProcessHandle
from _scenarios import install_sidecar, read_observations, wait_for_path, wait_until, write_scenario
from test_install_unix import InstallerFixture

_PROVIDERS = ("claude", "codex")
_VERSIONS = {"claude": "{} (Claude Code)", "codex": "codex-cli {}"}
_OLD, _NEW = {"claude": "2.1.354", "codex": "0.179.0"}, {"claude": "2.1.358", "codex": "0.180.0"}
_SOURCES = {"claude": "https://claude.ai/install.cmd", "codex": "https://chatgpt.com/codex/install.ps1"}
_CODEX_ARGUMENTS = [
    "-NoProfile", "-ExecutionPolicy", "ByPass", "-c", "irm https://chatgpt.com/codex/install.ps1 | iex",
]
_ENV = ["CODEX_NON_INTERACTIVE", "NoDefaultCurrentDirectoryInExePath", "PSModulePath"]


@needs_debug_core
@skipUnless(os.name == "nt", "the Windows recipes")
class WindowsInstallTest(InstallerFixture):
    """What the vendors' installers leave behind, from scripted stand-ins."""

    async def asyncSetUp(self):
        await super().asyncSetUp()
        import _winapi

        standalone = self.home / ".codex/packages/standalone"
        release = standalone / "releases/fixture"
        (release / "bin").mkdir(parents=True)
        self.bin = self.home / "AppData/Local/Programs/OpenAI/Codex/bin"
        self.bin.parent.mkdir(parents=True)
        _winapi.CreateJunction(str(release), str(standalone / "current"))
        _winapi.CreateJunction(str(standalone / "current/bin"), str(self.bin))
        self.natives = {"claude": self.home / ".local/bin/claude.exe", "codex": release / "bin/codex.exe"}
        self.launchers = {"claude": self.natives["claude"], "codex": self.bin / "codex.exe"}
        self.powershell([])

    def powershell(self, steps):
        """The stand-in for Windows PowerShell, which records how it was run."""
        install_sidecar(self.cli, self.root / "powershell.exe",
                        {"record_env": _ENV, "run": {"steps": steps}}, "powershell.jsonl")

    def powershell_calls(self):
        log = self.root / "powershell.jsonl"
        return read_observations(log) if log.exists() else []

    def cli_file(self, directory: Path, provider: str, version: str) -> Path:
        """A fake CLI whose bytes differ by version, as two releases do."""
        path = directory / f"{provider}.exe"
        install_sidecar(self.cli, path, self.scenario(provider, _VERSIONS[provider].format(version)), "probe.jsonl")
        with path.open("ab") as binary:
            binary.write(version.encode())
        return path

    def serve_script(self, *lines):
        self.reply = (200, "\r\n".join(("@echo off", *lines, "")).encode(), {})

    def offer(self, provider, version=None, *, steps=()):
        """Make the official installer of `provider` put `version` in place."""
        staged = self.root / f"staged-{provider}"
        staged.mkdir(exist_ok=True)
        source = self.cli_file(staged, provider, version or _NEW[provider])
        sidecar = source.with_name(source.name + ".scenario.json")
        native = self.natives[provider]
        if provider == "claude":
            self.serve_script(
                *steps,
                f'if not exist "{native.parent}" mkdir "{native.parent}"',
                f'copy /y "{source}" "{native}" >nul || exit /b 1',
                f'copy /y "{sidecar}" "{native}.scenario.json" >nul || exit /b 1',
            )
        else:
            copies = [[str(path.relative_to(self.root)), str(target.relative_to(self.root))]
                      for path, target in ((source, native), (sidecar, native.with_name("codex.exe.scenario.json")))]
            self.powershell([*steps, *({"copy": pair} for pair in copies)])

    def fail(self, provider):
        if provider == "claude":
            self.serve_script("exit /b 1")
        else:
            self.powershell([{"exit": 1}])

    def nothing(self, provider):
        if provider == "claude":
            self.serve_script()
        else:
            self.powershell([])

    def pause(self, provider):
        """An installer that stops at a known point, with a child of its own."""
        folder = self.root / f"pause-{provider}"
        folder.mkdir(exist_ok=True)
        child = [{"write_pid": "child"}, {"wait_for_file": "never", "timeout_ms": 30000}]
        steps = [{"spawn": {"steps": child}}, {"wait_for_file": "child"}, {"touch": "paused"},
                 {"wait_for_file": "never", "timeout_ms": 30000}]
        if provider == "claude":
            install_sidecar(self.cli, folder / "pause.exe", {"run": {"steps": steps}}, "pause.jsonl")
            self.serve_script(f'"{folder / "pause.exe"}" || exit /b 1')
        else:
            # The stand-in's scenario folder is the root, so its files go there.
            folder = self.root
            self.powershell(steps)
        return folder

    async def install(self, provider, deadline=30):
        return await self.client.install_cli(provider, deadline_seconds=deadline)

    async def test_success_no_change_and_failure(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                self.offer(provider, _OLD[provider])
                first = await self.install(provider)
                self.assertEqual(first.outcome, "installed", first)
                self.assertEqual(first.destination.executable, self.natives[provider])
                self.assertEqual(first.destination.version, _VERSIONS[provider].format(_OLD[provider]))
                self.assertEqual(first.selected, first.destination)
                self.nothing(provider)
                self.assertEqual((await self.install(provider)).error.code, "installer_no_change")
                self.fail(provider)
                self.assertEqual((await self.install(provider)).error.code, "installer_execution_failed")
                self.offer(provider)
                updated = await self.install(provider)
                self.assertEqual(updated.destination.version, _VERSIONS[provider].format(_NEW[provider]))

    async def test_only_codex_runs_powershell_with_the_constant_command(self):
        self.offer("claude")
        self.assertEqual((await self.install("claude")).outcome, "installed")
        self.assertEqual(self.powershell_calls(), [])
        self.assertEqual([host for host, _ in self.requests[-2:]], ["claude.ai", "downloads.claude.ai"])
        self.requests.clear()
        self.offer("codex")
        self.assertEqual((await self.install("codex")).outcome, "installed")
        self.assertEqual(self.requests, [])
        call, = self.powershell_calls()
        self.assertEqual(call["argv"], _CODEX_ARGUMENTS)
        self.assertEqual(call["env"], {
            "CODEX_NON_INTERACTIVE": "1", "NoDefaultCurrentDirectoryInExePath": "1", "PSModulePath": None,
        })

    async def test_a_second_copy_first_on_path_is_a_mismatch(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                other = self.cli_file(self.path, provider, _OLD[provider])
                self.offer(provider)
                result = await self.install(provider)
                self.assertEqual(result.error.code, "installer_selection_mismatch", result)
                self.assertEqual(result.destination.executable, self.natives[provider])
                self.assertEqual(result.selected.executable, other)

    async def test_a_foreign_junction_runs_nothing(self):
        import _winapi

        outside = self.root / "outside"
        outside.mkdir()
        os.rmdir(self.bin)
        _winapi.CreateJunction(str(outside), str(self.bin))
        self.offer("codex")
        result = await self.install("codex")
        self.assertEqual(result.error.code, "installer_verification_failed", result)
        self.assertEqual(self.powershell_calls(), [])

    async def test_busy_cancel_and_deadline_stop_the_tree_and_a_retry_works(self):
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                folder = self.pause(provider)
                task = asyncio.create_task(self.install(provider))
                child = await self.paused_child(folder)
                self.assertEqual((await self.install(provider)).error.code, "installer_busy")
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task
                await self.assert_stopped(folder, child)
                task = asyncio.create_task(self.install(provider, deadline=8))
                child = await self.paused_child(folder)
                expired = await task
                self.assertEqual(expired.error.code, "timeout", expired)
                await self.assert_stopped(folder, child)
                self.offer(provider)
                self.assertEqual((await self.install(provider)).outcome, "installed")

    async def paused_child(self, folder):
        self.assertTrue(await wait_for_path(folder / "paused", 20))
        child = ProcessHandle(int((folder / "child").read_text()))
        self.addCleanup(child.close)
        return child

    async def assert_stopped(self, folder, child):
        self.assertTrue(await wait_until(child.exited, 10))
        for name in ("child", "paused"):
            (folder / name).unlink()

    async def refused(self, provider, reason):
        inventory = {entry.provider: entry for entry in await self.client.list_providers(operation="auth")}
        self.assertEqual(inventory[provider].installer.reason, reason)
        result = await self.install(provider)
        self.assertEqual((result.error.code, result.error.reason), ("installer_unavailable", reason), result)
        self.assertEqual(result.remedy, "manual_install")

    async def test_availability_elevation_and_missing_tools(self):
        inventory = await self.client.list_providers(operation="auth")
        self.assertEqual({entry.provider: entry.installer.source for entry in inventory}, _SOURCES)
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_INSTALL_ELEVATED": "1"}):
            for provider in _PROVIDERS:
                with self.subTest(provider=provider):
                    await self.refused(provider, "elevated_context")
        for provider, tool in (("claude", "cmd.exe"), ("claude", "curl.exe"),
                               ("codex", "powershell.exe"), ("codex", "certutil.exe")):
            with self.subTest(provider=provider, tool=tool):
                marker = self.root / f"{tool}.missing"
                marker.touch()
                await self.refused(provider, "missing_prerequisite")
                marker.unlink()
        self.assertEqual((self.requests, self.powershell_calls()), ([], []))
