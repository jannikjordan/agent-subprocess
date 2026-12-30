"""Exercise installer opt-in and typed outcomes through the public SDK."""

import json
import os
import platform
import sys
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipIf
from unittest.mock import patch
from uuid import UUID

from _repository import CURRENT, OLDER_CORE
from _binaries import fake_core, real_core
from _scenarios import ScopedCoreTestMixin, install_sidecar, read_observations, workspace_directory
from agent_subprocess import Client
from agent_subprocess._codec.errors import WireError
from agent_subprocess._install import availability

_ID = UUID(int=1)
_HELLO = {"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": CURRENT}


class InstallCliTest(ScopedCoreTestMixin, IsolatedAsyncioTestCase):
    def test_a_reason_this_sdk_does_not_know_is_refused(self):
        # An SDK from before a reason, such as `local_only`, fails closed like this.
        facts = {"reason": "a_later_reason", "setup_url": "https://developers.openai.com/codex/cli/",
                 "source": None, "remedy": "manual_install"}
        with self.assertRaises(WireError):
            availability("codex", facts)
        self.assertEqual(availability("codex", {**facts, "reason": "local_only"}).reason, "local_only")

    async def test_package_managed_refusal_has_manual_setup(self):
        setup = "https://developers.openai.com/codex/cli/"
        reason = "package_managed_installation"
        facts = {"reason": reason, "setup_url": setup, "source": None, "remedy": "manual_install"}
        self.assertFalse(availability("codex", facts).available)
        reply, _ = await self.fake_install(CURRENT, {
            "outcome": "error",
            "error": {"code": "installer_unavailable", "reason": reason, "message": "Use the package manager."},
            "remedy": "manual_install",
            "setup_url": setup,
        })
        self.assertEqual((reply.error.code, reply.error.reason), ("installer_unavailable", reason))
        self.assertEqual((reply.remedy, reply.setup_url), ("manual_install", setup))

    async def fake_install(self, features, result=None, *, provider="codex"):
        with workspace_directory() as path:
            directory = Path(path).resolve()
            executable = directory / ("fake-core" + fake_core().suffix)
            steps = [{"emit": {**_HELLO, "features": features}}]
            if result is not None:
                steps += [
                    {"read_stdin": {"lines": 1}},
                    {"emit": {"type": "finished", "install_cli": {
                        "operation_id": _ID.hex, "provider": provider, **result,
                    }}},
                ]
            steps.append({"read_stdin": {}})
            install_sidecar(fake_core(), executable, {"stdin": "on_demand", "steps": steps}, "wire.jsonl")
            async with self.core_scope():
                with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(executable)}):
                    with patch("agent_subprocess._install.uuid4", return_value=_ID):
                        reply = await Client().install_cli(provider)
            return reply, read_observations(directory / "wire.jsonl")

    def test_both_recipe_sources_decode_and_no_other(self):
        for provider, host, setup in (
            ("claude", "claude.ai/install.", "https://code.claude.com/docs/en/setup"),
            ("codex", "chatgpt.com/codex/install.", "https://developers.openai.com/codex/cli/"),
        ):
            facts = {"reason": None, "setup_url": setup, "remedy": None}
            for suffix in ("sh", "cmd" if provider == "claude" else "ps1"):
                source = f"https://{host}{suffix}"
                self.assertEqual(availability(provider, {**facts, "source": source}).source, source)
            with self.subTest(provider=provider), self.assertRaises(Exception):
                availability(provider, {**facts, "source": f"https://{host}bat"})

    async def test_windows_install_is_asked_for_only_from_a_core_that_lists_it(self):
        without = tuple(name for name in CURRENT if name != "windows_install")
        for features, opt_in in ((without, None), (CURRENT, True)):
            with self.subTest(features=features):
                _, wire = await self.fake_install(features, {
                    "outcome": "error", "error": {"code": "installer_no_change", "message": "Unchanged."},
                })
                request = next((event for event in wire if event["event"] == "read"), None)
                if opt_in is None:
                    self.assertIsNone(request, "an older core was sent something")
                else:
                    self.assertEqual(json.loads(bytes.fromhex(request["hex"])).get("windows_install"), opt_in)

    async def test_old_core_refuses_before_sending_request(self):
        reply, wire = await self.fake_install(["operation_facts_v1"])
        self.assertEqual((reply.error.code, reply.error.message), ("core_error", OLDER_CORE))
        self.assertFalse(any(event["event"] == "read" for event in wire))

    async def test_success_reports_matching_destination_and_selection(self):
        with workspace_directory() as directory:
            for provider, version in (("codex", "codex-cli 0.179.0"), ("claude", "2.1.353 (Claude Code)")):
                path = Path(directory).resolve() / provider
                artifact = {"executable": str(path), "version": version}
                reply, _ = await self.fake_install(CURRENT, {
                    "outcome": "installed", "destination": artifact, "selected": artifact,
                }, provider=provider)
                self.assertEqual((reply.provider, reply.outcome), (provider, "installed"))
                self.assertEqual(reply.destination, reply.selected)
                self.assertEqual(reply.destination.executable, path)

    async def test_mismatch_and_no_change_are_distinct(self):
        with workspace_directory() as directory:
            root = Path(directory).resolve()
            destination = {"executable": str(root / "installed"), "version": "codex-cli 0.179.0"}
            selected = {"executable": str(root / "selected"), "version": "codex-cli 0.178.0"}
            for code, extras in [
                ("installer_no_change", {}),
                ("installer_selection_mismatch", dict(
                    destination=destination, selected=selected, remedy="use_verified_executable",
                )),
            ]:
                reply, wire = await self.fake_install(CURRENT, {
                    "outcome": "error", "error": {"code": code, "message": "Installer outcome."}, **extras,
                })
                self.assertEqual(reply.error.code, code)
                request = next(event for event in wire if event["event"] == "read")
                self.assertEqual(json.loads(bytes.fromhex(request["hex"]))["type"], "install_cli")
                if extras:
                    self.assertEqual(reply.destination.executable, root / "installed")
                    self.assertEqual(reply.selected.executable, root / "selected")
                    self.assertEqual(reply.remedy, "use_verified_executable")

    async def test_explicit_override_is_refused_by_real_core(self):
        real_core()
        with workspace_directory() as directory:
            path = Path(directory).resolve() / "external"
            client = Client(executables={"codex": path, "claude": path})
            reply = await client.install_cli("claude")
            inventory = await client.list_providers(operation="auth")
        for entry in inventory:
            self.assertEqual(entry.error.code, "cli_missing")
            self.assertEqual(entry.installer.reason, "custom_executable")
            self.assertEqual(entry.installer.remedy, "update_override")
            self.assertFalse(entry.installer.available)
        self.assertEqual(reply.error.code, "installer_unavailable")
        self.assertEqual(reply.error.reason, "custom_executable")
        self.assertEqual(reply.remedy, "update_override")
        self.assertEqual(reply.setup_url, "https://code.claude.com/docs/en/setup")

    @skipIf(sys.platform.startswith("linux") or os.name == "nt", "the Linux and Windows installers can execute")
    async def test_platform_or_home_refusal_exposes_manual_setup(self):
        real_core()
        # A regular macOS arm64 build reaches the home check without an installer fixture.
        reason = ("unsafe_home" if sys.platform == "darwin" and platform.machine() == "arm64"
                  else "unqualified_platform")
        setup_urls = {
            "codex": "https://developers.openai.com/codex/cli/",
            "claude": "https://code.claude.com/docs/en/setup",
        }
        async with self.case_directory() as root:
            with patch.dict(os.environ, {
                "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(root),
                "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS": str(root),
                "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS": str(root),
                "HOME": str(root),
                "USERPROFILE": str(root),
                "PATH": str(root),
            }):
                client = Client()
                inventory = await client.list_providers(operation="auth")
                self.assertEqual({item.provider for item in inventory}, set(setup_urls))
                for item in inventory:
                    with self.subTest(provider=item.provider):
                        self.assertFalse(item.installer.available)
                        self.assertEqual(item.installer.reason, reason)
                        self.assertEqual(item.installer.remedy, "manual_install")
                        self.assertEqual(item.installer.setup_url, setup_urls[item.provider])
                        reply = await client.install_cli(item.provider)
                        self.assertEqual(reply.error.code, "installer_unavailable")
                        self.assertEqual(reply.error.reason, reason)
                        self.assertEqual(reply.remedy, "manual_install")
                        self.assertEqual(reply.setup_url, item.installer.setup_url)

    def test_shared_invalid_installer_results(self):
        from _repository import REPOSITORY
        from agent_subprocess._install import InstallOperation
        from agent_subprocess._codec.errors import WireError

        fixtures = REPOSITORY / "tests/conformance/install-invalid-frames.json"
        # Only the last row is a success that lacks a value. The core's own tests
        # prove that it never builds the others.
        # The executable must be absolute on this host, or the path is refused first.
        rows = json.loads(fixtures.read_text(encoding="utf-8").replace(
            "/home/fixture/codex", Path(os.path.abspath("/home/fixture/codex")).as_posix()))
        for index, result in enumerate(rows):
            with self.subTest(result=result):
                decoder = InstallOperation("codex", 10, False, operation_id=_ID.hex)
                decoder.accept(json.dumps(_HELLO).encode())
                frame = {"type": "finished", "install_cli": {
                    "operation_id": _ID.hex, "provider": "codex", **result,
                }}
                if index < len(rows) - 1:
                    decoder.accept(json.dumps(frame).encode())
                else:
                    with self.assertRaises(WireError):
                        decoder.accept(json.dumps(frame).encode())
