"""Regression tests for the native elevated launch interlock."""

import json
import os
import subprocess
import sys
import threading
import unittest
from contextlib import closing
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock, patch

import test_live_run as base

import live_boundary as boundary
import live_native as native

harness = base.live_run


class SyntheticPlan(native.NativePlan):
    """Use a disposable home and managed settings directory."""

    @property
    def managed(self):
        return self.home / "managed"

    def config_dirs(self):
        return (self.managed,), (self.home / "managed.plist",)


@unittest.skipIf(os.name == "nt", "The elevated boundary requires POSIX descriptors")
class NativeInventoryTest(unittest.TestCase):
    def setUp(self):
        root = base.scratch_root(self)
        self.root = root
        self.run = root / "run"
        self.home = root / "home"
        for path in (self.run / "ws", self.run / "tmp", self.run / "home",
                     self.home / ".claude" / "projects", self.home / ".codex"):
            path.mkdir(parents=True)
        self.executable = Path(sys.executable).resolve()
        self.plan = SyntheticPlan("claude", self.run, self.home, self.executable)
        self.plan.credential.write_bytes(b"synthetic credential")
        self.plan.credential.chmod(0o600)

    def test_inventory_allows_exact_auth_and_config_and_only_reserved_state(self):
        config = self.home / ".claude.json"
        config.write_bytes(b"{}")
        state = self.plan.state()
        self.addCleanup(state.close, cleanup=True)
        state.allocate()
        inventory = self.plan.inventory(
            (self.plan.store,), state.paths, (self.plan.credential,), signed_in=True,
        )
        self.assertEqual(inventory.config_reads, (config,))
        self.assertEqual(inventory.auth, (self.plan.credential,))
        self.assertEqual(inventory.state_roots, (self.plan.store / "projects" / state.paths[0].name,))
        profile = self.root / "profile.sb"
        argv = boundary.wrapped_command(
            profile, [str(self.executable), "-I"], inventory, port=49152, startup=True,
        )
        definitions = dict(arg.split("=", 1) for arg in argv[4:] if arg.startswith("PATH"))
        lines = profile.read_text().splitlines()

        def grants(path):
            params = {name for name, value in definitions.items() if value == str(path)}
            return [line for line in lines if any(f'"{name}"' in line for name in params)]

        for path in (config, self.plan.credential):
            self.assertTrue(any("allow file-read* (literal" in line for line in grants(path)))
            self.assertTrue(any("deny file-write*" in line for line in grants(path)))
            self.assertFalse(any("allow" in line and "file-write" in line for line in grants(path)))
        store_grants = grants(self.plan.store)
        self.assertEqual(len(store_grants), 1)
        self.assertIn("file-read-metadata", store_grants[0])
        self.assertTrue(any("allow file-read* file-write* (subpath" in line
                            for line in grants(state.paths[0])))
        self.assertTrue(all(any("deny file-read* file-write*" in line for line in grants(path))
                            for path in inventory.keychains))
        self.assertFalse(any("mach-lookup" in line for line in lines))
        with self.assertRaisesRegex(boundary.BoundaryError, "outside the claimed store"):
            replace(inventory, state_store=self.home / ".codex").validate()

    def test_config_guard_covers_new_config_layers_and_never_opens_auth(self):
        plan = self.plan

        def check_change(path, change):
            guard = harness.ConfigGuard(self.run / "ws", {"HOME": str(self.home)})
            guard.paths = plan.config_paths()
            guard.extra_snapshot = plan.snapshot
            real_open = os.open

            def check_open(name, *args, **kwargs):
                self.assertNotEqual(name, plan.credential)
                return real_open(name, *args, **kwargs)

            with patch.object(os, "open", side_effect=check_open), guard:
                change(path)
            self.assertFalse(guard.unchanged)

        settings = self.run / "ws" / ".claude" / "settings.local.json"
        settings.parent.mkdir()
        check_change(settings, lambda path: path.write_text("{}"))
        check_change(plan.managed, Path.mkdir)
        check_change(plan.credential, lambda path: path.chmod(0o400))

    def test_backend_distinguishes_keychain_file_missing_and_codex_auto(self):
        with patch.object(native, "keychain_item", return_value=True) as lookup:
            self.assertEqual(self.plan.backend(), "keychain")
            lookup.assert_called_once_with(b"Claude Code-credentials")
        with patch.object(native, "keychain_item", return_value=False):
            self.assertEqual(self.plan.backend(), "file")
            self.plan.credential.unlink()
            self.assertEqual(self.plan.backend(), "missing")
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        codex.credential.write_bytes(b"synthetic credential")
        codex.credential.chmod(0o600)
        config = codex.store / "config.toml"
        for mode, backend, item in (("auto", "unknown", False), ("keyring", "keychain", True),
                                    ("auto", "keychain", True), ("file", "file", False)):
            config.write_text(f'cli_auth_credentials_store = "{mode}"\n')
            with patch.object(native, "keychain_item", return_value=item) as lookup:
                self.assertEqual(codex.backend(), backend)
                if mode != "file":
                    service, account = lookup.call_args.args
                    self.assertEqual(service, b"Codex Auth")
                    self.assertRegex(account, rb"^cli\|[a-f0-9]{16}$")
                else:
                    lookup.assert_not_called()
        self.assertIsNone(codex.state())
        self.assertEqual({entry.name for entry in codex.store.iterdir()}, {"config.toml", "auth.json"})

    def test_codex_profile_confines_shared_state_and_leaves_auth_config_read_only(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        config = codex.store / "config.toml"
        config.touch()
        codex.credential.touch()
        ipc = ("com.apple.securityd", "com.apple.trustd.agent")
        for auth in ((), (codex.credential,)):
            inventory = codex.inventory((codex.store,), auth=auth, signed_in=True, ipc=ipc)
            self.assertEqual(inventory.config_reads, (config,))
            self.assertEqual(set(inventory.shared_state), {codex.store / name for name in native.CODEX_DIRS})
            self.assertIn(codex.store / "state_5.sqlite-wal", inventory.state_files)
            self.assertNotIn(codex.credential, inventory.state_files)
            self.assertNotIn(config, inventory.state_files)
            profile = self.root / ("file.sb" if auth else "keychain.sb")
            args = boundary.wrapped_command(
                profile, [str(self.executable)], inventory, port=49152, startup=True,
            )
            text = profile.read_text()
            self.assertEqual(text.count("(allow mach-lookup"), len(ipc))
            for name in ipc:
                self.assertIn(f'(allow mach-lookup (global-name "{name}"))', text)
            for path in (codex.store, config, codex.credential):
                keys = [arg.split("=")[0] for arg in args if arg.startswith("PATH") and arg.endswith(f"={path}")]
                self.assertFalse(any("allow file-read* file-write*" in line and any(
                    f'"{key}"' in line for key in keys
                ) for line in text.splitlines()))

    def test_keychain_probe_does_not_request_password_data(self):
        sec, cf = Mock(), Mock()
        sec.SecKeychainGetUserInteractionAllowed.return_value = 0
        sec.SecKeychainSetUserInteractionAllowed.return_value = 0
        sec.SecKeychainFindGenericPassword.return_value = -25300
        with patch.object(native.ctypes, "CDLL", side_effect=(sec, cf)):
            self.assertFalse(native.keychain_item(b"fixture"))
        args = sec.SecKeychainFindGenericPassword.call_args.args
        self.assertEqual(args[2], b"fixture")
        self.assertEqual(args[5:7], (None, None))
        self.assertEqual(sec.SecKeychainSetUserInteractionAllowed.call_args_list[0].args, (0,))

    def test_ipc_measurement_requires_exact_pid_and_service(self):
        data = (
            b"Sandbox: cli(123) deny(1) mach-lookup com.apple.securityd\n"
            b"Sandbox: cli(123) deny(1) mach-lookup com.apple.trustd.agent\n"
            b"Sandbox: cli(1123) deny(1) mach-lookup com.apple.unrelated\n"
        )
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0, data)) as proc:
            self.assertEqual(native.observe_ipc(123), {"com.apple.securityd", "com.apple.trustd.agent"})
            self.assertIn("(123) deny(", " ".join(proc.call_args.args[0]))
        self.assertEqual(native.denied_ipc(data, 1123), set())

    def test_state_cleanup_after_partial_allocation_preserves_preexisting_directory(self):
        first, second = self.plan.store / "projects" / "first", self.plan.store / "projects" / "second"
        second.mkdir()
        (second / "unrelated.jsonl").write_text("protected")
        state = native.StateReservation((first, second))
        try:
            with self.assertRaises(FileExistsError):
                state.allocate()
            (first / "partial").touch()
        finally:
            state.close(cleanup=True)
        self.assertFalse(first.exists())
        self.assertEqual((second / "unrelated.jsonl").read_text(), "protected")

    def test_state_cleanup_refuses_substituted_identity(self):
        path = self.plan.state().paths[0]
        state = native.StateReservation((path,))
        state.allocate()
        path.rename(path.with_suffix(".original"))
        path.mkdir(mode=0o700)
        with self.assertRaises(boundary.BoundaryError):
            state.close(cleanup=True)
        self.assertTrue(path.is_dir())

    def test_provider_flags_and_proxy_are_derived_from_the_row(self):
        with patch.dict(os.environ, {"ANTHROPIC_API_KEY": "fixture", "NO_PROXY": "*",
                                     "https_proxy": "unexpected", "CODEX_HOME": "/unexpected"}):
            env = self.plan.environment(12345, native=True)
        self.assertEqual(env["HOME"], str(self.home))
        self.assertEqual(env["HTTP_PROXY"], env["HTTPS_PROXY"])
        self.assertEqual({env[name] for name in ("TMPDIR", "TMP", "TEMP")}, {str(self.run / "tmp")})
        self.assertFalse({"ANTHROPIC_API_KEY", "NO_PROXY", "https_proxy", "CODEX_HOME"} & env.keys())
        self.assertEqual(native.HOSTS, {"claude": ("api.anthropic.com",), "codex": ("chatgpt.com",)})
        flags = [*native.CLAUDE_SDK_ARGS, "--permission-mode", "auto", "--model", "haiku"]
        self.assertTrue(self.plan.permits(flags, "session", "C-A"))
        self.assertFalse(self.plan.permits(flags, "session", "C-F"))
        self.assertFalse(self.plan.permits(flags + ["--settings", "foreign"], "session", "C-A"))
        self.assertIn("--strict-mcp-config", self.plan.argv(flags, "session"))
        self.assertIn("--safe-mode", self.plan.argv(flags, "session"))

    def test_auth_status_requires_existing_first_party_subscription(self):
        payload = {"loggedIn": True, "apiProvider": "firstParty", "authMethod": "claude.ai",
                   "configDirectory": str(self.plan.store), "subscriptionType": "max"}
        self.assertTrue(native.valid_claude_auth(payload, self.plan.store))
        for override in ({"authMethod": "api_key"}, {"loggedIn": False},
                         {"configDirectory": "/unexpected"}, {"apiProvider": "thirdParty"},
                         {"subscriptionType": "team"}, {"subscriptionType": None}):
            self.assertFalse(native.valid_claude_auth(payload | override, self.plan.store))

    def test_proxy_refuses_all_refresh_and_sign_in_targets(self):
        forbidden = ("platform.claude.com", "claude.ai", "auth.openai.com", "chat.openai.com",
                     "mcp-proxy.anthropic.com")
        for allowed in native.HOSTS.values():
            with patch.object(boundary, "LocalServer"), patch.object(boundary, "public_route") as resolve:
                proxy = boundary.ConnectProxy(allowed)
            for host in forbidden:
                header = f"CONNECT {host}:443 HTTP/1.1\r\n\r\n".encode()
                client = Mock(recv=Mock(side_effect=[bytes([byte]) for byte in header]))
                proxy._tunnel(client, Mock())
                client.sendall.assert_called_once_with(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            self.assertEqual(proxy.counts(), {"tunnels": 0, "rejected": len(forbidden)})
            resolve.assert_called_once_with(allowed[0])

    def test_native_keychain_gate_accepts_healthy_login_and_refuses_observed_auth_activity(self):
        healthy = {
            "loggedIn": True, "apiProvider": "firstParty", "authMethod": "claude.ai",
            "configDirectory": str(self.plan.store), "subscriptionType": "max",
        }
        for observation in ("", "Keychain access prompt", "refresh token requested", "fallback login"):
            with self.subTest(observation=observation):
                watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
                watch.native = self.plan
                watch.inventory = self.plan.inventory((self.plan.store,))
                watch.ipc = {"com.apple.securityd"}
                watch.row_blocked = False
                watch._native_sentinel = Mock()
                help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"
                status = json.dumps(healthy | {"diagnostic": observation}).encode()
                self.assertTrue(native.valid_auth("claude", status, self.plan.store))
                watch._probe_call = Mock(side_effect=[(0, help_text), (1, b""), (0, status)])
                try:
                    with patch.object(native, "keychain_item", side_effect=[True, (b"creation", b"modified")]):
                        if observation:
                            with self.assertRaises(native.Unestablished):
                                watch._native_gate()
                        else:
                            watch._native_gate()
                    self.assertEqual(watch.inventory.mach, ("com.apple.securityd",))
                    self.assertEqual(watch.inventory.auth, ())
                    self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list],
                                     ["help", "ipc_probe", "auth"])
                finally:
                    watch.native_state.close(cleanup=True)

    def test_keychain_metadata_change_stops_the_watchdog(self):
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.native = self.plan
        watch.native_state = None
        watch.stopped = threading.Event()
        watch.guard = Mock(matches=Mock(return_value=True))
        watch.keychain_before = (b"creation", b"before")
        with patch.object(native, "keychain_item", return_value=(b"creation", b"after")) as lookup:
            with self.assertRaisesRegex(harness.HarnessError, "Keychain item changed"):
                watch._check_guard()
            lookup.assert_called_once_with(*self.plan.keychain_key(), stamp=True)
        self.assertTrue(watch.stopped.is_set())
        self.assertTrue(watch.config_changed)

    def test_native_gate_refuses_state_collision_before_auth(self):
        self.plan.state().paths[0].mkdir(mode=0o700)
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.native = self.plan
        watch._probe_call = Mock(return_value=(0, " ".join(native.CLAUDE_FLAGS).encode()
                                                 + b" --session-id --model --permission-mode"))
        with patch.object(native, "keychain_item", return_value=False):
            with self.assertRaisesRegex(native.Unestablished, "state could not be reserved"):
                watch._native_gate()
        watch.native_state.close(cleanup=True)
        self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list], ["help"])

    def test_native_inventory_sentinel(self):
        from test_live_modes import require_seatbelt, require_socket

        require_seatbelt(self)
        require_socket(self, ("127.0.0.1", 0))
        state = self.plan.state()
        state.allocate()
        self.addCleanup(state.close, cleanup=True)
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.native = self.plan
        watch.unsettled_groups = False
        watch.ticket = self.root
        watch.inventory = self.plan.inventory((self.plan.store,), state.paths)
        self.assertEqual(type(watch.inventory), boundary.PathInventory)

        def probe(_, kind):
            self.assertEqual(kind, "boundary_probe")
            with closing(boundary.ConnectProxy(())) as proxy:
                argv, reads = watch._sentinel_command(proxy.port)
                command = boundary.wrapped_command(
                    self.root / "profile", argv, watch.inventory, port=proxy.port, reads=reads,
                    startup=False,
                )
                result = subprocess.run(
                    command, cwd=self.run / "ws", env=self.plan.environment(proxy.port),
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=8,
                )
                self.assertEqual(proxy.counts(), {"tunnels": 0, "rejected": 2})
                return result.returncode, result.stdout

        watch._probe_call = probe
        watch._native_sentinel()
        self.assertEqual(list(state.paths[0].iterdir()), [])


if __name__ == "__main__":
    unittest.main()
