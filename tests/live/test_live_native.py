"""Regression tests for the native elevated launch interlock."""

import io
import json
import os
import runpy
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import closing, nullcontext, redirect_stderr, redirect_stdout, suppress
from dataclasses import replace
from pathlib import Path
from select import select as wait_readable
from unittest.mock import MagicMock, Mock, patch

import test_live_run as base

import live_boundary as boundary
import live_native as native
import live_probe as probe

harness = base.live_run


class SyntheticPlan(native.NativePlan):
    """Use a disposable home and managed settings directory."""

    @property
    def managed(self):
        return self.home / "managed"

    def config_dirs(self):
        return (self.managed,), (self.home / "managed.plist",)


@unittest.skipIf(os.name == "nt", "The elevated boundary requires POSIX descriptors")
class ClaudeProbeDiagnosticTest(unittest.TestCase):
    def test_diagnostic_reports_only_this_probe_and_redacts_private_targets(self):
        script = runpy.run_path(str(base.SCRIPT.with_name("live-claude-probe")))
        window = Mock(marker="probe-fixture", start="start")
        sender = "/System/Library/Extensions/Sandbox.kext/Contents/MacOS/Sandbox"
        prefix = "Sandbox: claude(123) System Policy: deny(1) "
        allowed = "/usr/share/icu/icudt78l.dat"
        denial = prefix + "file-read-metadata " + allowed
        other_known_targets = (
            "/usr/share/icu/icudt79b.dat",
            "/System/Cryptexes/OS",
            "/System/Cryptexes/Rosetta",
            "/dev/dtracehelper",
            "/dev/tty",
            "/private/var/select/sh",
        )

        def kernel(message):
            return {"processID": 0, "senderImagePath": sender, "eventMessage": message}

        private_targets = (
            "/Users/example/private",
            "/System/Library/Caches/x",
            "/usr/share/snmp/x",
            "/usr/share-other/private",
            "/usr/share/../../Users/example/private",
            "/System/Volumes/Data/Users/example/private",
            "/usr/share/icu/standard.dat extra log data",
            "/usr/share/icu/standard.dat",
            "/usr/share/icu/nested/icudt78l.dat",
            "/usr/share/icu/./icudt78l.dat",
            "/System/Cryptexes/OS/x",
            "/dev/tty-other",
        )
        events = [
            kernel(denial),
            {"eventMessage": "probe-fixture:start"},
            kernel(denial.replace("(123)", "(456)")),
            kernel(f"Sandbox: other(456) deny(1) file-read-data /tmp/{denial}"),
            kernel(denial) | {"processID": 123},
            kernel(denial) | {"senderImagePath": "/usr/lib/OtherSender"},
            kernel(denial + "\nextra log data"),
            *(kernel(prefix + "file-read-data " + path) for path in other_known_targets),
            *(kernel(prefix + "file-read-data " + path) for path in private_targets),
            kernel(prefix + "mach-lookup com.example.private"),
            kernel(prefix + "dynamic-code-generation"),
            {"eventMessage": "probe-fixture:end"},
            kernel(denial),
        ]
        output = io.StringIO()
        with patch.object(probe, "log_events", return_value=events) as query, redirect_stdout(output):
            script["show_denials"](window, 123)
        self.assertIn('processID == 0 AND sender == "Sandbox"', query.call_args.args[3])
        self.assertEqual(output.getvalue().splitlines(), [
            f"file-read-metadata {allowed}",
            *(f"file-read-data {path}" for path in other_known_targets),
            *(["file-read-data <redacted>"] * len(private_targets)),
            "mach-lookup <redacted>",
            "dynamic-code-generation",
        ])

    def test_diagnostic_help_uses_the_summary_first_header(self):
        script = str(base.SCRIPT.with_name("live-claude-probe"))
        with (
            patch.object(sys, "argv", [script, "--help"]),
            redirect_stdout(io.StringIO()) as output,
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 0)
        self.assertTrue(output.getvalue().startswith(
            "Diagnose a credential-free Claude help or version probe on a macOS host.\n\nUsage: live-claude-probe"
        ))
        self.assertNotIn("--no-sandbox", output.getvalue())

    def test_diagnostic_rejects_an_unsandboxed_run(self):
        script = str(base.SCRIPT.with_name("live-claude-probe"))
        with (
            patch.object(sys, "argv", [script, "help", "--no-sandbox"]),
            patch.object(native, "native_binary") as find_binary,
            redirect_stderr(io.StringIO()),
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 2)
        find_binary.assert_not_called()

    def test_diagnostic_compares_modes_and_closes_each_proxy(self):
        script = str(base.SCRIPT.with_name("live-claude-probe"))
        executable = Path(sys.executable).resolve()
        command = [str(executable), "-I", "-B", "-c",
                   "import sys; print('help'); print('private stderr', file=sys.stderr)"]
        server = Mock(server_address=(boundary.LOOPBACK, 49152))
        server.close.return_value = True
        window = Mock(marker="probe-fixture", start="start")
        events = [{"eventMessage": f"probe-fixture:{edge}"} for edge in ("start", "end")]
        output = io.StringIO()

        def fake_sandbox(_profile, argv, _inventory, **_options):
            return boundary.acknowledged_command(argv)

        with (
            patch.object(sys, "argv", [script, "help", "--all"]),
            patch.object(native, "native_binary", return_value=executable),
            patch.object(native.NativePlan, "argv", return_value=command),
            patch.object(native, "begin_ipc", return_value=window),
            patch.object(probe, "log_events", return_value=events),
            patch.object(boundary, "LocalServer", return_value=server) as listener,
            patch.object(boundary, "wrapped_command", side_effect=fake_sandbox) as wrap,
            patch.object(subprocess, "Popen", wraps=subprocess.Popen) as spawn,
            redirect_stdout(output),
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 0)
        self.assertEqual(listener.call_count, 2)
        self.assertTrue(all(call.args[0] == (boundary.LOOPBACK, 0) for call in listener.call_args_list))
        self.assertEqual(server.close.call_count, 2)
        self.assertEqual(wrap.call_count, 2)
        self.assertTrue(all(call.kwargs == {"port": server.server_address[1], "startup": True}
                            for call in wrap.call_args_list))
        self.assertEqual(spawn.call_count, 2)
        self.assertTrue(all(call.args[0] == boundary.acknowledged_command(command) for call in spawn.call_args_list))
        baseline, bare = [call.kwargs["env"] for call in spawn.call_args_list]
        self.assertEqual(baseline["HTTPS_PROXY"], "http://127.0.0.1:49152")
        self.assertEqual(set(bare), {"HOME", "PATH", "TMPDIR", "LIVE_START_FD"})
        self.assertEqual(output.getvalue(), "".join(
            f"mode={mode}\nexit code=0\nstdout bytes=5\n" for mode in ("baseline", "bare-env")
        ))


