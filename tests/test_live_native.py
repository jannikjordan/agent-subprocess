"""Regression tests for the native elevated launch interlock."""

import errno
import io
import json
import os
import re
import runpy
import subprocess
import sys
import threading
import time
import unittest
import uuid
from contextlib import closing, redirect_stderr, redirect_stdout
from dataclasses import replace
from datetime import datetime, timedelta
from pathlib import Path, PurePosixPath
from unittest.mock import Mock, patch

import test_live_run as base

import live_boundary as boundary
import live_native as native
import live_probe as probe

harness = base.live_run


def kernel_message(message):
    return {"eventMessage": message, "processID": 0, "senderImagePath": "/usr/lib/Sandbox"}


def require_unified_log(test):
    """Check that the host can read a marker from a fresh unified log window."""
    if sys.platform != "darwin":
        test.skipTest("macOS unified log is unavailable on this platform")
    marker = f"agent-subprocess-log-canary-{uuid.uuid4()}"
    start = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    try:
        subprocess.run(
            ["/usr/bin/logger", "-t", "agent-subprocess-live", marker],
            env={}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            check=True, timeout=2,
        )
    except (OSError, subprocess.SubprocessError):
        test.skipTest("macOS logger could not write the test marker")
    end = (datetime.now() + timedelta(seconds=1)).strftime("%Y-%m-%d %H:%M:%S")
    try:
        for _ in range(3):
            query = subprocess.run(
                ["/usr/bin/log", "show", "--start", start, "--end", end, "--info", "--debug", "--loss",
                 "--style", "ndjson", "--predicate", f'eventMessage == "{marker}"'],
                env={}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                check=True, timeout=3,
            )
            events = map(json.loads, query.stdout.splitlines())
            if any(isinstance(event, dict) and event.get("eventMessage") == marker for event in events):
                return
            time.sleep(0.1)
    except (OSError, ValueError, subprocess.SubprocessError):
        test.skipTest("macOS unified log query is unavailable")
    test.skipTest("macOS unified log did not deliver the test marker within its window")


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
            "Diagnose Claude help, version, TLS, or Keychain with a disposable home on macOS.\n\nUsage: live-claude-probe"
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
        self.assertTrue(all(call.kwargs == {"port": server.server_address[1], "startup": True, "tls_probe": False}
                            for call in wrap.call_args_list))
        self.assertEqual(spawn.call_count, 2)
        self.assertTrue(all(call.args[0] == boundary.acknowledged_command(command) for call in spawn.call_args_list))
        baseline, bare = [call.kwargs["env"] for call in spawn.call_args_list]
        self.assertEqual(baseline["HTTPS_PROXY"], "http://127.0.0.1:49152")
        self.assertEqual(set(bare), {"HOME", "PATH", "TMPDIR", "LIVE_START_FD"})
        self.assertEqual(output.getvalue(), "".join(
            f"mode={mode}\nexit code=0\nstdout bytes=5\n" for mode in ("baseline", "bare-env")
        ))

    def test_tls_diagnostic_reports_curl_class_without_output(self):
        script = str(base.SCRIPT.with_name("live-claude-probe"))
        executable = Path(sys.executable).resolve()
        command = [str(executable), "-I", "-B", "-c",
                   "import sys; print('Error opening private detail: Operation not permitted', file=sys.stderr); "
                   "print('Auto configuration failed', file=sys.stderr); "
                   "print('live-tls 1 200 000 0.000100 0.000000 0', file=sys.stderr); sys.exit(1)"]
        success = [str(executable), "-I", "-B", "-c",
                   "import sys; print('live-tls 0 200 404 0.000100 0.000200 0', file=sys.stderr)"]
        proxy = Mock(port=49152)
        proxy.close.return_value = True
        proxy.counts.return_value = {"tunnels": 1, "rejected": 0}
        proxy.connect_status.return_value = dict.fromkeys(
            ("connect_received", "host_allowed", "upstream_connected"), True,
        )
        window = Mock(marker="probe-fixture", start="start")
        start, end = ({"eventMessage": f"probe-fixture:{edge}"} for edge in ("start", "end"))
        inventories = []

        def fake_sandbox(profile, args, inventory, **options):
            self.assertTrue(options["tls_probe"])
            inventories.append(inventory)
            return boundary.acknowledged_command(args)

        def logs(_start, _end, _option, predicate, **options):
            if len(inventories) == 1:
                pid = re.search(r'CONTAINS "\((\d+)\)"', predicate)[1]
                prefix = f"Sandbox: curl({pid}) System Policy: deny(1) "
                targets = (inventories[0].run / "private-file", Path.home() / "private-file",
                           Path("/var/folders/fixture/private-file"), Path("/somewhere/private-file"))
                return [
                    start, kernel_message(prefix + "mach-lookup com.apple.trustd"),
                    kernel_message(prefix + "mach-lookup com.apple.securityd"),
                    *(kernel_message(prefix + f"file-read-data {target}") for target in targets), end,
                ]
            return [start, end]

        with (
            patch.object(sys, "argv", [script, "tls"]),
            patch.object(boundary, "preflight", return_value=None),
            patch.object(native, "native_binary", return_value=executable),
            patch.object(native.NativePlan, "tls_argv", side_effect=[command, success]) as argv,
            patch.object(native, "begin_ipc", return_value=window),
            patch.object(probe, "log_events", side_effect=logs),
            patch.object(boundary, "ConnectProxy", return_value=proxy) as connect,
            patch.object(boundary, "wrapped_command", side_effect=fake_sandbox),
            redirect_stdout(io.StringIO()) as output,
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 0)
        self.assertEqual(argv.call_count, 2)
        self.assertTrue(all(call.kwargs == {"show_error": True} for call in argv.call_args_list))
        self.assertEqual([call.args for call in connect.call_args_list], [(native.HOSTS["claude"],)] * 2)
        self.assertEqual(proxy.close.call_count, 2)
        self.assertEqual([inventory.mach for inventory in inventories], [(), ("com.apple.trustd",)])
        proxy_line = "proxy connect_received=true host_allowed=true upstream_connected=true\n"
        self.assertEqual(output.getvalue(), (
            "exit code=1\nerror class=tls-library-config\nstage=tls-handshake\n" + proxy_line
            + "first stderr class=other\n"
            + "mach-lookup com.apple.trustd\nmach-lookup <other>\n"
            "file-read-data <run-root>\nfile-read-data <home>\nfile-read-data <private-var-folders>\n"
            "file-read-data <other>\nexit code=0\nerror class=none\nstage=http-status\n" + proxy_line
        ))

    def test_tls_stage_uses_proxy_witnesses_when_curl_cannot_report(self):
        script = runpy.run_path(str(base.SCRIPT.with_name("live-claude-probe")))
        proxy = {"connect_received": False, "client_tunnel_data": False}
        cases = (
            (1, b"", "pre-connect"),
            (6, b"live-tls 6 000 000 0.000000 0.000000 0", "dns"),
            (7, b"live-tls 7 000 000 0.000000 0.000000 0", "proxy-connect"),
            (60, b"live-tls 60 200 000 0.000100 0.000000 20", "trust-evaluation"),
        )
        for code, stderr, stage in cases:
            with self.subTest(stage=stage):
                curl_code, report = script["curl_evidence"](code, stderr)
                self.assertEqual(script["tls_stage"](curl_code, report, proxy), stage)
        proxy["connect_received"] = True
        self.assertEqual(script["tls_stage"](None, None, proxy), "proxy-connect")
        proxy["client_tunnel_data"] = True
        self.assertEqual(script["tls_stage"](None, None, proxy), "tls-handshake")

    def test_tls_stderr_class_uses_only_the_first_line(self):
        classify = runpy.run_path(str(base.SCRIPT.with_name("live-claude-probe")))["first_stderr_class"]
        for stderr, expected in (
            (b"Auto configuration failed\nprivate library details", "tls-library-config"),
            (b"curl: option --private-option: is unknown", "usage-error"),
            (b"curl: (6) Could not resolve host: private.invalid", "dns"),
            (b"curl: (7) Failed to connect to 127.0.0.1: private information", "proxy-refused"),
            (b"curl: (56) CONNECT tunnel failed, response 403", "proxy-refused"),
            (b"curl: (56) CONNECT tunnel failed, response 407", "auth"),
            (b"curl: (35) private TLS library details", "tls"),
            (b"private information\ncurl: (60) certificate verification failed", "other"),
            (b"\ncurl: (6) Could not resolve host: private.invalid", "other"),
            (b"", "other"),
        ):
            with self.subTest(expected=expected):
                self.assertEqual(classify(stderr), expected)

    def test_keychain_diagnostic_separates_legacy_candidates_from_kernel_without_showing_targets(self):
        script = runpy.run_path(str(base.SCRIPT.with_name("live-claude-probe")))
        window = Mock(marker="probe-fixture", start="start")
        events = [
            {"eventMessage": "probe-fixture:start"},
            {"eventMessage": "Sandbox: security(123) deny(1) mach-lookup com.apple.securityd"},
            kernel_message("Sandbox: security(123) System Policy: deny(1) mach-lookup com.apple.trustd"),
            kernel_message("Sandbox: security(123) deny(1) file-read-data /private/fixture"),
            {"eventMessage": "probe-fixture:end"},
        ]
        with patch.object(probe, "log_events", return_value=events), redirect_stdout(io.StringIO()) as output:
            script["show_denials"](window, 123, keychain=True)
        self.assertEqual(output.getvalue().splitlines(), [
            "mach-lookup <redacted>", "mach-lookup <redacted>", "file-read-data <redacted>",
            "ipc candidate classes=keychain,trust", "ipc kernel classes=trust", "ipc legacy-format classes=keychain",
        ])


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

    def test_codex_backend_does_not_treat_unreadable_config_as_absent(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        codex.credential.touch(mode=0o600)
        blocked = self.run / ".codex" / "config.toml"
        real_lstat = os.lstat

        def lstat(path, *args, **kwargs):
            if Path(path) == blocked:
                raise PermissionError("fixture cannot inspect config")
            return real_lstat(path, *args, **kwargs)

        with patch.object(os, "lstat", side_effect=lstat), self.assertRaises(PermissionError):
            codex.backend()

    def test_codex_user_config_is_one_layer_for_a_workspace_under_home(self):
        codex = SyntheticPlan("codex", self.home / harness.CODEX_WORKSPACE / "run-12345678",
                              self.home, self.executable)
        config = codex.store / "config.toml"
        config.write_text('cli_auth_credentials_store = "file"\n')
        codex.credential.touch(mode=0o600)
        (codex.run / "ws").mkdir(parents=True)

        self.assertEqual(codex.config_paths().count(config), 1)
        self.assertEqual(codex.backend(), "file")
        alias = self.root / "home-alias"
        alias.symlink_to(self.home, target_is_directory=True)
        alias_plan = replace(codex, run=alias / codex.run.relative_to(self.home))
        self.assertEqual(alias_plan.backend(), "file")

        outer_config = self.home / "Repository" / ".codex" / "config.toml"
        outer_config.parent.mkdir()
        outer_config.write_text("# separate ancestor config\n")
        checks = {}
        self.assertEqual(codex.backend(checks), "unknown")
        self.assertFalse(checks["no_outer_project_config"])

    def test_codex_backend_diagnostic_checks_the_row_in_the_watchdog_child(self):
        codex = SyntheticPlan("codex", self.run, self.home, self.executable)
        codex.credential.touch(mode=0o600)
        tmp = self.root / "tmp"
        tmp.mkdir()
        row = self.home / harness.CODEX_WORKSPACE / "run-12345678"
        ancestor_config = row.parent / ".codex" / "config.toml"
        ancestor_config.parent.mkdir(parents=True)

        def diagnose():
            result = subprocess.run(
                [sys.executable, "-I", "-B", str(harness.SCRIPT), "probe-codex-backend", "--row-root", str(row)],
                env={"HOME": str(self.home), "TMPDIR": str(tmp), "PATH": "/usr/bin:/bin",
                     "CODEX_HOME": str(self.root / "ignored")},
                stdin=subprocess.DEVNULL, capture_output=True, check=True, timeout=15,
            )
            self.assertEqual(result.stderr, b"")
            return json.loads(result.stdout)

        self.assertEqual(diagnose()["backend"], "file")
        ancestor_config.write_text("# synthetic ancestor config\n")
        result = diagnose()
        self.assertEqual(result["backend"], "unknown")
        self.assertEqual({key for key, passed in result["checks"].items() if not passed},
                         {"no_additional_config", "no_workspace_project_config"})
        self.assertEqual(codex.backend(), "file")
        ancestor_config.unlink()
        codex.credential.chmod(0o644)
        result = diagnose()
        self.assertEqual(result["backend"], "unestablished")
        self.assertFalse(result["checks"]["credential_mode_private"])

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
            "(allow file-read*", "(allow file-write-data file-write-mode", "(deny file-write-create file-write-unlink",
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

    def test_codex_package_reads_and_disk_info_are_exact_and_codex_only(self):
        executable = self.root / "package" / "bin" / "codex"
        executable.parent.mkdir(parents=True)
        executable.touch()
        manifest = executable.parent.parent / "codex-package.json"
        manifest.touch()
        neighbor = manifest.with_name("neighbor.json")
        neighbor.touch()
        package_dirs = tuple(manifest.with_name(name) for name in ("codex-path", "codex-resources"))
        for directory in package_dirs:
            directory.mkdir()
            (directory / "child").touch()
        disk_allow = '(allow system-info (info-type "vfs.disk-space"))'
        for provider in ("codex", "claude"):
            plan = SyntheticPlan(provider, self.run, self.home, executable)
            profile = self.root / f"{provider}-manifest.sb"
            command = boundary.wrapped_command(
                profile, [str(executable)], plan.inventory((self.home,)), port=12345,
            )
            text = profile.read_text()
            keys = [arg.split("=")[0] for arg in command if arg.endswith(f"={manifest}")]
            if provider == "codex":
                self.assertEqual(len(keys), 1)
                self.assertEqual([line for line in text.splitlines() if f'"{keys[0]}"' in line], [
                    f'(allow file-read-metadata file-read-data (literal (param "{keys[0]}")))',
                ])
                self.assertEqual([line for line in text.splitlines() if line.startswith("(allow system-info")],
                                 [disk_allow])
            else:
                self.assertFalse(keys)
                self.assertNotIn(disk_allow, text)
            for directory in package_dirs:
                selectors = [arg.split("=")[0] for arg in command if arg.endswith(f"={directory}")]
                if provider == "codex":
                    self.assertEqual(len(selectors), 1)
                    self.assertEqual([line for line in text.splitlines() if f'"{selectors[0]}"' in line], [
                        f'(allow file-read-metadata (literal (param "{selectors[0]}")))',
                    ])
                else:
                    self.assertFalse(selectors)
                self.assertFalse(any(arg.endswith(f"={directory / 'child'}") for arg in command))
            self.assertFalse(any(arg.endswith(f"={neighbor}") for arg in command))
            etc_rules = {line for line in text.splitlines() if '(literal "/etc' in line
                         or '(literal "/private/etc' in line}
            expected = {f'(allow file-read-metadata (literal "{root}"))' for root in ("/etc", "/private/etc")}
            expected.update(
                f'(allow file-read-metadata file-read-data (literal "{root}/codex/{name}"))'
                for root in ("/etc", "/private/etc")
                for name in ("config.toml", "requirements.toml", "managed_config.toml")
            )
            self.assertEqual(etc_rules, expected if provider == "codex" else set())
            params = {name: path for name, path in (arg.split("=", 1) for arg in command if arg.startswith("PATH"))}
            for name, path in params.items():
                if path == "/private/etc" or path.startswith("/private/etc/"):
                    self.assertNotIn(f'(subpath (param "{name}"))', text)
        manifest.unlink()
        manifest.symlink_to(neighbor)
        with self.assertRaisesRegex(boundary.ProfileBuildError, "canonical"):
            boundary.wrapped_command(
                self.root / "aliased.sb", [str(executable)],
                SyntheticPlan("codex", self.run, self.home, executable).inventory((self.home,)), port=12345,
            )

    def test_codex_signed_in_startup_grants_are_scoped(self):
        executable = self.root / "package" / "bin" / "codex"
        executable.parent.mkdir(parents=True)
        executable.touch()
        (executable.parent.parent / "codex-package.json").touch()
        helper = executable.with_name("codex-code-mode-host")
        helper.touch()
        for provider, signed_in in (("codex", True), ("codex", False), ("claude", True)):
            with self.subTest(provider=provider, signed_in=signed_in):
                plan = SyntheticPlan(provider, self.run, self.home, executable)
                if provider == "codex":
                    (plan.store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
                profile = self.root / f"{provider}-{signed_in}.sb"
                command = boundary.wrapped_command(
                    profile, [str(executable)], plan.inventory((plan.store,), signed_in=signed_in), port=12345,
                )
                text = profile.read_text()
                params = dict(arg.split("=", 1) for arg in command if arg.startswith("PATH"))

                def grants(path):
                    return {line.replace(f'(param "{key}")', '"fixture"')
                            for key, value in params.items() if value == str(path)
                            for line in text.splitlines() if f'"{key}"' in line}

                tmp = plan.store / "tmp"
                if provider == "codex" and signed_in:
                    self.assertIn('(allow file-read-data (literal "/dev/urandom"))', text)
                    self.assertEqual(grants(tmp), {'(allow file-read-metadata file-write-create (literal "fixture"))'})
                    self.assertEqual(grants(tmp / "arg0-macos"), {
                        '(allow file-read-metadata file-read-data file-write-create file-write-data file-write-mode '
                        'file-write-unlink (subpath "fixture"))', '(deny file-write-unlink (literal "fixture"))',
                    })
                    self.assertIn('(allow file-read-metadata file-read-data (literal "fixture"))',
                                  grants(executable.parent))
                    self.assertEqual(grants(helper), {'(allow file-read-metadata (literal "fixture"))'})
                else:
                    self.assertNotIn("/dev/urandom", text)
                    self.assertFalse(grants(tmp) | grants(tmp / "arg0-macos") | grants(helper))
                    self.assertNotIn('(allow file-read-metadata file-read-data (literal "fixture"))',
                                     grants(executable.parent))
                self.assertFalse(any("(subpath " in line for line in grants(executable.parent)))
                self.assertNotIn("/private/etc/passwd", text)
                self.assertNotIn("opendirectoryd", text)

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
        events = [kernel_message(message) for message in (
            "fixture:start",
            "1 duplicate report for Sandbox: cli(123) deny(1) mach-lookup com.apple.securityd",
            "Sandbox: cli(123) deny(1) mach-lookup com.apple.trustd.agent",
            "Sandbox: cli(1123) deny(1) mach-lookup com.apple.SecurityServer",
            "fixture:end",
            "Sandbox: cli(123) deny(1) mach-lookup com.apple.SecurityServer",
        )]
        self.assertEqual(probe.ipc_from_events(events, "fixture", 123, False),
                         (["com.apple.securityd", "com.apple.trustd.agent"], False))
        with self.assertRaises(ValueError):
            probe.ipc_from_events(events[:4], "fixture", 123, False)

    def test_codex_denials_are_reduced_in_the_same_pid_and_marker_window(self):
        run = PurePosixPath("/private/tmp/run-fixture")
        probe_home = run / "home" / "codex-probe-fixture"
        home = PurePosixPath("/Users/fixture")
        source = """
import json, sys
predicate = sys.argv[sys.argv.index("--predicate") + 1]
assert "(456) deny(" in predicate and ' for Sandbox: ' in predicate
assert 'CONTAINS "mach-lookup "' not in predicate
for message in (
    "Sandbox: codex(456) deny(1) file-read-data /tmp/outside-window",
    "fixture:start",
    "2 duplicate reports for Sandbox: codex(456) System Policy: deny(1) file-write-create /tmp/run-fixture/tmp/state_5.sqlite-wal",
    "Sandbox: codex(456) deny(1) file-read-data /System/Volumes/Data/Users/fixture/private-value",
    "Sandbox: codex(456) deny(1) file-write-data /tmp/run-fixture/home/codex-probe-fixture/private-value",
    "Sandbox: codex(457) deny(1) file-read-data /private/var/folders/ignored",
    "Sandbox: codex(456) deny(1) private-operation /raw/private-value",
    "fixture:end",
    "Sandbox: codex(456) deny(1) file-read-data /etc/ssl/openssl.cnf",
):
    print(json.dumps({"eventMessage": message, "processID": 0, "senderImagePath": "/usr/lib/Sandbox"}))
"""
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", source)):
            self.assertEqual(
                probe.ipc("start", "end", "fixture", 456, False, denial_context=(run, probe_home, home)),
                ([], False, ["file-read-data:home", "file-write-create:sqlite",
                             "file-write-data:probe-home", "other-op:other"]),
            )

    def test_codex_live_log_captures_startup_denials_without_using_log_history(self):
        run = PurePosixPath("/private/tmp/run-fixture")
        probe_home = run / "home" / "codex-probe-fixture"
        home = PurePosixPath("/Users/fixture")
        manifest = PurePosixPath("/opt/fixture/codex-package.json")
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb", buffering=0) as writer:
            process = Mock(stdout=reader, **{"poll.return_value": None})

            def emit(window, edge):
                def event(message, pid=0, **source):
                    writer.write(json.dumps({"eventMessage": message, "processID": pid, **source}).encode() + b"\n")

                if edge == "start":
                    event("Sandbox: codex(456) deny(1) file-read-data /private/var/folders/old")
                    event(f"{window.marker}:start")
                    return
                event("Sandbox: codex(456) deny(1) system-info vfs.disk-space")
                event(f"2 duplicate reports for Sandbox: codex(456) deny(1) file-read-metadata {manifest}")
                event(f"Sandbox: codex(456) deny(1) file-read-metadata {manifest.with_name('codex-path')}")
                event(f"Sandbox: codex(456) deny(1) file-read-metadata {manifest.with_name('codex-resources')}")
                event("Sandbox: codex(456) deny(1) file-read-data /etc/codex/config.toml")
                event("Sandbox: codex(456) deny(1) file-read-data /dev/urandom")
                event(f"Sandbox: codex(456) deny(1) file-read-data {manifest.parent / 'bin'}")
                event(f"Sandbox: codex(456) deny(1) file-read-metadata {manifest.parent / 'bin/codex-code-mode-host'}")
                event(f"Sandbox: codex(456) deny(1) file-read-metadata {home / '.codex/tmp/arg0-macos'}")
                event("Sandbox: codex(457) deny(1) file-read-data /private/var/folders/wrong-pid")
                event("Sandbox: codex(456) deny(1) mach-lookup com.apple.securityd", pid=456)
                event("Showing authorization dialog", pid=450, processImagePath="/usr/libexec/SecurityAgent")
                event(f"{window.marker}:end")
                event("Sandbox: codex(456) deny(1) file-read-data /etc/ssl/openssl.cnf")

            with (
                patch.object(probe.subprocess, "Popen", return_value=process) as spawn,
                patch.object(native.IpcWindow, "emit", autospec=True, side_effect=emit),
                patch.object(native.subprocess, "run", side_effect=AssertionError("Queried log history")),
                patch.object(native.time, "sleep"),
            ):
                window = native.begin_ipc(codex_name="codex", authenticated=True)
                try:
                    services, issue, denials = native.observe_ipc(
                        window, 456, auth=True, provider_trace=True, denial_context=(run, probe_home, home, manifest),
                    )
                finally:
                    window.close()
            self.assertEqual((services, issue, denials), (
                frozenset(), True, ["file-read-data:codex-bin", "file-read-data:managed-config",
                                     "file-read-data:urandom", "file-read-metadata:codex-arg0",
                                     "file-read-metadata:codex-code-mode-host",
                                     "file-read-metadata:codex-package.json", "file-read-metadata:codex-path",
                                     "file-read-metadata:codex-resources", "system-info:vfs.disk-space"],
            ))
            self.assertIn("stream", spawn.call_args.args[0])
            self.assertIn('sender == "Sandbox"', spawn.call_args.args[0][-1])
            self.assertIn('process IN {', spawn.call_args.args[0][-1])
            process.kill.assert_called_once_with()
            self.assertFalse(window.stream.events)

    def test_ipc_query_collects_provider_refresh_and_kernel_denial(self):
        source = """
import json, sys
start = sys.argv[sys.argv.index("--start") + 1]
end = sys.argv[sys.argv.index("--end") + 1]
assert (start, end) == ("2026-12-11 13:01:00", "2026-12-11 13:02:00")
assert "--loss" in sys.argv
if "--process" in sys.argv:
    pid = int(sys.argv[sys.argv.index("--process") + 1])
    assert pid == 456
    print(json.dumps({"processID": pid, "eventMessage": "Refreshing token"}))
else:
    predicate = sys.argv[sys.argv.index("--predicate") + 1]
    assert "(456) deny(" in predicate and 'process IN {' in predicate
    assert ' for Sandbox: ' in predicate
    for message in ("fixture:start", "1 duplicate report for Sandbox: codex(456) deny(1) mach-lookup com.apple.securityd",
                    "fixture:end"):
        print(json.dumps({"eventMessage": message, "processID": 0, "senderImagePath": "/usr/lib/Sandbox"}))
"""
        start, end = "2026-12-11 13:01:00", "2026-12-11 13:02:00"
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", source)):
            self.assertEqual(probe.ipc(start, end, "fixture", 456, True), (["com.apple.securityd"], True))
        refused = source.replace("assert pid == 456", "sys.exit(1)")
        with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", refused)):
            with self.assertRaisesRegex(ValueError, "unavailable"):
                probe.ipc(start, end, "fixture", 456, True)
            self.assertEqual(probe.ipc(start, end, "fixture", 456, True, provider_trace=True),
                             (["com.apple.securityd"], False))
        empty = source.replace('print(json.dumps({"processID": pid, "eventMessage": "Refreshing token"}))', "pass")
        for log in (empty, source.replace("Refreshing token", "thread/start completed"),
                    source.replace("Refreshing token", "log text quotes 'account/read'")):
            with patch.object(probe, "LOG_COMMAND", (sys.executable, "-c", log)):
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
            {"eventMessage": "fixture:end", "timestamp": "2026-12-11 13:10:00"},
        ]
        self.assertEqual(probe.ipc_from_events(events, "fixture", 123, True), ([], True))
        with self.assertRaises(ValueError):
            probe.ipc_from_events([events[0], {"eventType": "lossEvent"}, events[-1]], "fixture", 123, True)
        events[1]["eventMessage"] = "<private>"
        with self.assertRaises(ValueError):
            probe.ipc_from_events(events, "fixture", 123, True)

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

    def test_only_the_system_curl_tls_probe_can_read_libressl_config(self):
        argv = self.plan.tls_argv(12345)
        inventory = self.plan.inventory(())
        config = "/private/etc/ssl/openssl.cnf"
        grant = f'(allow file-read-data file-read-metadata (literal "{config}"))'
        real_is_file = Path.is_file

        def is_file(path):
            return path == Path("/usr/bin/curl") or real_is_file(path)

        profiles = {}
        with patch.object(Path, "is_file", is_file):
            for kind, probe_flag, args in (
                ("tls", True, argv), ("launch", False, argv), ("fixture", True, [str(self.executable)]),
            ):
                profile = self.root / f"{kind}.sb"
                command = boundary.wrapped_command(
                    profile, args, inventory, port=12345, startup=True, tls_probe=probe_flag,
                )
                profiles[kind] = profile.read_text()
                if kind == "tls":
                    params = dict(arg.split("=", 1) for arg in command if arg.startswith("PATH"))
                    for folder in ("/private/etc", "/private/etc/ssl"):
                        name, = (name for name, value in params.items() if value == folder)
                        self.assertIn(f'(allow file-read-metadata (literal (param "{name}")))', profiles[kind])
        self.assertEqual([line for line in profiles["tls"].splitlines() if config in line], [grant])
        self.assertIn('(allow file-read-metadata (literal "/etc"))', profiles["tls"])
        self.assertNotIn(config, profiles["launch"])
        self.assertNotIn(config, profiles["fixture"])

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

    def test_signed_out_probe_reports_protocol_steps_without_replies(self):
        source = """
import json, sys
case = sys.argv[1]
init = json.loads(input())
if case == "initialize":
    print("Error: failed to open sqlite database at private fixture", file=sys.stderr, flush=True)
    sys.exit(0)
if case == "permissions":
    print('mkdir "/tmp/run-fixture/home/probe/tmp/private value": Operation not permitted',
          file=sys.stderr, flush=True)
    print("open /Users/fixture/private: Permission denied", file=sys.stderr, flush=True)
    sys.exit(0)
if case == "unnamed":
    sys.stderr.write("Error: Permission denied (os error 13)")
    sys.exit(0)
if case == "managed":
    print('open "/etc/codex/requirements.toml": Operation not permitted (os error 1)', file=sys.stderr)
    sys.exit(1)
if case == "rpc":
    print(json.dumps({"id": init["id"], "error": {"code": -32602, "message": "private fixture"}}), flush=True)
    sys.exit(0)
print(json.dumps({"id": init["id"], "result": {}}), flush=True)
assert json.loads(input())["method"] == "initialized"
request = json.loads(input())
assert request["method"] == "account/read" and request["params"] == {"refreshToken": False}
if case == "read":
    sys.exit(0)
print(json.dumps({"target": "codex_app_server::message_processor", "level": "TRACE", "fields": {
    "message": "app-server request: account/read", "connection_id": "ConnectionId(1)", "request_id": "Integer(2)",
}}), file=sys.stderr, flush=True)
print(json.dumps({"id": request["id"], "result": {
    "account": None if case != "state" else {"type": "apiKey", "extra": "private fixture"},
    "requiresOpenaiAuth": True,
}}), flush=True)
assert sys.stdin.read() == ""
sys.exit(42 if case == "shutdown" else 0)
"""
        for case, expected, diagnostic in (
            ("initialize", probe.ACCOUNT_INITIALIZE_FAILED, {"error_class": "sqlite"}),
            ("permissions", probe.ACCOUNT_INITIALIZE_FAILED, {
                "error_class": "permission-denied", "permission_path": "codex-home-tmp", "permission_verb": "mkdir",
            }),
            ("unnamed", probe.ACCOUNT_INITIALIZE_FAILED, {
                "error_class": "permission-denied", "permission_path": "none", "permission_verb": "none",
            }),
            ("managed", probe.ACCOUNT_INITIALIZE_FAILED, {
                "error_class": "managed-config-denied", "permission_path": "managed-config", "permission_verb": "open",
            }),
            ("rpc", probe.ACCOUNT_INITIALIZE_FAILED, {"error_class": "rpc-invalid-params"}),
            ("read", probe.ACCOUNT_READ_FAILED, None),
            ("shutdown", probe.ACCOUNT_SHUTDOWN_FAILED, None),
            ("state", probe.ACCOUNT_NOT_SIGNED_OUT, None), ("ok", 1, None),
        ):
            with self.subTest(case=case):
                result = subprocess.run(
                    [sys.executable, "-I", "-B", str(native.PROBE_SCRIPT), "backend",
                     str(time.monotonic() + 4), "/private/tmp/run-fixture", "/private/tmp/run-fixture/home/probe",
                     "/Users/fixture", sys.executable, "-I", "-B", "-c", source, case],
                    capture_output=True, timeout=5,
                )
                self.assertEqual(result.returncode, expected)
                pid, *frames = map(json.loads, result.stdout.splitlines())
                self.assertEqual(set(pid), {"pid"})
                self.assertEqual(frames, [] if diagnostic is None else [diagnostic])
                self.assertEqual(result.stderr, b"")
        self.assertEqual(probe.account([str(self.root / "missing")], signed_out=True), probe.ACCOUNT_SPAWN_FAILED)

    def test_signed_out_probe_checks_managed_paths_for_a_bare_eperm(self):
        codex_home = self.run / "home"
        capture = io.StringIO()
        original_open = os.open

        def open_path(path, flags, *args, **kwargs):
            if path == Path("/etc/codex/config.toml"):
                raise FileNotFoundError(errno.ENOENT, "fixture")
            if path == Path("/etc/codex/requirements.toml"):
                raise PermissionError(errno.EPERM, "fixture")
            return original_open(path, flags, *args, **kwargs)

        with (
            patch.dict(os.environ, {"CODEX_HOME": str(codex_home)}),
            patch.object(probe.os, "open", side_effect=open_path),
            redirect_stdout(capture),
        ):
            code = probe.account(
                [sys.executable, "-I", "-B", "-c",
                 "import sys; input(); print('Error: Operation not permitted (os error 1)', file=sys.stderr)"],
                signed_out=True, report_pid=True, permission_context=(self.run, codex_home, self.home),
            )
        self.assertEqual(code, probe.ACCOUNT_INITIALIZE_FAILED)
        self.assertEqual(json.loads(capture.getvalue().splitlines()[-1]), {
            "error_class": "managed-config-denied", "permission_path": "managed-config", "permission_verb": "open",
        })

    def test_permission_error_details_recognize_only_fixed_path_and_verb_labels(self):
        run = PurePosixPath("/Users/fixture/work/run")
        probe_home = run / "home" / "codex-probe-fixture"
        home = PurePosixPath("/Users/fixture")
        for line, path, verb in (
            (b'open "/System/Volumes/Data/Users/fixture/work/run/home/codex-probe-fixture/installation_id"',
             "codex-home", "open"),
            (b"creation of /Users/fixture/work/run/tmp/private", "run-tmp", "create"),
            (b"renaming /Users/fixture/work/run/ws/private", "run-root", "rename"),
            (b"lock_shared /Users/fixture/private", "real-home", "lock"),
            (b"fchmod /etc/ssl/private", "system", "chmod"),
            (b"cannot access /outside/private/mkdir", "other", "none"),
            (b"https://example.invalid/path: operation not permitted", "none", "none"),
        ):
            with self.subTest(path=path, verb=verb):
                self.assertEqual(probe.permission_details(line, run, probe_home, home), {
                    "permission_path": path, "permission_verb": verb,
                })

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
                watch.probe_only = False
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
        watch.probe_only = False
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
        watch.probe_only = False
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
        watch.probe_only = False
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

    def test_native_probe_only_stops_after_the_same_keychain_fallback(self):
        watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
        watch.probe_only = True
        watch.native = self.plan
        watch.row_blocked = None
        watch.ipc = frozenset()
        help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"

        def signed_out_probe(invocation, kind):
            if kind == "help":
                return 0, help_text
            if kind == "security_probe":
                watch.ipc = native.KEYCHAIN_IPC
            return 1, b""

        watch._probe_call = Mock(side_effect=signed_out_probe)
        with patch.object(native, "keychain_item", return_value=True) as lookup:
            watch._native_gate()
        lookup.assert_called_once_with(b"Claude Code-credentials")
        self.assertEqual([call.args[1] for call in watch._probe_call.call_args_list],
                         ["help", "ipc_probe", "security_probe"])

    def test_keychain_discovery_runs_a_single_fallback_in_both_campaign_modes(self):
        help_text = " ".join(native.CLAUDE_FLAGS).encode() + b" --session-id --model --permission-mode"
        for probe_only in (True, False):
            with self.subTest(probe_only=probe_only):
                watch = harness.ElevatedWatchdog.__new__(harness.ElevatedWatchdog)
                watch.probe_only = probe_only
                watch.native = self.plan
                watch.row_blocked = None
                watch.ipc = frozenset()
                invocations = []

                def signed_out_probe(invocation, kind):
                    invocations.append((kind, invocation))
                    if kind == "help":
                        return 0, help_text
                    return (44 if kind == "security_probe" else 1), b""

                watch._probe_call = signed_out_probe
                with patch.object(native, "keychain_item", return_value=True) as lookup:
                    with self.assertRaisesRegex(native.Unestablished, "did not establish its Keychain IPC"):
                        watch._native_gate()
                kinds = ["help", "ipc_probe", "security_probe"]
                self.assertEqual([kind for kind, _ in invocations], kinds)
                lookup.assert_called_once_with(b"Claude Code-credentials")

    def test_python_profile_reports_runtime_overlap_before_writing(self):
        prefix = self.root / "python-runtime"
        protected = prefix / "protected"
        protected.mkdir(parents=True)
        profile = self.root / "runtime-profile.sb"
        inventory = self.plan.inventory((protected,))
        with patch.object(sys, "base_prefix", str(prefix)), self.assertRaises(boundary.ProfileBuildError) as error:
            boundary.wrapped_command(profile, [str(self.executable)], inventory, port=49152, startup=True)
        self.assertEqual(error.exception.step, "python-runtime")
        self.assertFalse(profile.exists())

    def test_native_ipc_window_observes_both_witnesses(self):
        require_unified_log(self)
        window = native.begin_ipc()
        services, issue = native.observe_ipc(window, os.getpid())
        self.assertEqual((services, issue), (frozenset(), False))

    def test_native_log_queries_reject_denial_from_userspace_and_collect_refresh(self):
        require_unified_log(self)
        window = native.begin_ipc()
        with subprocess.Popen(
            ["/usr/bin/logger", "-t", "agent-subprocess-live"],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ) as logger:
            pid = logger.pid
            logger.communicate(
                f"Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd\n"
                "refresh token requested\n".encode(), timeout=3,
            )
            self.assertEqual(logger.returncode, 0)
        self.assertEqual(native.observe_ipc(window, pid, auth=True), (frozenset(), True))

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
    def test_ipc_observes_system_policy_trust_denial_from_kernel(self):
        events = [
            {"eventMessage": "fixture:start"},
            {"processID": 0, "senderImagePath": "/usr/lib/Sandbox",
             "eventMessage": "Sandbox: curl(456) System Policy: deny(1) mach-lookup com.apple.trustd"},
            {"processID": 456, "senderImagePath": "/usr/bin/curl",
             "eventMessage": "Sandbox: curl(456) System Policy: deny(1) mach-lookup com.apple.ocspd"},
            {"eventMessage": "fixture:end"},
        ]
        with patch.object(probe, "log_events", return_value=events) as query:
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, False), (["com.apple.trustd"], False))
        self.assertIn('eventMessage CONTAINS "(456) System Policy: deny("', query.call_args.args[3])

    def test_ipc_waits_for_the_exact_end_witness(self):
        open_window = [
            {"eventMessage": "fixture:start"},
            kernel_message("Sandbox: fixture(456) deny(1) mach-lookup com.apple.securityd"),
            {"eventMessage": "other-window:end"},
        ]
        closed_window = [*open_window, {"eventMessage": "fixture:end"}]
        with (
            patch.object(probe, "log_events", side_effect=[open_window] * 3 + [closed_window]) as query,
            patch.object(probe.time, "sleep"),
        ):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, False), (["com.apple.securityd"], False))
        self.assertEqual(query.call_count, 4)
        self.assertTrue(all(call.args[:2] == ("start", "end") for call in query.call_args_list))

    def test_ipc_does_not_retry_a_closed_window_with_log_loss(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        lost = [start, {"eventType": "lossEvent"}, end]
        with (
            patch.object(probe, "log_events", side_effect=[lost, [start, end]]) as query,
            patch.object(probe.time, "sleep"),
        ):
            with self.assertRaisesRegex(ValueError, "Incomplete native diagnostic window"):
                probe.ipc("start", "end", "fixture", 456, False)
        query.assert_called_once()

    def test_keychain_fallback_requeries_the_fixed_window_for_a_late_denial(self):
        start, end = {"eventMessage": "fixture:start"}, {"eventMessage": "fixture:end"}
        denial = kernel_message("Sandbox: security(456) deny(1) mach-lookup com.apple.securityd")
        with (
            patch.object(probe, "log_events", side_effect=[[start, end], [start, denial, end]]) as query,
            patch.object(probe.time, "sleep"),
        ):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, False, wait_for_keychain=True),
                             (["com.apple.securityd"], False))
        self.assertEqual(query.call_count, 2)
        self.assertTrue(all(call.args[:2] == ("start", "end") for call in query.call_args_list))
        predicate = query.call_args.args[3]
        self.assertIn("processID == 0", predicate)
        self.assertNotIn('sender == "Sandbox"', predicate)

    def test_keychain_fallback_does_not_use_events_outside_the_window(self):
        events = [
            {"eventMessage": "fixture:start"},
            {"processID": 0, "senderImagePath": "/usr/lib/OtherSender",
             "eventMessage": "Sandbox: security(456) deny(1) mach-lookup com.apple.securityd"},
            {"eventMessage": "fixture:end"},
            kernel_message("Sandbox: security(456) deny(1) mach-lookup com.apple.securityd"),
        ]
        elapsed = 0.0

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        with (
            patch.object(probe, "KEYCHAIN_LOG_GRACE_SECONDS", 0.2),
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
            patch.object(probe, "log_events", return_value=events),
        ):
            self.assertEqual(probe.ipc("start", "end", "fixture", 456, False, wait_for_keychain=True), ([], False))
        self.assertEqual(elapsed, 0.2)

    def test_ipc_stops_at_the_witness_deadline(self):
        elapsed = 0.0

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        with (
            patch.object(probe, "time", Mock(monotonic=lambda: elapsed, sleep=advance)),
            patch.object(probe, "IPC_LOG_SECONDS", 0.25),
            patch.object(probe, "log_events", return_value=[]) as query,
        ):
            with self.assertRaisesRegex(ValueError, "did not include the end witness"):
                probe.ipc("start", "end", "fixture", 456, False)
        self.assertEqual(elapsed, 0.25)
        self.assertEqual(query.call_count, 3)
        self.assertTrue(all(call.kwargs["deadline"] == 0.25 for call in query.call_args_list))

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
                    start, _, marker, child_pid, mode = command[5:]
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
                            kernel_message(f"Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd"),
                            {"processID": pid, "eventMessage": "refresh token requested"},
                        ])
                    if missing_witness:
                        with self.assertRaisesRegex(native.Unestablished, "IPC diagnostics were incomplete"):
                            native.observe_ipc(window, pid, auth=auth)
                    else:
                        self.assertEqual(native.observe_ipc(window, pid, auth=auth), expected)

if __name__ == "__main__":
    unittest.main()