@unittest.skipIf(os.name == "nt", "The elevated boundary requires POSIX descriptors")
class NativeInventoryTest(unittest.TestCase):
    def setUp(self):
        root = base.scratch_root(self)
        self.root = root
        self.run = root / "run"
        self.home = root / "home"
        # parents=True would create the intermediate folders from the umask. The harness refuses
        # group-writable state parents, so name each one with a private mode (a login umask may be 002).
        for path in (self.run, self.run / "ws", self.run / "tmp", self.run / "home", self.home,
                     self.home / ".claude", self.home / ".claude" / "projects", self.home / ".codex"):
            path.mkdir(mode=0o700)
        self.executable = Path(sys.executable).resolve()
        self.plan = SyntheticPlan("claude", self.run, self.home, self.executable)
        self.plan.credential.write_bytes(b"synthetic credential")
        self.plan.credential.chmod(0o600)

    def test_codex_npm_shim_resolves_only_arm64_payload(self):
        shim = self.root / "bin" / "codex.js"
        shim.parent.mkdir()
        shim.touch()
        payload = (self.root / "node_modules" / "@openai" / "codex-darwin-arm64"
                   / "vendor" / "aarch64-apple-darwin" / "bin" / "codex")
        payload.parent.mkdir(parents=True)
        payload.write_bytes(b"\xcf\xfa\xed\xfe")
        payload.chmod(0o700)

        with patch.object(native.shutil, "which", return_value=str(shim)):
            with patch.object(native.platform, "machine", return_value="arm64"):
                self.assertEqual(native.native_binary("codex"), payload)
            with patch.object(native.platform, "machine", return_value="x86_64"):
                with self.assertRaisesRegex(native.Unestablished, "architecture is unsupported"):
                    native.native_binary("codex")

    def test_native_claude_profiles_grant_only_icu_data_and_metadata(self):
        executable = self.home / ".local/share/claude/versions/2.1.345"
        executable.parent.mkdir(parents=True)
        executable.write_bytes(b"\xcf\xfa\xed\xfe")
        executable.chmod(0o700)
        shim = self.home / ".local/bin/claude"
        shim.parent.mkdir()
        shim.symlink_to(executable)
        with patch.object(native.shutil, "which", return_value=str(shim)):
            plan = replace(self.plan, executable=native.native_binary("claude"))
        self.assertEqual(plan.executable, executable)

        grant = '(allow file-read-metadata file-read-data (subpath "/usr/share/icu"))'
        for kind, args in (
            ("help", ["--help"]), ("version", ["--version"]), ("session", native.CLAUDE_SDK_ARGS),
        ):
            with self.subTest(kind=kind):
                profile = self.root / f"{kind}.sb"
                auth = (plan.credential,) if kind == "session" else ()
                inventory = plan.inventory((plan.store,), auth=auth, signed_in=bool(auth))
                boundary.wrapped_command(
                    profile, plan.argv(args, kind), inventory, port=49152, startup=True,
                )
                rules = [line for line in profile.read_text().splitlines() if '"/usr/share/icu"' in line]
                self.assertEqual(rules, [grant])

        profile = self.root / "helper.sb"
        boundary.wrapped_command(
            profile, [str(self.executable)], plan.inventory((plan.store,)), port=49152, startup=True,
        )
        self.assertNotIn('"/usr/share/icu"', profile.read_text())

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

    def test_codex_rule_layers_are_guarded_and_refuse_allow_or_unknown_policy(self):
        codex = replace(self.plan, provider="codex")
        for root in (codex.store, codex.managed, self.run / ".codex", self.run / "ws" / ".codex"):
            rules = root / "rules"
            rules.mkdir(parents=True)
            rule = rules / "default.rules"
            rule.write_text('prefix_rule(pattern=["fixture"], decision="allow")')
            with self.assertRaisesRegex(native.Unestablished, "allow rule is present"):
                codex.rule_snapshot()
            rule.unlink()
            self.assertIn(rules, codex.inventory(()).config)
        guard = harness.ConfigGuard(self.run / "ws", {"HOME": str(self.home)})
        guard.rule_snapshot = codex.rule_snapshot
        with self.assertRaisesRegex(native.RuleGate, "rule layers changed"), guard:
            rule.write_text('prefix_rule(pattern=["fixture"], decision="prompt")')
        rule.write_text('load("fixture.rules", "decision")')
        with self.assertRaisesRegex(native.Unestablished, "layers could not be inventoried"):
            codex.rule_snapshot()
        rule.unlink()
        (codex.store / "config.toml").write_text('rule_files = ["elsewhere.rules"]')
        with self.assertRaisesRegex(native.Unestablished, "rule reference is unverified"):
            codex.rule_snapshot()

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

    def test_codex_guard_refuses_config_created_in_working_directory(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        config = self.run / "ws" / "config.toml"
        guard = harness.ConfigGuard(self.run / "ws", {"HOME": str(self.home)})
        guard.paths = codex.config_paths()
        guard.extra_snapshot = codex.snapshot
        with guard:
            config.write_text('model_provider = "unexpected"\n')
        self.assertFalse(guard.unchanged)
        profile = self.root / "cwd-config.sb"
        args = boundary.wrapped_command(
            profile, [str(self.executable)], codex.inventory((codex.store,)), port=49152,
        )
        selectors = [arg.split("=")[0] for arg in args if arg.startswith("PATH") and arg.endswith(f"={config}")]
        self.assertTrue(any(f'(deny file-write* (subpath (param "{param}")))' in profile.read_text()
                            for param in selectors))

    def test_codex_installation_id_must_exist_and_match_its_digest(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        path = codex.store / "installation_id"
        with self.assertRaisesRegex(native.Unestablished, "installation ID is unavailable"):
            codex.guarded_paths()
        with self.assertRaisesRegex(native.Unestablished, "installation ID is unavailable"):
            codex.inventory((codex.store,), signed_in=True)
        self.assertFalse(path.exists())
        self.assertIsNone(codex.inventory((codex.store,)).installation_id)

        value = b"12345678-1234-1234-1234-123456789abc"
        path.write_bytes(value)
        guard = harness.ConfigGuard(self.run / "ws", {"HOME": str(self.home)})
        guard.paths = codex.guarded_paths()
        guard.extra_snapshot = codex.snapshot
        with guard:
            path.write_bytes(value)
            self.assertTrue(guard.matches())
            original = path.stat()
            path.write_bytes(value[:-1] + b"d")
            os.utime(path, ns=(original.st_atime_ns, original.st_mtime_ns))
            self.assertFalse(guard.matches())
        self.assertFalse(guard.unchanged)

    def test_codex_refuses_invalid_installation_id_before_granting_writes(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        path = codex.store / "installation_id"
        for value in (b"", b"invalid\n", b"\xff", b"12345678-1234-1234-1234-123456789abc" + b" " * 100):
            path.write_bytes(value)
            with self.assertRaisesRegex(native.Unestablished, "installation ID is invalid"):
                codex.guarded_paths()
            with self.assertRaises(native.Unestablished):
                codex.inventory((codex.store,), signed_in=True)
            self.assertEqual(path.read_bytes(), value)

    def test_codex_shared_state_refuses_nested_hard_links(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        (codex.store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
        external = self.root / "external"
        external.write_bytes(b"outside the store")
        inventory = codex.inventory((codex.store,), signed_in=True)
        for directory in ("sessions", "archived_sessions"):
            nested = codex.store / directory / "nested"
            nested.mkdir(parents=True)
            link = nested / "alias"
            link.hardlink_to(external)
            with self.assertRaises(boundary.BoundaryError):
                inventory.validate()
            self.assertEqual(external.read_bytes(), b"outside the store")
            link.unlink()

    def assert_installation_id_grants(self, text, argv, path):
        params = {arg.split("=", 1)[0] for arg in argv if arg.startswith("PATH") and arg.endswith(f"={path}")}
        lines = {line for line in text.splitlines() if any(f'"{param}"' in line for param in params)}
        self.assertEqual({line.split(' (literal ')[0] for line in lines}, {
            "(allow file-read*", "(allow file-write-data", "(deny file-write-create file-write-unlink",
        })

    def test_codex_profile_confines_shared_state_and_leaves_auth_config_read_only(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        config = codex.store / "config.toml"
        config.touch()
        codex.credential.touch()
        installation_id = codex.store / "installation_id"
        installation_id.write_text("12345678-1234-1234-1234-123456789abc")
        for name in ("state_99.sqlite", "logs_2.sqlite", "goals_99.sqlite", "memories_v2_1.sqlite", "thread_history_1.sqlite"):
            (codex.store / name).touch()
        ipc = ("com.apple.securityd", "com.apple.trustd.agent")
        for auth in ((), (codex.credential,)):
            inventory = codex.inventory((codex.store,), auth=auth, signed_in=True, ipc=ipc)
            self.assertEqual(inventory.config_reads, (config,))
            self.assertEqual(set(inventory.shared_state), {codex.store / name for name in native.CODEX_DIRS})
            required = ("state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite")
            self.assertEqual({path.name for path in inventory.state_files}, {
                "session_index.jsonl", *(f"{name}{suffix}" for name in required for suffix in ("", "-wal", "-shm", "-journal")),
            })
            profile = self.root / ("file.sb" if auth else "keychain.sb")
            args = boundary.wrapped_command(
                profile, [str(self.executable)], inventory, port=49152, startup=True,
            )
            text = profile.read_text()
            self.assert_installation_id_grants(text, args, installation_id)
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
        events = [{"eventMessage": message} for message in (
            "fixture:start",
            "Sandbox: cli(123) deny(1) mach-lookup com.apple.securityd",
            "Sandbox: cli(123) deny(1) mach-lookup com.apple.trustd.agent",
            "Sandbox: cli(1123) deny(1) mach-lookup com.apple.SecurityServer",
            "fixture:end",
            "Sandbox: cli(123) deny(1) mach-lookup com.apple.SecurityServer",
        )]
        self.assertEqual(probe.ipc_from_events(events, "fixture", 123, False),
                         (["com.apple.securityd", "com.apple.trustd.agent"], False))
        with self.assertRaises(ValueError):
            probe.ipc_from_events(events[:4], "fixture", 123, False)

    def test_ipc_query_collects_provider_refresh_and_kernel_denial(self):
        source = """
import json, sys
start = sys.argv[sys.argv.index("--start") + 1]
end = sys.argv[sys.argv.index("--end") + 1]
assert (start, end) == ("2026-12-11 13:01:00", "2026-12-11 13:02:00")
assert "--loss" in sys.argv
assert "--process" not in sys.argv
predicate = sys.argv[sys.argv.index("--predicate") + 1]
assert "(456) deny(" in predicate and 'process IN {' in predicate
print(json.dumps({"eventMessage": "fixture:start"}))
print(json.dumps({"eventMessage": "Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"}))
if "processID == 456" in predicate:
    print(json.dumps({"processID": 456, "eventMessage": "Refreshing token"}))
print(json.dumps({"eventMessage": "fixture:end"}))
print(json.dumps({"finished": 1}))
"""
        start, end = "2026-12-11 13:01:00", "2026-12-11 13:02:00"
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", source)):
            self.assertEqual(probe.ipc(start, end, "fixture", 456, True), (["com.apple.securityd"], True))
        refused = source.replace('    print(json.dumps({"processID": 456, "eventMessage": "Refreshing token"}))',
                                 "    sys.exit(1)")
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", refused)):
            with self.assertRaisesRegex(ValueError, "unavailable"):
                probe.ipc(start, end, "fixture", 456, True)
            self.assertEqual(probe.ipc(start, end, "fixture", 456, True, provider_trace=True),
                             (["com.apple.securityd"], False))
        empty = source.replace('print(json.dumps({"processID": 456, "eventMessage": "Refreshing token"}))', "pass")
        elapsed = 0.0

        def finish_wait(_seconds):
            nonlocal elapsed
            elapsed += probe.IPC_QUERY_SECONDS

        for log in (empty, source.replace("Refreshing token", "thread/start completed"),
                    source.replace("Refreshing token", "log text quotes 'account/read'")):
            with (
                patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", log)),
                patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=finish_wait)),
            ):
                with self.assertRaisesRegex(ValueError, "auth diagnostic channel"):
                    probe.ipc(start, end, "fixture", 456, True)
                self.assertEqual(probe.ipc(start, end, "fixture", 456, True, provider_trace=True),
                                 (["com.apple.securityd"], False))
        healthy = source.replace("Refreshing token", "authentication status")
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", healthy)):
            self.assertEqual(probe.ipc(start, end, "fixture", 456, True), (["com.apple.securityd"], False))

    def test_account_probe_grants_no_diagnostic_writes(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        codex.credential.touch()
        installation_id = codex.store / "installation_id"
        installation_id.write_text("12345678-1234-1234-1234-123456789abc")
        scratch = self.run / "tmp" / "account-fixture"
        scratch.mkdir(mode=0o700)
        signed_in = codex.inventory((codex.store,), auth=(codex.credential,), signed_in=True)
        boot_files = tuple(scratch / name for name in boundary.CODEX_BOOT_FILES)
        inventory = replace(signed_in, probe_scratch=scratch, shared_state=(), state_files=())
        profile = self.root / "probe.sb"
        command = boundary.wrapped_command(profile, [str(self.executable)], inventory, port=49152)
        text = profile.read_text()
        self.assert_installation_id_grants(text, command, installation_id)
        writes = [line for line in text.splitlines() if "allow" in line and "file-write*" in line]
        params = dict(arg.split("=", 1) for arg in command if arg.startswith("PATH"))
        self.assertEqual({params[line.split('"')[1]] for line in writes}, set(map(str, boot_files)))
        self.assertTrue(all("(literal " in line for line in writes))
        self.assertIn(f'sqlite_home="{scratch}"', codex.account_argv("file", scratch))
        self.assertIn(f'log_dir="{scratch / "disabled-logs"}"', codex.account_argv("file", scratch))
        with self.assertRaises(boundary.BoundaryError):
            replace(inventory, state_files=(codex.store / "state_5.sqlite",)).validate()
        with self.assertRaises(boundary.BoundaryError):
            replace(inventory, installation_id=codex.credential).validate()
        boot_files[0].touch()
        with self.assertRaises(boundary.BoundaryError):
            inventory.validate()
        boot_files[0].unlink()
        installation_id.unlink()
        with self.assertRaises(boundary.BoundaryError):
            inventory.validate()

    def test_ipc_window_catches_an_early_helper_prompt_with_a_distinct_pid(self):
        events = [
            {"eventMessage": "fixture:start", "timestamp": "2026-12-11 13:01:00"},
            {"eventMessage": "Showing authorization dialog", "processID": 450,
             "processImagePath": "/usr/libexec/SecurityAgent", "timestamp": "2026-12-11 13:01:01"},
            {"eventMessage": "Quoted Sandbox: securityd(451) deny(1) mach-lookup com.apple.securityd"},
            {"eventMessage": "fixture:end", "timestamp": "2026-12-11 13:10:00"},
        ]
        self.assertEqual(probe.ipc_from_events(events, "fixture", 123, True, provider_trace=True), ([], True))
        with self.assertRaises(ValueError):
            probe.ipc_from_events([events[0], {"eventType": "lossEvent"}, events[-1]], "fixture", 123, True,
                                  provider_trace=True)
        events[1]["eventMessage"] = "<private>"
        with self.assertRaises(ValueError):
            probe.ipc_from_events(events, "fixture", 123, True, provider_trace=True)

    def test_probe_argv_selects_the_backend_and_exercises_tls_without_credentials(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        argv = codex.account_argv("keyring")
        self.assertIn('cli_auth_credentials_store="keyring"', argv)
        self.assertNotIn("login", argv)
        for plan in (codex, self.plan):
            tls = plan.tls_argv(12345)
            self.assertEqual(tls[:4], ["/usr/bin/curl", "--disable", "--silent", "--head"])
            self.assertIn("http://127.0.0.1:12345", tls)
            self.assertEqual(tls[-1], f"https://{native.HOSTS[plan.provider][0]}/")
            self.assertNotIn("--insecure", tls)

    def test_codex_launch_controls_cover_signed_in_session_account_and_archive(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        (codex.store / "config.toml").write_text('[mcp_servers.fixture]\ncommand = "test"\n')
        scratch = self.run / "tmp" / "account-fixture"
        for argv in (codex.argv(["app-server"], "session"), codex.account_argv("file", scratch),
                     codex.argv(["--no-daemon", "archive", base.THREAD_ONE], "archive")):
            settings = {arg for flag, arg in zip(argv, argv[1:]) if flag == "-c"}
            self.assertTrue({
                "check_for_update_on_startup=false", "features.hooks=false", "features.apps=false",
                "features.plugins=false", "features.goals=false", "features.memories=false",
                'mcp_servers."fixture".enabled=false', "analytics.enabled=false", "notify=[]",
            } <= settings)

    def test_account_probe_rejects_valid_reply_followed_by_failed_exit(self):
        source = """
import json, sys
print(json.dumps({"id": json.loads(input())["id"], "result": {}}), flush=True)
assert json.loads(input())["method"] == "initialized"
request = json.loads(input())
print(json.dumps({"target": "codex_app_server::message_processor", "level": "TRACE", "fields": {
    "message": "app-server request: account/read", "connection_id": "ConnectionId(1)", "request_id": "Integer(2)",
}}), file=sys.stderr, flush=True)
print(json.dumps({"id": request["id"], "result": {
    "requiresOpenaiAuth": True, "account": {"type": "chatgpt"},
}}), flush=True)
assert sys.stdin.read() == ""
sys.exit(42)
"""
        result = subprocess.run(
            [sys.executable, "-I", "-B", str(native.PROBE_SCRIPT), sys.executable, "-c", source],
            capture_output=True, timeout=4,
        )
        self.assertEqual(result.returncode, 125)
        self.assertEqual((result.stdout, result.stderr), (b"", b""))

    def test_account_trace_requires_structured_witness_and_keeps_credentials_private(self):
        source = """
import hashlib, json, sys
mode = sys.argv[1]
key = hashlib.sha256(b"synthetic trace credential").hexdigest()
print(json.dumps({"id": json.loads(input())["id"], "result": {}}), flush=True)
assert json.loads(input())["method"] == "initialized"
request = json.loads(input())
if mode != "empty":
    message = 'quoted "account/read" in an unrelated event' if mode == "quoted" else "app-server request: account/read"
    print(json.dumps({"target": "codex_app_server::message_processor", "level": "TRACE", "fields": {
        "message": message, "connection_id": "ConnectionId(1)", "request_id": "Integer(2)", "secret": key,
    }}), file=sys.stderr, flush=True)
if mode == "refresh":
    print(json.dumps({"target": "codex_login::auth::manager", "level": "INFO",
                      "fields": {"message": "Refreshing token", "secret": key}}), file=sys.stderr, flush=True)
print(json.dumps({"id": request["id"], "result": {
    "requiresOpenaiAuth": True, "account": {"type": "chatgpt"},
}}), flush=True)
assert sys.stdin.read() == ""
"""
        for mode, verdict in (("empty", 75), ("quoted", 75), ("refresh", 76), ("healthy", 0)):
            with self.subTest(mode=mode):
                result = subprocess.run(
                    [sys.executable, "-I", "-B", str(native.PROBE_SCRIPT), sys.executable, "-c", source, mode],
                    capture_output=True, timeout=4, cwd=self.run / "ws",
                )
                self.assertEqual(result.returncode, verdict)
                self.assertEqual((result.stdout, result.stderr), (b"", b""))
                self.assertEqual(list((self.run / "ws").iterdir()), [])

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
        system_security = Path("/usr/bin/security")
        security = self.root / "security"
        security.touch()
        build_inventory = self.plan.inventory

        def inventory_with_fixture_security(*args, **kwargs):
            inventory = build_inventory(*args, **kwargs)
            runtime = tuple(security if path == system_security else path for path in inventory.runtime)
            return replace(inventory, runtime=runtime)

        self.enterContext(patch.object(self.plan, "inventory", side_effect=inventory_with_fixture_security))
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
                watch._probe_call = Mock(side_effect=[(0, help_text), (1, b""), (0, b""), (0, status)])
                try:
                    with patch.object(native, "keychain_item", side_effect=[True, (b"creation", b"modified")]):
                        if observation:
                            with self.assertRaisesRegex(native.Unestablished, "subscription login was not attested"):
                                watch._native_gate()
                        else:
                            watch._native_gate()
                    self.assertEqual(watch.inventory.mach, ("com.apple.securityd",))
                    self.assertEqual(watch.inventory.auth, ())
                    self.assertIn(security, watch.inventory.runtime)
                    self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list],
                                     ["help", "ipc_probe", "tls_probe", "auth"])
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
        watch.row_blocked = False
        help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"
        watch._probe_call = Mock(side_effect=[(0, help_text), (1, b""), (0, b"")])
        with patch.object(native, "keychain_item", return_value=False):
            with self.assertRaisesRegex(native.Unestablished, "state could not be reserved"):
                watch._native_gate()
        watch.native_state.close(cleanup=True)
        self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list],
                         ["help", "ipc_probe", "tls_probe"])

    def test_native_gate_requires_tls_evidence_before_auth(self):
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.native = self.plan
        watch.row_blocked = False
        watch.ipc = frozenset()
        help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"
        watch._probe_call = Mock(side_effect=[(0, help_text), (1, b""), (125, b"")])
        with patch.object(native, "keychain_item", return_value=False):
            with self.assertRaisesRegex(native.Unestablished, "TLS probe failed"):
                watch._native_gate()
        self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list],
                         ["help", "ipc_probe", "tls_probe"])

    def test_native_preflight_budgets_provider_and_audit_separately(self):
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.native = self.plan
        watch.deadline = 22
        watch.campaign_deadline = watch.deadline + harness.WATCHDOG_SETTLE_SECONDS
        watch.stopped = threading.Event()
        watch.unsettled_groups = watch.archive_only = False
        watch.row_blocked = watch.trace = None
        watch.inventory = self.plan.inventory(())
        watch.hosts = watch.reads = watch.argv = ()
        watch.ipc = frozenset()
        watch.liveness = 0
        watch.ticket = self.root
        watch.lock = threading.Lock()
        watch._admitting = Mock(return_value=True)
        watch._check_guard = Mock()
        watch._reserve = Mock(return_value={})
        watch._record = Mock()
        elapsed = 0
        timers = []

        def timer(delay, callback):
            entry = Mock(deadline=elapsed + delay, callback=callback, active=False)
            entry.start.side_effect = lambda: setattr(entry, "active", True)
            entry.cancel.side_effect = lambda: setattr(entry, "active", False)
            timers.append(entry)
            return entry

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds
            for entry in timers:
                if entry.active and elapsed >= entry.deadline:
                    entry.callback()
                    entry.active = False

        def audit(window, _pid, **_kwargs):
            advance(10)
            self.assertFalse(watch.stopped.is_set())
            self.assertEqual(window.deadline, watch.campaign_deadline)
            return frozenset(), False

        proxy = Mock(port=12345, join=Mock(return_value=True), counts=Mock(return_value={"tunnels": 1, "rejected": 0}))
        group = Mock(startup="acknowledged", provider_pid=456)
        group.result.side_effect = lambda *_: advance(7) or 0
        with (
            patch.object(harness, "time", Mock(monotonic=lambda: elapsed)),
            patch.object(boundary, "time", Mock(monotonic=lambda: elapsed)),
            patch.object(harness.threading, "Timer", side_effect=timer),
            patch.object(boundary, "ConnectProxy", return_value=proxy),
            patch.object(boundary, "wrapped_command"),
            patch.object(boundary, "ProviderGroup", return_value=group),
            patch.object(native.IpcWindow, "emit"),
            patch.object(native, "observe_ipc", side_effect=audit),
        ):
            self.assertEqual(watch._probe_call([], "tls_probe"), (0, b""))
        self.assertEqual(elapsed, 17)
        self.assertEqual([entry.deadline for entry in timers], [16])

    def test_native_session_evidence_survives_the_work_cutoff(self):
        campaign_deadline = 100
        with patch.object(harness, "control_dir", return_value=self.root):
            launch = harness.ElevatedLaunch(
                Mock(path=self.run), "X-F", campaign_deadline, self.plan.inventory(()),
                None, False, self.executable,
            )
            watch = harness.ElevatedWatchdog(launch.ticket, -1, launch._description())
        now = watch.deadline - 1.5
        watch.native = Mock(
            provider="codex", argv=Mock(return_value=[]), environment=Mock(return_value={}),
        )
        watch._admitting = lambda: now < watch.deadline
        watch._check_guard = Mock()
        watch._reserve = Mock(return_value={"generation": 1})
        watch._record = Mock()
        watch._reconcile_rollouts = Mock(return_value=False)
        proxy = Mock(join=Mock(return_value=True), counts=Mock(return_value={"rejected": 0}))
        group = Mock(startup="acknowledged", provider_pid=456)

        def result(*_args):
            nonlocal now
            now = watch.deadline - 1
            return 0

        def stop(*, deadline):
            nonlocal now
            now += 14
            return True

        def launch_trace(deadline):
            def finish(**_kwargs):
                return 0 if now < deadline else native.TRACE_NO_EOF
            return Mock(finish=Mock(side_effect=finish))

        def audit(window, _pid, **_kwargs):
            nonlocal now
            window.emit("end")
            now += native.IPC_OBSERVATION_SECONDS
            if now > window.deadline:
                raise native.Unestablished("The audit ran out of settlement time.")
            return frozenset(), False

        group.result.side_effect = result
        group.stop.side_effect = stop
        clock = Mock(monotonic=lambda: now)
        with (
            patch.object(harness, "time", clock),
            patch.object(native, "time", clock),
            patch.object(native.subprocess, "run") as logger,
            patch.object(native, "CodexTracePipe", side_effect=launch_trace) as trace,
            patch.object(native, "observe_ipc", side_effect=audit),
            patch.object(boundary, "ConnectProxy", return_value=proxy),
            patch.object(boundary, "ProviderGroup", return_value=group),
            patch.object(boundary, "WireFlow"),
            patch.object(boundary, "wrapped_command"),
        ):
            self.assertEqual(watch._provider(-1, [], [0, 1, 2]), 0)
        self.assertLessEqual(now, campaign_deadline)
        trace.assert_called_once_with(campaign_deadline)
        self.assertEqual([call.kwargs["timeout"] for call in logger.call_args_list], [1.5, 2])
        self.assertEqual(watch._record.call_args.kwargs["auth_trace"], 0)
        self.assertEqual(watch._record.call_args.kwargs["ipc"], [])

    def test_native_readiness_reserves_cleanup_within_the_campaign_deadline(self):
        help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"
        ready_probes = ["help", "ipc_probe", "tls_probe", "boundary_probe", "auth"]
        real_read = os.read

        def read_ready(fd, size):
            # A pipe nobody wrote to must fail the test at once instead of blocking the suite.
            if not wait_readable([fd], [], [], 0)[0]:
                raise AssertionError("the watchdog never wrote the readiness byte")
            return real_read(fd, size)

        for work_budget in (60, 30, 580):
            with self.subTest(work_budget=work_budget):
                now = 100
                campaign_deadline = now + work_budget + harness.WATCHDOG_SETTLE_SECONDS
                with patch.object(harness, "control_dir", return_value=self.root):
                    launch = harness.ElevatedLaunch(
                        Mock(path=self.run), "C-F", campaign_deadline, self.plan.inventory(()),
                        None, False, self.executable,
                    )
                listener = Mock()
                channel, report = io.BytesIO(), io.StringIO()
                child_process = Mock(stdout=channel)
                phases = []
                child = ready_fd = None
                timed_out = work_budget == 30

                def probe_call(_args, kind):
                    nonlocal now
                    phases.append(kind)
                    if kind in {"ipc_probe", "tls_probe", "auth"}:
                        # Seven seconds for provider execution, ten for audit and one for cleanup.
                        now = min(now + 18, child.deadline)
                        if now == child.deadline:
                            raise native.Unestablished("The fixture preflight reached its startup deadline.")
                    return (1, b"") if kind == "ipc_probe" else (0, help_text if kind == "help" else b"")

                def spawn(*_args, pass_fds, **_kwargs):
                    nonlocal child, now, ready_fd
                    now += 2
                    ready_fd = os.dup(pass_fds[1])
                    child = harness.ElevatedWatchdog(
                        launch.ticket, os.dup(pass_fds[0]), harness.read_json(launch.ticket / "fixture.json"),
                    )
                    child.guard = MagicMock(unchanged=True)
                    child._probe_call = probe_call
                    child._native_sentinel = lambda: probe_call([], "boundary_probe")
                    return child_process

                def select(readers, writers, errors, timeout):
                    if listener in readers:
                        self.assertEqual(child.deadline, campaign_deadline - harness.WATCHDOG_SETTLE_SECONDS)
                        return [child.liveness], [], []
                    if readers == [child.liveness]:
                        return [], [], []
                    driver_cutoff = now + timeout
                    startup_cutoff = child.deadline
                    with redirect_stdout(report):
                        code = child.watch(ready_fd)
                    channel.write(report.getvalue().encode())
                    channel.seek(0)
                    self.assertEqual(driver_cutoff, startup_cutoff)
                    if work_budget == 580:
                        self.assertLess(startup_cutoff, campaign_deadline)
                    if timed_out:
                        def settle(*, timeout):
                            nonlocal now
                            if timeout < 1:
                                raise subprocess.TimeoutExpired("watchdog", timeout)
                            now += 1
                            return code

                        child_process.wait.side_effect = settle
                    else:
                        child_process.wait.return_value = code
                    return (readers if now < driver_cutoff else []), [], []

                outcome = (self.assertRaisesRegex(native.Unestablished, "reached its startup deadline")
                           if timed_out else nullcontext())
                with (
                    patch.object(harness, "time", Mock(monotonic=lambda: now)),
                    patch.object(boundary, "time", Mock(monotonic=lambda: now)),
                    patch.object(harness, "control_dir", return_value=self.root),
                    patch.object(harness.subprocess, "Popen", side_effect=spawn),
                    patch.object(harness.select, "select", side_effect=select),
                    patch.object(harness.os, "read", side_effect=lambda fd, n: b"+" if fd == child.liveness
                                 else read_ready(fd, n)),
                    patch.object(harness.socket, "socket", return_value=nullcontext(listener)),
                    patch.object(native, "NativePlan", return_value=self.plan),
                    patch.object(SyntheticPlan, "backend", return_value="file"),
                    patch.object(native, "valid_auth", return_value=True),
                ):
                    try:
                        with outcome, launch.watch(-1):
                            self.assertFalse(timed_out)
                            self.assertEqual(now, 156)
                    finally:
                        if child is not None:
                            os.close(child.liveness)
                        if ready_fd is not None:
                            with suppress(OSError):
                                os.close(ready_fd)
                self.assertEqual(phases, ready_probes[:3] if timed_out else ready_probes)
                self.assertEqual(now, campaign_deadline - harness.WATCHDOG_SETTLE_SECONDS + 1 if timed_out else 156)
                child_process.wait.assert_called_once_with(timeout=harness.WATCHDOG_SETTLE_SECONDS)
                self.assertFalse((self.root / harness.ELEVATED_LEASE).exists())

    def test_native_watchdog_refuses_a_short_budget_before_spawning(self):
        with (
            patch.object(harness, "control_dir", return_value=self.root),
            patch.object(harness, "time", Mock(monotonic=lambda: 100)),
            patch.object(harness.subprocess, "Popen", side_effect=AssertionError("watchdog started")) as spawn,
        ):
            launch = harness.ElevatedLaunch(
                Mock(path=self.run), "C-F", 110, self.plan.inventory(()), None, False, self.executable,
            )
            with self.assertRaisesRegex(harness.WatchdogStartupError, "startup and cleanup"):
                with launch.watch(-1):
                    self.fail("admitted a native row with only ten seconds left")
            spawn.assert_not_called()
        self.assertFalse(launch.ticket.exists())
        self.assertFalse((self.root / harness.ELEVATED_LEASE).exists())

    def test_ready_watchdog_and_archive_share_the_campaign_cleanup_reserve(self):
        now, deadline = 100, 150
        lease = self.root / harness.ELEVATED_LEASE
        entry = {"row": "X-F", "id": "synthetic"}
        trace = Mock(is_alive=Mock(return_value=False))
        description = {}

        def wait(*, timeout):
            nonlocal now
            now += 7
            lease.unlink()
            return 0

        def join(*, timeout):
            nonlocal now
            now += timeout

        trace.join.side_effect = join
        watcher = Mock(stdout=io.BytesIO(), wait=Mock(side_effect=wait))

        def spawn(*args, pass_fds, cwd, **kwargs):
            description.update(harness.read_json(cwd / "fixture.json"))
            os.write(pass_fds[1], b"+")
            return watcher

        with (
            patch.object(harness, "control_dir", return_value=self.root),
            patch.object(harness, "time", Mock(monotonic=lambda: now)),
            patch.object(boundary, "time", Mock(monotonic=lambda: now)),
            patch.object(harness.subprocess, "Popen", side_effect=spawn),
            patch.object(harness.select, "select", side_effect=lambda readers, *args: (readers, [], [])),
            patch.object(harness.socket, "socketpair", return_value=(Mock(), Mock(fileno=Mock(return_value=4)))),
            patch.object(harness.threading, "Thread", return_value=trace),
            patch.object(harness, "pending_threads", return_value=[entry]),
        ):
            launch = harness.ElevatedLaunch(
                Mock(path=self.run), "X-F", deadline, self.plan.inventory(()), None, True, self.executable,
                archive_only=True,
            )
            with patch.object(launch, "invoke", return_value=Mock(returncode=0)) as archive, launch.watch(-1):
                # The driver is scheduled late, after the child must have stopped admitting work.
                now = deadline - 8
        archive.assert_not_called()
        self.assertEqual(description["work_deadline"], deadline - harness.WATCHDOG_SETTLE_SECONDS)
        watcher.wait.assert_called_once_with(timeout=8)
        trace.join.assert_called_once_with(timeout=1)
        self.assertEqual(now, deadline)

    def test_watchdog_keeps_the_lease_when_a_worker_outlasts_settlement(self):
        now = 100
        deadline = now + harness.WATCHDOG_SETTLE_SECONDS + 10
        listener = Mock(accept=Mock(return_value=(Mock(), None)))
        worker = Mock(is_alive=Mock(return_value=True))
        live_read, live_write = os.pipe()
        ready_read, ready_write = os.pipe()
        for fd in (live_read, live_write, ready_read):
            self.addCleanup(os.close, fd)
        os.write(live_write, b"+")

        def select(*_args):
            nonlocal now
            if not worker.start.called:
                return [listener], [], []
            now = deadline - 2
            return [live_read], [], []

        with (
            patch.object(harness, "control_dir", return_value=self.root),
            patch.object(harness, "time", Mock(monotonic=lambda: now)),
            patch.object(boundary, "time", Mock(monotonic=lambda: now)),
            patch.object(harness.select, "select", side_effect=select),
            patch.object(harness.socket, "socket", return_value=nullcontext(listener)),
            patch.object(harness.threading, "Thread", return_value=worker),
        ):
            launch = harness.ElevatedLaunch(
                Mock(path=self.run), "C-F", deadline, self.plan.inventory(()), None, False,
            )
            watch = harness.ElevatedWatchdog(launch.ticket, live_read, launch._description())
            watch.guard = MagicMock(unchanged=True)
            watch.native_state = Mock()
            watch.run = Mock(_update=Mock(return_value=nullcontext({"config_changes": 0, "timeouts": 0})))
            launch.ticket.mkdir()
            self.assertEqual(watch.watch(ready_write), 1)

        worker.join.assert_called_once_with(timeout=2)
        watch.native_state.close.assert_not_called()
        self.assertTrue(launch.ticket.exists())
        self.assertEqual(harness.read_json(self.root / harness.ELEVATED_LEASE)["status"], "failed")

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


class NativeIpcFixtureTest(unittest.TestCase):
    def test_stream_command_preserves_drop_reporting(self):
        executable, mode, *flags, predicate = probe.stream_command("fixture")
        self.assertEqual((executable, mode), ("/usr/bin/log", "stream"))
        self.assertEqual(flags, ["--style", "ndjson", "--info", "--debug", "--predicate"])
        self.assertIn('process == "logger"', predicate)
        self.assertIn('"fixture:evidence "', predicate)
        self.assertIn('type == "lossEvent"', predicate)
        self.assertIn('eventType == "droppedEvent"', predicate)
        self.assertIn('process == "logd" AND eventMessage MATCHES[c]', predicate)

    @unittest.skipIf(os.name == "nt", "The log stream requires POSIX descriptors and signals")
    def test_stream_waits_for_readiness_and_drains_after_end(self):
        source = """
import json, os, signal, sys, time

case, fd = sys.argv[1:3]
count = 0

def emit(message, pid=456, image="/usr/bin/logger", timestamp=None):
    global count
    if message.startswith("Sandbox: ") or message == "refresh token requested":
        message = "fixture:evidence " + message
    count += 1
    line = json.dumps(dict(timezoneName="", messageType="Default", eventType="logEvent",
                           senderImagePath="/usr/bin/logger", processImagePath=image,
                           eventMessage=message, processID=pid, machTimestamp=timestamp or count * 10),
                      separators=(",", ":"))
    os.write(1, (line + "\\n").encode())

def stop():
    if case == "stdout drop":
        print("=== Messages dropped during live streaming (use `log show` to see what they were)", flush=True)
    if case == "stderr drop":
        print("=== Messages dropped during live streaming", file=sys.stderr, flush=True)
    if case == "unknown stderr":
        print("private diagnostics", file=sys.stderr, flush=True)
    if case == "structured loss":
        print(json.dumps({"eventType": "lossEvent", "lossCount": 1}), flush=True)
    if case == "unattributed drop":
        print(json.dumps({"eventType": "droppedEvent"}), flush=True)
    if case == "textual loss":
        emit("Lost 42 unreliable messages", pid=42, image="/usr/libexec/logd")
    if case == "securityd loss":
        emit("Unified log events were lost", pid=42, image="/usr/libexec/securityd")
    if case == "late evidence":
        emit("Sandbox: fixture(456) deny(1) mach-lookup com.apple.ocspd", timestamp=160)
        emit("Sandbox: fixture(456) deny(1) mach-lookup com.apple.SecurityServer", timestamp=210)
    if case == "unknown event":
        print(json.dumps({"eventType": "unknownEvent"}), flush=True)
    if case == "truncated":
        sys.stdout.write('{"eventMessage":')
        sys.exit(0)
    if case == "stuck shutdown":
        return
    print("", flush=True)
    if case != "no footer":
        footer = {"count": count + (case == "wrong count"), "finished": True if case == "bool footer" else 1}
        print(json.dumps(footer, separators=(",", ":")), flush=True)
    sys.exit(7 if case == "bad exit" else 0)

# Taken with sigwait: a Python handler does not run when the signal arrives just
# before a blocking read, so a child reading its next action would never stop.
signal.signal(signal.SIGINT, signal.SIG_DFL)
signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
print('Filtering the log data using "process == "logger""', flush=True)
with os.fdopen(int(fd)) as actions:
    for action in actions:
        action = action.strip()
        if action == "beacon":
            emit("fixture:ready", image="/wrong/logger")
        elif action == "ready" and case != "no ready":
            emit("fixture:ready")
        elif action == "start":
            emit("fixture:start", timestamp=100)
        elif action == "action":
            if case not in {"missing denial", "missing both"}:
                emit("Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd",
                     pid=456.0 if case == "float PID" else 456, timestamp=110)
            emit("Sandbox: fixture(456) deny(1) mach-lookup com.apple.trustd", pid=789, timestamp=120)
            emit("refresh token requested", pid=789, timestamp=130)
            if case not in {"late evidence", "wrong PID", "missing both"}:
                emit("refresh token requested", timestamp=140)
            if case not in {"no end", "early EOF"}:
                emit("fixture:end", pid=999, timestamp=200)
            if case == "late evidence":
                time.sleep(0.35)
                emit("Sandbox: fixture(456) deny(1) mach-lookup com.apple.trustd", timestamp=150)
                emit("refresh token requested", timestamp=140)
            if case == "early EOF":
                sys.exit(0)
            if case != "no end":
                signal.sigwait({signal.SIGINT})
                stop()
"""
        cases = {
            "success": None, "late evidence": None, "wrong PID": probe.StreamFailure.REFRESH,
            "missing denial": probe.StreamFailure.DENIAL, "missing both": probe.StreamFailure.FIXTURE_RECORDS,
            "stdout drop": probe.StreamFailure.LOSS, "stderr drop": probe.StreamFailure.LOSS,
            "structured loss": probe.StreamFailure.LOSS, "unknown stderr": probe.StreamFailure.DIAGNOSTIC,
            "unattributed drop": probe.StreamFailure.LOSS,
            "securityd loss": probe.StreamFailure.LOSS,
            "textual loss": probe.StreamFailure.LOSS, "float PID": probe.StreamFailure.RECORD,
            "bool footer": probe.StreamFailure.FOOTER,
            "unknown event": probe.StreamFailure.RECORD, "truncated": probe.StreamFailure.FRAMING,
            "bad exit": probe.StreamFailure.EXIT, "early EOF": probe.StreamFailure.END,
            "no footer": probe.StreamFailure.MISSING_FOOTER, "wrong count": probe.StreamFailure.COUNT,
            "no ready": probe.StreamFailure.BEACON, "no end": probe.StreamFailure.END,
            "stuck shutdown": probe.StreamFailure.SHUTDOWN,
        }
        popen = subprocess.Popen
        for case, failure in cases.items():
            with self.subTest(case=case):
                read, write = os.pipe()
                calls = []

                def start_process(command, **kwargs):
                    child = popen(command, pass_fds=(read,), **kwargs)
                    self.addCleanup(child.wait, timeout=1)
                    processes.append(child)
                    return child

                def marker(_marker, edge, _timeout):
                    calls.append(edge)
                    action = "beacon" if calls == ["ready"] else edge
                    writer.write(action + "\n")
                    writer.flush()

                def ready():
                    self.assertEqual(calls[:-1], ["ready"] * (len(calls) - 1))
                    self.assertGreaterEqual(len(calls), 3)
                    self.assertEqual(calls[-1], "start")
                    writer.write("action\n")
                    writer.flush()

                processes = []
                expected = {(456, message): reason for reason, message in probe.fixture_ipc_messages("fixture", 456).items()}
                source_command = (sys.executable, "-c", source, case, str(read))
                deadline = time.monotonic() + 4
                with (
                    closing(os.fdopen(read, "rb")),
                    os.fdopen(write, "w") as writer,
                    patch.object(probe, "LOG_COMMAND", source_command),
                    patch.object(probe, "emit_ipc_marker", side_effect=marker),
                    patch.object(probe.subprocess, "Popen", side_effect=start_process),
                ):
                    if failure is not None:
                        with self.assertRaises(probe.IpcStreamError) as error:
                            events = probe.stream_ipc_events("fixture", deadline, ready, lambda: expected)
                            probe.stream_ipc_verdict(events, "fixture", 456, True)
                        self.assertEqual(error.exception.code, failure)
                    else:
                        events = probe.stream_ipc_events("fixture", deadline, ready, lambda: expected)
                        verdict = probe.stream_ipc_verdict(events, "fixture", 456, True)
                        services = ["com.apple.securityd"]
                        if case == "late evidence":
                            services = ["com.apple.ocspd", "com.apple.securityd", "com.apple.trustd"]
                        self.assertEqual(verdict, (services, True))
                self.assertIsNotNone(processes[0].poll())

    @unittest.skipIf(os.name == "nt", "The private stream reader requires POSIX descriptors")
    def test_stream_window_repeats_a_lost_end_witness(self):
        popen = subprocess.Popen
        # Answers only after a second closing marker, as if the log lost the first.
        source = ("import sys, time; print('ready', flush=True); input()\n"
                  "while open(sys.argv[1]).read().count('end') < 2: time.sleep(0.01)\n"
                  "print('[[], false]')")
        with tempfile.TemporaryDirectory() as temporary:
            markers = Path(temporary) / "markers"
            markers.write_text("")

            def marker(_marker, edge, _timeout):
                with markers.open("a") as log:
                    log.write(edge + "\n")

            def start_process(_command, **kwargs):
                return popen([sys.executable, "-c", source, str(markers)], **kwargs)

            with (
                patch.object(native.subprocess, "Popen", side_effect=start_process),
                patch.object(native, "emit_ipc_marker", side_effect=marker),
                native.ipc_stream(probe_timeout=5) as window,
            ):
                self.assertEqual(window.observe(456), (frozenset(), False))

    def test_the_first_repeated_end_witness_closes_the_window(self):
        events = [{"eventMessage": f"fixture:{edge}", "processImagePath": probe.LOGGER_IMAGE}
                  for edge in ("start", "end", "end")]
        self.assertEqual(probe.ipc_bounds(events, "fixture", witness_image=probe.LOGGER_IMAGE), (0, 1))
        with self.assertRaisesRegex(ValueError, "witnesses"):
            probe.ipc_bounds(events, "fixture")

    @unittest.skipIf(os.name == "nt", "The private stream reader requires POSIX descriptors")
    def test_stream_end_at_deadline_reports_shutdown_instead_of_missing_end(self):
        process = Mock()
        process.poll.return_value = None
        process.stdout.fileno.return_value = 15
        process.stderr.fileno.return_value = 16
        now = 0.0
        data = b"".join(
            json.dumps({"eventType": "logEvent", "processImagePath": "/usr/bin/logger",
                        "eventMessage": f"fixture:{edge}", "processID": 42, "machTimestamp": tick}).encode() + b"\n"
            for tick, edge in enumerate(("ready", "start", "end"), 1)
        )

        def expected():
            nonlocal now
            now = 1.0
            return {}

        with (
            patch.object(probe.subprocess, "Popen", return_value=process),
            patch.object(probe, "emit_ipc_marker"),
            patch.object(probe.select, "select", return_value=([15], [], [])),
            patch.object(probe.os, "read", return_value=data),
            patch.object(probe.time, "monotonic", side_effect=lambda: now),
            self.assertRaises(probe.IpcStreamError) as failure,
        ):
            probe.stream_ipc_events("fixture", 1.0, Mock(), expected)
        self.assertEqual(failure.exception.code, probe.StreamFailure.SHUTDOWN)
        process.send_signal.assert_not_called()

    @unittest.skipIf(os.name == "nt", "The private stream reader requires POSIX descriptors")
    def test_stream_supervisor_refuses_a_gap_without_revealing_diagnostics(self):
        popen = subprocess.Popen
        for source, established, reason in (
            ("raise SystemExit(81)", False, probe.IPC_ERRORS[81]),
            ("raise SystemExit(80)", False, probe.IPC_ERRORS[80]),
            ("print('ready', flush=True); input(); print('private diagnostics'); raise SystemExit(92)",
             True, probe.IPC_ERRORS[probe.StreamFailure.FOOTER]),
            ("print('private diagnostics', flush=True); raise SystemExit(0)", False, "invalid handshake."),
            ("print('ready', flush=True); input(); print('private diagnostics')", True, "invalid verdict."),
        ):
            with self.subTest(established=established):
                def start_process(_command, **kwargs):
                    return popen([sys.executable, "-c", source], **kwargs)

                yielded = False
                with (
                    patch.object(native.subprocess, "Popen", side_effect=start_process),
                    patch.object(native, "emit_ipc_marker"),
                    self.assertRaises(native.Unestablished) as failure,
                    native.ipc_stream(probe_timeout=3) as window,
                ):
                    yielded = True
                    window.observe(456)
                self.assertEqual(yielded, established)
                self.assertTrue(str(failure.exception).endswith(reason))
                self.assertNotIn("private diagnostics", str(failure.exception))

    @unittest.skipUnless(sys.platform == "darwin", "The predicate uses macOS Foundation")
    def test_ipc_query_preserves_the_evidence_needed_by_the_reducer(self):
        # Foundation evaluates the production query against synthetic records
        # without requiring access to the unified log store.
        filter_log = """
ObjC.import('Foundation');
function run(args) {
    const predicate = $.NSPredicate.predicateWithFormat(args[0]);
    return JSON.stringify(JSON.parse(args[1]).map(
        records => ObjC.deepUnwrap($(records).filteredArrayUsingPredicate(predicate))
    ));
}
"""
        start, end = ({"eventMessage": f"fixture:{edge}"} for edge in ("start", "end"))
        evidence = [
            {"processID": 456, "eventMessage": "auth status"},
            {"eventMessage": "Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"},
            {"eventMessage": "Sandbox: SecurityAgent(123) deny(1) mach-lookup com.apple.trustd"},
            {"process": "SecurityAgent", "processImagePath": "/fixture/SecurityAgent", "eventMessage": "access prompt"},
        ]
        complete = [start, *evidence, end]
        windows = {
            "complete": complete,
            "missing start": complete[1:],
            "missing end": complete[:-1],
            "process loss": [*complete, {"eventType": "lossEvent", "process": "securityd"}],
            "subsystem loss": [*complete, {"eventType": "droppedEvent", "subsystem": "com.apple.authorization"}],
            "textual loss": [start, {"eventMessage": "Unified LOG events were LOST"}, *evidence, end],
        }
        for authenticated, provider_trace in ((False, False), (True, False), (True, True)):
            predicate = probe.ipc_predicate("fixture", 456, authenticated, provider_trace=provider_trace)
            services = ["com.apple.securityd", "com.apple.trustd"] if authenticated else ["com.apple.securityd"]
            snapshots = json.loads(subprocess.check_output(
                ["/usr/bin/osascript", "-l", "JavaScript", "-e", filter_log,
                 predicate, json.dumps(list(windows.values()))], timeout=5,
            ))
            for name, records in zip(windows, snapshots, strict=True):
                with self.subTest(authenticated=authenticated, provider_trace=provider_trace, window=name):
                    def verdict():
                        return probe.ipc_from_events(records, "fixture", 456, authenticated,
                                                     provider_trace=provider_trace)

                    if name.startswith("missing"):
                        with self.assertRaises(probe.IpcEvidencePending):
                            verdict()
                    elif name.endswith("loss"):
                        with self.assertRaisesRegex(ValueError, "Incomplete native diagnostic window"):
                            verdict()
                    else:
                        self.assertEqual(verdict(), (services, authenticated))

    def test_bad_production_predicate_refuses_ipc_window(self):
        predicate = "INVALID PRODUCTION PREDICATE"
        window = Mock(start="start", marker="fixture", deadline=None)

        def run_probe(command, **_kwargs):
            start, end, marker, pid, _, deadline = command[5:]
            try:
                verdict = probe.ipc(start, end, marker, int(pid), False, deadline=float(deadline))
            except ValueError:
                return subprocess.CompletedProcess(command, 125)
            return subprocess.CompletedProcess(command, 0, stdout=json.dumps(verdict).encode())

        with (
            patch.object(native.subprocess, "run", side_effect=run_probe),
            patch.object(probe, "ipc_predicate", return_value=predicate),
            patch.object(probe, "log_events", side_effect=ValueError("Native diagnostics are unavailable")) as query,
            self.assertRaisesRegex(native.Unestablished, "IPC diagnostics were incomplete"),
        ):
            native.observe_ipc(window, 456)
        query.assert_called_once()
        self.assertEqual(query.call_args.args[2:], ("--predicate", predicate))

    @unittest.skipUnless(sys.platform == "darwin", "The predicate uses macOS Foundation")
    def test_logger_fixture_scopes_the_query_and_retains_loss_from_other_processes(self):
        records = [
            {"eventMessage": "fixture:start", "processID": 123, "machTimestamp": 10},
            {"processID": 456, "machTimestamp": 20,
             "eventMessage": "fixture:evidence Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"},
            {"processID": 456, "machTimestamp": 30, "eventMessage": "fixture:evidence refresh token requested"},
            {"eventMessage": "fixture:end", "processID": 123, "machTimestamp": 40},
        ]
        records = [dict(record, process="logger", processImagePath="/usr/bin/logger") for record in records]
        records.insert(-1,
            {"process": "other", "eventMessage": "fixture:evidence Sandbox: fixture(456) deny(1) mach-lookup com.apple.trustd"},
        )
        helper_denial = {"process": "securityd", "processImagePath": "/usr/libexec/securityd",
                         "processID": 789, "eventMessage": "Sandbox: securityd(789) deny(1) mach-lookup com.apple.securityd"}
        # Apply the actual stream predicate to synthetic unified log records.
        source = r"""
ObjC.import('Foundation');
function run(args) {
    const predicate = $.NSPredicate.predicateWithFormat(args[1]);
    return JSON.stringify(ObjC.deepUnwrap($(JSON.parse(args[0])).filteredArrayUsingPredicate(predicate)));
}
"""
        cases = (
            ("logger denial", records, ["com.apple.securityd"]),
            ("helper denial only", [records[0], helper_denial, *records[2:]], []),
            ("textual loss", [*records[:-1], {"process": "logd", "eventMessage": "Unified log events were lost"},
                              records[-1]], None),
            ("structured loss", [*records[:-1], {"process": "securityd", "type": "lossEvent",
                                                 "eventType": "lossEvent"}, records[-1]], None),
            ("unattributed loss", [*records, {"type": "lossEvent", "eventType": "lossEvent"}], None),
            ("unattributed drop", [*records, {"eventType": "droppedEvent"}], None),
            ("securityd loss", [*records, {"process": "securityd", "eventMessage": "Unified log events were lost"}], None),
            ("stream loss text", [*records, {"type": "logEvent", "process": "logd",
                                             "eventMessage": "Lost 42 unreliable messages"}], None),
        )
        for label, events, services in cases:
            with self.subTest(label=label):
                filtered = json.loads(subprocess.check_output(
                    ["/usr/bin/osascript", "-l", "JavaScript", "-e", source, "--",
                     json.dumps([{"type": "logEvent", **event} for event in events]),
                     probe.stream_command("fixture")[-1]], timeout=5,
                ))
                if label == "helper denial only":
                    with self.assertRaises(probe.IpcStreamError) as failure:
                        probe.stream_ipc_verdict(filtered, "fixture", 456, True)
                    self.assertEqual(failure.exception.code, probe.StreamFailure.DENIAL)
                elif services is not None:
                    self.assertEqual(probe.stream_ipc_verdict(filtered, "fixture", 456, True), (services, True))
                elif label == "stream loss text":
                    self.assertIn(events[-1], filtered)
                else:
                    with self.assertRaisesRegex(ValueError, "Incomplete native diagnostic window"):
                        probe.ipc_from_events(filtered, "fixture", 456, True, logger_fixture=True)

    @unittest.skipUnless(sys.platform == "darwin", "The predicate uses macOS Foundation")
    def test_stream_filter_keeps_unrelated_desktop_traffic_under_byte_limit(self):
        source = """
ObjC.import('Foundation');
function run(args) {
    const noise = [
        {type: 'metricEvent', process: 'WindowServer', eventMessage: 'Display metrics'},
        {type: 'logEvent', process: 'securityd', eventMessage: 'Keychain query cache hit'},
        {type: 'logEvent', process: 'logger', eventMessage: 'Application health check'},
        {type: 'logEvent', process: 'logd', eventMessage: 'Client lost connection while sending messages'},
    ];
    const records = [];
    for (let i = 0; i < 3600; i++) {
        for (const record of noise) {
            records.push(Object.assign({threadID: i, machTimestamp: i, processID: 42,
                processImagePath: '/usr/libexec/' + record.process, senderImagePath: '/usr/lib/libSystem.B.dylib',
                subsystem: 'com.apple.example', category: 'default', messageType: 'Debug',
                timestamp: '2026-12-20 21:00:00.123456+0100'}, record));
        }
    }
    const fixture = [
        {type: 'logEvent', process: 'logger', eventMessage: 'fixture:start'},
        {type: 'logEvent', process: 'logger', eventMessage: 'fixture:evidence refresh token requested'},
        {type: 'logEvent', process: 'logger', eventMessage: 'fixture:end'},
        {type: 'lossEvent', eventType: 'lossEvent'},
        {eventType: 'droppedEvent'},
        {type: 'logEvent', process: 'securityd', eventMessage: 'Unified log events were lost'},
        {type: 'logEvent', process: 'logd', eventMessage: 'Lost 42 unreliable messages'},
    ];
    function select(input, expression) {
        const predicate = $.NSPredicate.predicateWithFormat(expression);
        return ObjC.deepUnwrap($(input).filteredArrayUsingPredicate(predicate));
    }
    const sizes = args.slice(1).map(expression => select(records, expression)
        .reduce((bytes, record) => bytes + JSON.stringify(record).length + 1, 0));
    return JSON.stringify({sizes, selected: select(records.concat(fixture), args[0]), fixture});
}
"""
        previous_branches = [
            'NOT (type IN {"activityCreateEvent", "activityTransitionEvent", "logEvent", "signpostEvent", '
            '"stateEvent", "timesyncEvent", "traceEvent", "userActionEvent"})',
            probe.ipc_loss_predicate(),
            'process == "logger"',
            'eventMessage CONTAINS[c] "lost" AND eventMessage CONTAINS[c] " messages"',
        ]
        result = json.loads(subprocess.check_output(
            ["/usr/bin/osascript", "-l", "JavaScript", "-e", source, "--",
             probe.stream_command("fixture")[-1], *previous_branches], timeout=15,
        ))
        self.assertTrue(all(size > 0 for size in result["sizes"]))
        self.assertGreater(sum(result["sizes"]), probe.MAX_LOG_BYTES)
        self.assertEqual(result["selected"], result["fixture"])

    @unittest.skipIf(os.name == "nt", "The private stream reader requires POSIX signals")
    def test_stream_cancellation_during_spawn_reaps_the_child(self):
        process = Mock()
        process.poll.return_value = None
        cancelled = probe.IpcStreamError(probe.StreamFailure.CANCELLED)
        with (
            patch.object(probe.subprocess, "Popen", return_value=process),
            patch.object(probe.signal, "pthread_sigmask", side_effect=[set(), cancelled]),
            self.assertRaises(probe.IpcStreamError) as failure,
        ):
            probe.stream_ipc_events("fixture", time.monotonic() + 4, Mock(), Mock())
        self.assertIs(failure.exception, cancelled)
        process.kill.assert_called_once()
        process.wait.assert_called_once_with(timeout=probe.LOG_REAP_SECONDS)
        process.stdout.close.assert_called_once()
        process.stderr.close.assert_called_once()

    @unittest.skipIf(os.name == "nt", "The private stream reader requires POSIX signals")
    def test_stream_supervisor_kills_an_exited_readers_group_within_budget(self):
        process = Mock(pid=456, returncode=None)
        process.stdout.fileno.return_value = 15
        now = 10.0
        waits = []

        def wait(*, timeout):
            nonlocal now
            waits.append(timeout)
            now += timeout
            if len(waits) == 1:
                # The reader exits during graceful shutdown, leaving a child in its group.
                process.returncode = 98
            return process.returncode

        process.poll.side_effect = lambda: process.returncode
        process.wait.side_effect = wait
        with (
            patch.object(native.subprocess, "Popen", return_value=process),
            patch.object(native.select, "select", return_value=([15], [], [])),
            patch.object(native.os, "read", return_value=b"ready\n"),
            patch.object(native.os, "killpg") as kill_group,
            patch.object(native.time, "monotonic", side_effect=lambda: now),
            native.ipc_stream(probe_timeout=4),
        ):
            now = 13.5
        kill_group.assert_called_once_with(456, native.signal.SIGKILL)
        self.assertEqual(waits, [0.25, 0.25])
        self.assertEqual(now, 14)

    @unittest.skipIf(os.name == "nt", "The log probe requires POSIX descriptors")
    def test_ipc_allows_a_slow_query_with_context_and_provider_records(self):
        source = """
import json, sys, time
time.sleep(float(sys.argv[1]))
print(json.dumps({"eventMessage": "fixture:start"}))
print(json.dumps({"eventMessage": "Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"}))
print(json.dumps({"processID": 456, "eventMessage": "refresh token requested"}))
print(json.dumps({"eventMessage": "fixture:end"}))
print(json.dumps({"finished": 1}))
"""
        command = (sys.executable, "-c", source, str(probe.LOG_QUERY_SECONDS + 0.1))
        with patch.object(probe, "LOG_COMMAND", command):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, True), (["com.apple.securityd"], True))

    def test_ipc_refuses_a_timed_out_query_even_after_both_witnesses(self):
        elapsed = 0.0
        process = MagicMock()
        process.__enter__.return_value = process
        process.poll.return_value = None
        process.stdout.fileno.return_value = 15
        witnesses = b'{"eventMessage":"fixture:start"}\n{"eventMessage":"fixture:end"}\n'
        delivered = []

        def read(_fd, _size):
            delivered.append(witnesses)
            return witnesses

        def ready(fds, _write, _exception, timeout):
            nonlocal elapsed
            if not delivered:
                return fds, [], []
            self.assertEqual(delivered, [witnesses])
            elapsed += timeout
            return [], [], []

        with (
            patch.object(probe.subprocess, "Popen", return_value=process),
            patch.object(probe.os, "read", side_effect=read) as log_read,
            patch.object(probe.select, "select", side_effect=ready),
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed)),
            self.assertRaises(ValueError),
        ):
            probe.log_events("start", "end", deadline=0.25, query_timeout=None)
        self.assertEqual(elapsed, 0.25)
        log_read.assert_called_once_with(15, 8192)
        process.stdout.close.assert_called_once()
        process.kill.assert_called_once()

    def test_log_query_bounds_cleanup_when_the_killed_child_cannot_be_reaped(self):
        elapsed = 0.0
        process = MagicMock()
        process.__enter__.return_value = process
        process.poll.return_value = None

        def ready(_read, _write, _exception, timeout):
            nonlocal elapsed
            elapsed += timeout
            return [], [], []

        def wait(*, timeout):
            nonlocal elapsed
            process.stdout.close.assert_called_once()
            process.kill.assert_called_once()
            elapsed += timeout
            raise subprocess.TimeoutExpired([], timeout)

        process.wait.side_effect = wait
        with (
            patch.object(probe.subprocess, "Popen", return_value=process),
            patch.object(probe.select, "select", side_effect=ready),
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed)),
            self.assertRaises(ValueError),
        ):
            probe.log_events("start", "end", deadline=0.25)
        process.wait.assert_called_once_with(timeout=probe.LOG_REAP_SECONDS)
        process.__exit__.assert_not_called()
        self.assertEqual(elapsed, 0.25 + probe.LOG_REAP_SECONDS)

    def test_ipc_waits_for_both_exact_witnesses_and_the_provider_channel(self):
        open_window = [
            {"eventMessage": "fixture:start"},
            {"eventMessage": "Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"},
            {"eventMessage": "other-window:end"},
        ]
        closed_window = [*open_window, {"eventMessage": "fixture:end"}]
        refresh = {"processID": 456, "eventMessage": "refresh token requested"}
        responses = [open_window, closed_window[1:], closed_window, [*open_window, refresh, closed_window[-1]]]
        with patch.object(probe, "log_events", side_effect=responses) as query, patch.object(probe.time, "sleep"):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, True), (["com.apple.securityd"], True))
        self.assertEqual(query.call_count, 4)
        self.assertEqual(len({call.args for call in query.call_args_list}), 1)
        self.assertEqual(query.call_args.args[:3], ("start", "end", "--predicate"))
        self.assertIn("processID == 456", query.call_args.args[3])

    def test_ipc_refuses_when_an_adverse_record_disappears_between_queries(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        coverage = {"processID": 456, "eventMessage": "authentication status"}
        prompt = {"processImagePath": "/usr/libexec/SecurityAgent", "eventMessage": "Showing authorization dialog"}
        denial = {"eventMessage": "Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"}
        for adverse in (prompt, denial):
            with self.subTest(adverse=adverse):
                snapshots = iter([[start, adverse], [start, coverage, end]])

                def query(_start, _end, filter_name, *_args, **_kwargs):
                    return [coverage] if filter_name == "--process" else next(snapshots)

                with (
                    patch.object(probe, "log_events", side_effect=query),
                    patch.object(probe.time, "sleep"),
                    self.assertRaisesRegex(ValueError, "omitted earlier adverse evidence"),
                ):
                    probe.ipc("start", "end", "fixture", 456, True)

    def test_ipc_accounts_for_an_adverse_record_when_a_delayed_witness_places_it_outside(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        coverage = {"processID": 456, "eventMessage": "authentication status"}
        prompt = {"processImagePath": "/usr/libexec/SecurityAgent", "eventMessage": "Showing authorization dialog"}
        cases = (([start, prompt], [start, coverage, end, prompt]),
                 ([prompt, end], [prompt, start, coverage, end]))
        for first, last in cases:
            with (
                self.subTest(first=first),
                patch.object(probe, "log_events", side_effect=[first, last]),
                patch.object(probe.time, "sleep"),
            ):
                self.assertEqual(probe.ipc("start", "end", "fixture", 456, True), ([], False))

    def test_ipc_does_not_require_an_accounted_for_record_on_another_retry(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        coverage = {"processID": 456, "eventMessage": "authentication status"}
        prompt = {"processImagePath": "/usr/libexec/SecurityAgent", "eventMessage": "Showing authorization dialog"}
        snapshots = [[start, prompt], [start, end, prompt], [start, coverage, end]]
        with patch.object(probe, "log_events", side_effect=snapshots) as query, patch.object(probe.time, "sleep"):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, True), ([], False))
        self.assertEqual(query.call_count, len(snapshots))

    def test_ipc_refuses_adverse_records_that_cross_an_already_observed_witness(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        coverage = {"processID": 456, "eventMessage": "authentication status"}
        prompt = {"processImagePath": "/usr/libexec/SecurityAgent", "eventMessage": "Showing authorization dialog"}
        cases = (([start, prompt], [prompt, start, coverage, end]),
                 ([prompt, end], [start, coverage, end, prompt]))
        for first, last in cases:
            for middle in ([], [[prompt]]):
                with (
                    self.subTest(first=first, middle=middle),
                    patch.object(probe, "log_events", side_effect=[first, *middle, last]),
                    patch.object(probe.time, "sleep"),
                    self.assertRaisesRegex(ValueError, "omitted earlier adverse evidence"),
                ):
                    probe.ipc("start", "end", "fixture", 456, True)

    def test_ipc_requires_provider_coverage_strictly_inside_the_witnesses(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        coverage = {"processID": 456, "eventMessage": "authentication status"}
        for snapshot in ([coverage, start, end], [start, end, coverage]):
            with self.subTest(snapshot=snapshot):
                elapsed = 0.0

                def advance(seconds):
                    nonlocal elapsed
                    elapsed += seconds

                def query(_start, _end, filter_name, *_args, **_kwargs):
                    return [coverage] if filter_name == "--process" else snapshot

                with (
                    patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
                    patch.object(probe, "IPC_QUERY_SECONDS", 0.25, create=True),
                    patch.object(probe, "log_events", side_effect=query),
                    self.assertRaisesRegex(ValueError, "auth diagnostic channel"),
                ):
                    probe.ipc("start", "end", "fixture", 456, True)

    @unittest.skipIf(os.name == "nt", "The log probe requires POSIX descriptors")
    def test_log_query_refuses_an_unterminated_final_record(self):
        source = """import sys; sys.stdout.write('{"eventMessage": "fixture:end"}')"""
        with (
            patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", source)),
            self.assertRaisesRegex(ValueError, "Invalid native diagnostics"),
        ):
            probe.log_events("start", "end", deadline=time.monotonic() + 10, query_timeout=None)

    @unittest.skipIf(os.name == "nt", "The log probe requires POSIX descriptors")
    def test_ipc_refuses_clean_eof_after_both_witnesses_without_completion(self):
        source = """
print('{"eventMessage": "fixture:start"}')
print('{"eventMessage": "fixture:end"}')
"""
        with (
            patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", source)),
            self.assertRaisesRegex(ValueError, "final completion record"),
        ):
            probe.ipc("start", "end", "fixture", 456, False)

    def test_ipc_does_not_retry_a_window_with_log_loss(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        lost = [start, {"eventType": "lossEvent"}, end]
        for events in (lost, lost[:-1], lost[1:], [start, end, lost[1]]):
            with (
                self.subTest(events=events),
                patch.object(probe, "log_events", side_effect=[events, [start, end]]) as query,
            ):
                with self.assertRaisesRegex(ValueError, "Incomplete native diagnostic window"):
                    probe.ipc("start", "end", "fixture", 456, False)
                query.assert_called_once()

    def test_ipc_honors_an_explicit_host_witness_budget(self):
        elapsed = 0.0
        complete = [{"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}]

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        def delayed_query(*_args, **kwargs):
            advance(10)
            if elapsed >= kwargs["deadline"]:
                raise probe.LogQueryTimeout
            return complete if elapsed > 25 else []

        with (
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
            patch.object(probe, "log_events", side_effect=delayed_query) as query,
        ):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, False, deadline=60), ([], False))
        self.assertEqual(query.call_count, 3)
        self.assertTrue(all(call.kwargs["deadline"] == 60 for call in query.call_args_list))

    def test_ipc_host_budget_still_refuses_missing_witnesses(self):
        elapsed = 0.0

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        with (
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
            patch.object(probe, "log_events", return_value=[]) as query,
            self.assertRaisesRegex(probe.IpcEvidencePending, "did not include both witnesses"),
        ):
            probe.ipc("start", "end", "fixture", 456, False, deadline=60)
        self.assertEqual(elapsed, 60)
        self.assertTrue(all(call.kwargs["deadline"] == 60 for call in query.call_args_list))

    def test_observe_ipc_passes_the_host_budget_to_the_probe(self):
        window = Mock(start="start", marker="fixture", deadline=None)
        result = subprocess.CompletedProcess([], 0, stdout=b"[[], false]")
        with (
            patch.object(native, "time", Mock(monotonic=lambda: 10)),
            patch.object(native.subprocess, "run", return_value=result) as run,
        ):
            self.assertEqual(native.observe_ipc(window, 456, probe_timeout=60), (frozenset(), False))
        self.assertEqual(run.call_args.kwargs["timeout"], 60)
        self.assertEqual(float(run.call_args.args[0][-1]), 70 - probe.IPC_PROBE_GRACE_SECONDS)

    def test_ipc_stops_at_the_witness_deadline(self):
        elapsed = 0.0

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        with (
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
            patch.object(probe, "IPC_QUERY_SECONDS", 0.25),
            patch.object(probe, "log_events", return_value=[]) as query,
        ):
            with self.assertRaisesRegex(probe.IpcEvidencePending, "did not include both witnesses"):
                probe.ipc("start", "end", "fixture", 456, False)
        self.assertEqual(elapsed, 0.25)
        self.assertEqual(query.call_count, 3)
        self.assertTrue(all(call.kwargs["deadline"] == 0.25 for call in query.call_args_list))

    def test_observe_ipc_reports_only_fixed_reasons_and_allows_the_full_probe_budget(self):
        window = Mock(start="start", marker="fixture", deadline=None)
        result = subprocess.CompletedProcess([], probe.IPC_LOG_TIMEOUT, b"private fixture", b"private fixture")
        timeout = subprocess.TimeoutExpired([], 0, output=b"private fixture")
        cases = ((result, None, probe.IPC_ERRORS[probe.IPC_LOG_TIMEOUT]),
                 (None, timeout, "The probe exceeded its deadline."))
        for completed, error, reason in cases:
            with (
                patch.object(native.subprocess, "run", return_value=completed, side_effect=error) as run,
                self.assertRaises(native.Unestablished) as failure,
            ):
                native.observe_ipc(window, 456, auth=True)
            self.assertGreater(run.call_args.kwargs["timeout"], probe.IPC_QUERY_SECONDS)
            self.assertTrue(str(failure.exception).endswith(reason))
            self.assertNotIn("private fixture", str(failure.exception))

    def test_observe_ipc_shares_the_remaining_campaign_budget_with_the_probe(self):
        elapsed = 10.0
        window = native.IpcWindow("start", "fixture", deadline=12.0)
        calls = []

        def run(command, **kwargs):
            nonlocal elapsed
            calls.append((command, kwargs["timeout"]))
            if command[0] == "/usr/bin/logger":
                elapsed += 0.5
                return subprocess.CompletedProcess(command, 0)
            return subprocess.CompletedProcess(command, 0, stdout=b"[[], false]")

        with patch.object(native, "time", Mock(monotonic=lambda: elapsed)), patch.object(native.subprocess, "run", run):
            self.assertEqual(native.observe_ipc(window, 456, probe_timeout=60), (frozenset(), False))
        self.assertEqual([timeout for _, timeout in calls], [2.0, 1.5])
        self.assertEqual(float(calls[-1][0][-1]), window.deadline - probe.IPC_PROBE_GRACE_SECONDS)

    def test_native_ipc_window_requires_both_witnesses(self):
        pid = os.getpid()
        cases = (
            (None, False, (frozenset(), False)),
            (None, True, (frozenset({"com.apple.securityd"}), True)),
            ("start", False, None),
            ("end", False, None),
        )
        for missing_witness, auth, expected in cases:
            with self.subTest(missing_witness=missing_witness, auth=auth):
                events = []

                # The host can drop or withhold unified log records even when Seatbelt works.
                def run(command, **_):
                    if command[:3] == ["/usr/bin/logger", "-t", "agent-subprocess-live"]:
                        message = command[3]
                        if message.rsplit(":", 1)[-1] != missing_witness:
                            events.append({"eventMessage": message})
                        return subprocess.CompletedProcess(command, 0)
                    self.assertEqual(command[:5], [sys.executable, "-I", "-B", str(native.PROBE_SCRIPT), "ipc"])
                    start, _, marker, child_pid, mode, _deadline = command[5:]
                    self.assertEqual((start, marker, child_pid, mode),
                                     (window.start, window.marker, str(pid), "auth" if auth else "fixture"))
                    try:
                        verdict = probe.ipc_from_events(events, marker, pid, auth)
                    except ValueError:
                        return subprocess.CompletedProcess(command, 125)
                    return subprocess.CompletedProcess(command, 0, stdout=json.dumps(verdict).encode())

                with patch.object(native.subprocess, "run", side_effect=run):
                    window = native.begin_ipc()
                    if auth:
                        events.extend([
                            {"eventMessage": f"Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd"},
                            {"processID": pid, "eventMessage": "refresh token requested"},
                        ])
                    if missing_witness:
                        with self.assertRaisesRegex(native.Unestablished, "IPC diagnostics were incomplete"):
                            native.observe_ipc(window, pid, auth=auth)
                    else:
                        self.assertEqual(native.observe_ipc(window, pid, auth=auth), expected)

if __name__ == "__main__":
    unittest.main()
