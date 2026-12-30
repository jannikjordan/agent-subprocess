"""Exercise the public installer with real curl and a loopback HTTPS fixture."""

import asyncio
import base64
import contextlib
import json
import os
import shlex
import ssl
import subprocess
import sys
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipUnless
from unittest.mock import patch

import test_core_terminal as core_terminal
import test_host_auth as host_auth
from _binaries import FAKE_CLI_VARIABLE, fake_cli, needs_debug_core, real_core
from _scenarios import (
    Handler, ScopedCoreTestMixin, install_sidecar, serve, wait_for_path, wait_until, workspace_directory,
    write_scenario,
)
from agent_subprocess import Client
from agent_subprocess._transport import core_process as _process
from agent_subprocess._transport.core_transport import CoreTransport
from agent_subprocess._install import InstallOperation
from test_host_auth import ELIGIBLE, HANDSHAKE, LOGIN_ID, OUT, challenge, completed, read_account, start

_HOSTS = {
    "claude": ("claude.ai", "downloads.claude.ai"),
    "codex": ("chatgpt.com", "releases.openai.com"),
}
_PROXY_NAMES = tuple(
    spelling for name in ("http_proxy", "https_proxy", "all_proxy", "no_proxy")
    for spelling in (name, name.upper())
)


class InstallerFixture(ScopedCoreTestMixin, IsolatedAsyncioTestCase):
    """A private account whose installer and release hosts are the loopback server.

    Windows curl does not trust a certificate made for one test, so it is asked
    for plain HTTP there.
    """

    secure = os.name != "nt"

    async def asyncSetUp(self):
        await super().asyncSetUp()
        real_core()
        self.cli = fake_cli()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home = self.root / "home"
        self.path = self.root / "path"
        for directory in (self.home, self.path, self.home / ".codex", self.home / ".claude"):
            directory.mkdir(mode=0o700)
        self.ca = self.root / "installer-ca.pem"
        tls = self.certificate() if self.secure else None
        self.requests = []
        self.reply = (200, b":\n", {})
        self.before_reply = self.after_reply = lambda: None
        self.served = []
        case = self

        class Bootstrap(Handler):
            protocol_version = "HTTP/1.1"

            def do_GET(self):
                case.requests.append((self.headers["Host"], self.path))
                case.before_reply()
                status, body, headers = case.reply
                for provider, (first, last) in _HOSTS.items():
                    if self.headers["Host"] == first and status != 302:
                        status, body, headers = 302, b"", {"Location": f"https://{last}/{provider}.sh"}
                        break
                self.send_response(status)
                chunked = headers.get("Transfer-Encoding") == "chunked"
                framing = {} if chunked else {"Content-Length": str(len(body))}
                for name, value in {"Connection": "close", **framing, **headers}.items():
                    self.send_header(name, value)
                self.end_headers()
                with contextlib.suppress(BrokenPipeError, ConnectionResetError, ssl.SSLEOFError):
                    if chunked:
                        for offset in range(0, len(body), 16384):
                            chunk = body[offset:offset + 16384]
                            self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
                        self.wfile.write(b"0\r\n\r\n")
                    else:
                        self.wfile.write(body)
                    # Only a reply that could be written was served.
                    case.served.append((status, body, headers))
                    case.after_reply()

        self.port = self.enterContext(serve(Bootstrap, tls))
        self.host_path = os.environ.get("PATH", os.defpath)
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PLAIN": "" if self.secure else "1",
            "USERPROFILE": str(self.home),
            "LOCALAPPDATA": str(self.home / "AppData/Local"),
            "AGENT_SUBPROCESS_CORE_TEST_INSTALL_PORT": str(self.port),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
            "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS": str(self.path),
            "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS": str(self.root / "Applications"),
            "HOME": str(self.home),
            "PATH": str(self.path),
            "CODEX_HOME": str(self.home / ".codex"),
            "CLAUDE_CONFIG_DIR": str(self.home / ".claude"),
        }))
        for name in (*_PROXY_NAMES, "HOMEBREW_PREFIX", "NPM_CONFIG_PREFIX", "PNPM_HOME", "VOLTA_HOME"):
            os.environ.pop(name, None)
        self.client = Client()

    def certificate(self):
        key = self.root / "server-key.pem"
        hosts = ",".join("DNS:" + name for pair in _HOSTS.values() for name in pair)
        subprocess.run(["openssl", "req", "-x509", "-nodes", "-newkey", "rsa:2048",
                        "-days", "1", "-subj", "/CN=Installer test",
                        "-addext", "subjectAltName=" + hosts + ",DNS:blocked.invalid",
                        "-keyout", str(key), "-out", str(self.ca)],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(self.ca, key)
        return tls

    def scenario(self, provider, version, **fields):
        if provider == "codex":
            return {"version": version, "session": {"script": [*HANDSHAKE, *read_account(2, OUT)]}, **fields}
        return {"version": version, "account": {
            "report_config_dir": True, "result": {"loggedIn": False, "authMethod": "none"},
        }, **fields}

    def offer(self, provider, version, **fields):
        source = self.root / f"{provider}-fixture"
        native = (self.home / ".codex/packages/standalone/releases/fixture/bin/codex"
                  if provider == "codex" else self.home / ".local/share/claude/versions/fixture")
        launcher = self.home / ".local/bin" / provider
        install_sidecar(self.cli, source, self.scenario(provider, version, **fields), "probe.jsonl")
        if sys.platform == "linux":
            # Give fixture versions different bytes while preserving ELF execution.
            with source.open("ab") as stream:
                stream.write(version.encode())
        native_path, launcher_path, source_path = map(shlex.quote, map(str, (native, launcher, source)))
        self.reply = (200, (
            "set -eu\n"
            f"mkdir -p {shlex.quote(str(native.parent))} {shlex.quote(str(launcher.parent))}\n"
            f"cp {source_path} {native_path}\n"
            f"cp {source_path}.scenario.json {native_path}.scenario.json\n"
            f"ln -sfn {native_path} {launcher_path}\n"
        ).encode(), {})
        return native


def installer_host(test):
    """Mark tests that need a host with an installer route and the debug core."""
    supported = sys.platform in {"linux", "darwin"} and (sys.platform, os.uname().machine) in {
        ("linux", "x86_64"), ("darwin", "arm64"),
    }
    return needs_debug_core(skipUnless(supported, "Linux x86-64 or macOS arm64 installer required")(test))


@installer_host
class UnixInstallTest(InstallerFixture):
    run_in_test_terminal = host_auth.HostAuthTest.run_in_test_terminal

    async def install(self, provider="codex"):
        return await self.client.install_cli(provider, deadline_seconds=15)

    async def test_recipes_and_sign_in_skip_an_old_path_entry(self):
        for provider, current, old in (
            ("claude", "2.1.353 (Claude Code)", "2.1.350 (Claude Code)"),
            ("codex", "codex-cli 0.179.0", "codex-cli 0.177.9"),
        ):
            with self.subTest(provider=provider):
                install_sidecar(self.cli, self.path / provider, self.scenario(provider, old), "old.jsonl")
                native = self.offer(provider, current)
                result = await self.install(provider)
                self.assertEqual(result.outcome, "installed", result)
                self.assertEqual(result.destination.executable, native)
                self.assertEqual(result.selected, result.destination)
                self.assertEqual([host for host, _ in self.requests[-2:]], list(_HOSTS[provider]))
                if provider == "codex":
                    write_scenario(native.with_suffix(".scenario.json"), self.scenario(provider, current,
                        session={"script": [*HANDSHAKE, start(), challenge("TEST-CODE"),
                                            completed(LOGIN_ID, True), *read_account(3, ELIGIBLE)]}), "login.jsonl")
                    async with self.client.start_sign_in(provider, method="device") as session:
                        async for _ in session.events():
                            pass
                        self.assertEqual((await session.wait()).outcome, "succeeded")

    async def test_the_installer_of_a_plain_child_has_no_terminal(self):
        # The worker repeats the setup under this HOME, where cargo has no crates.
        with patch.dict(os.environ, {"PATH": self.host_path, FAKE_CLI_VARIABLE: str(self.cli)}):
            if await self.run_in_test_terminal():
                return
        recorder = self.root / "recorder"
        core_terminal.record_terminal(recorder, {"version": "synthetic"})
        self.offer("codex", "codex-cli 0.179.0")
        status, script, headers = self.reply
        self.reply = (status, f"{shlex.quote(str(recorder))} --version\n".encode() + script, headers)
        with patch.object(_process, "_spawn_core", core_terminal.plain_child):
            self.assertEqual((await self.install()).outcome, "installed")
        (record,) = core_terminal.terminal_records(recorder)
        self.assertEqual((record["terminal"], record["terminal_after_pty"]), (False, False))
        # The script's shell leads the group.
        self.assertEqual(record["group"], record["parent"])
        self.assertNotEqual(record["session"], os.getsid(0))

    async def test_claude_status_only_path_candidate_is_skipped(self):
        install_sidecar(self.cli, self.path / "claude",
                        self.scenario("claude", "2.1.353 (Claude Code)", help={"omit": ["login"]}),
                        "status-only.jsonl")
        native = self.offer("claude", "2.1.354 (Claude Code)")
        result = await self.install("claude")
        self.assertEqual(result.outcome, "installed", result)
        self.assertEqual(result.selected.executable, native)

    async def test_path_mismatch_and_both_no_op_destinations(self):
        path = self.path / "codex"
        install_sidecar(self.cli, path, self.scenario("codex", "codex-cli 0.179.0"), "path.jsonl")
        self.assertEqual((await self.install()).error.code, "installer_no_change")
        destination = self.offer("codex", "codex-cli 0.180.0")
        result = await self.install()
        self.assertEqual(result.error.code, "installer_selection_mismatch")
        self.assertEqual(result.destination.executable, destination)
        self.assertEqual(result.selected.executable, path)
        self.assertEqual((await self.install()).error.code, "installer_no_change")

    async def test_cancel_releases_claim_for_re_detection_and_retry(self):
        self.reply = (200, b"sleep 30 &\nprintf '%s\n' \"$!\" > child\nwait\n", {})
        task = asyncio.create_task(self.install())
        child = None
        try:
            async def started():
                while True:
                    for marker in self.home.glob("provider-cli-check-*/child"):
                        if raw_pid := marker.read_text():
                            return int(raw_pid)
                    await asyncio.sleep(0.02)

            child = await asyncio.wait_for(started(), 6)
            self.assertEqual((await self.install()).error.code, "installer_busy")
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
        self.assertFalse(list(self.home.glob("provider-cli-check-*")))
        with self.assertRaises(ProcessLookupError):
            os.kill(child, 0)
        codex, _ = await self.client.list_providers(operation="auth")
        self.assertEqual(codex.error.code, "cli_missing")
        self.assertTrue(codex.installer.available)
        self.offer("codex", "codex-cli 0.179.0")
        self.assertEqual((await self.install()).outcome, "installed")

    async def test_only_the_operation_deadline_is_a_timeout_while_verifying(self):
        self.offer("codex", "codex-cli 0.179.0")
        write_scenario(self.root / "codex-fixture.scenario.json",
                       self.scenario("codex", {"hang": True}), "probe.jsonl")
        for deadline, code in ((4, "timeout"), (30, "installer_verification_failed")):
            with self.subTest(deadline=deadline):
                (self.home / ".codex/packages/standalone/releases/fixture/bin/codex").unlink(missing_ok=True)
                result = await self.client.install_cli("codex", deadline_seconds=deadline)
                self.assertEqual(result.error.code, code, result)

    async def test_a_stalled_file_step_does_not_hold_the_result(self):
        for stage, provider, version, deadline, code in (
            ("installer-claim", "codex", "codex-cli 0.179.0", 6, "timeout"),
            ("installer-folder", "codex", "codex-cli 0.179.0", 6, "timeout"),
            ("installer-file", "codex", "codex-cli 0.179.0", 6, "timeout"),
            ("installer-result", "codex", "codex-cli 0.179.0", 8, "timeout"),
            ("installer-removal", "claude", "2.1.354 (Claude Code)", 30, None),
        ):
            with self.subTest(stage=stage):
                gate = self.root / stage
                gate.mkdir()
                self.offer(provider, version)
                with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"{stage}:{gate}"}):
                    try:
                        result = await self.client.install_cli(provider, deadline_seconds=deadline)
                        self.assertTrue((gate / "exited").exists())
                    finally:
                        (gate / "resume").touch()
                self.assertEqual(result.error and result.error.code, code, result)

    @skipUnless(sys.platform == "darwin", "Darwin installer descendant observation")
    async def test_cancel_during_escaped_child_cleanup_returns_typed_error(self):
        steps = json.dumps([
            {"setsid": True}, {"write_pid": "escaped-pid"}, {"touch": "escaped-ready"},
            {"wait_for_file": "release-escaped", "timeout_ms": 15000},
        ])
        helper = shlex.join([str(self.cli), "--fake-cli-grandchild", str(self.home), steps])
        self.reply = (200, (
            f"{helper} &\n"
            """printf '%s\n' "$$" > "$HOME/installer-pid.next"
mv "$HOME/installer-pid.next" "$HOME/installer-pid"
while [ ! -f "$HOME/finish-bootstrap" ]; do sleep 0.02; done
sleep 0.2
"""
        ).encode(), {})

        def reaped(pid):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            return False

        transport = self.scoped_transport(
            real_core(), InstallOperation("codex", 120, False), lambda frame: None,
            watchdog_seconds=5,
        )
        try:
            self.assertTrue(await wait_for_path(self.home / "escaped-ready", 5))
            self.assertTrue(await wait_for_path(self.home / "installer-pid", 1))
            leader = int((self.home / "installer-pid").read_text())
            (self.home / "finish-bootstrap").touch()
            self.assertTrue(await wait_until(lambda: reaped(leader), 3))
            self.assertTrue(list(self.home.glob("provider-cli-check-*")))
            transport.cancel()
            result = (await asyncio.wait_for(transport.result(), 3)).result
            self.assertEqual(result.outcome, "error")
            self.assertEqual(result.error.code, "installer_execution_failed")
            self.assertIn("descendant may still be running", result.error.message)
            self.assertFalse(list(self.home.glob("provider-cli-check-*")))
        finally:
            (self.home / "release-escaped").touch()
            transport.cancel()
            await transport.closed()
            marker = self.home / "escaped-pid"
            if marker.exists():
                child = int(marker.read_text())
                self.assertTrue(await wait_until(lambda: reaped(child), 3))

    async def test_cancel_after_download_prevents_execution(self):
        gate = self.root / "download-gate"
        gate.mkdir()
        marker = self.home / "installer-ran"
        original_script = f"touch {shlex.quote(str(marker))}\n".encode()
        self.reply = (200, original_script, {})
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"installer-downloaded:{gate}"}):
            task = asyncio.create_task(self.install())
            try:
                self.assertTrue(await wait_for_path(gate / "exited", 8))
                self.assertEqual(list(self.requests), [
                    ("chatgpt.com", "/codex/install.sh"),
                    ("releases.openai.com", "/codex.sh"),
                ])
                scripts = list(self.home.glob("provider-cli-check-*/install.sh"))
                self.assertEqual([script.read_bytes() for script in scripts], [original_script])
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 6)
            finally:
                (gate / "resume").touch()
                if not task.done():
                    task.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await task

        self.assertFalse(marker.exists())
        self.assertFalse(list(self.home.glob("provider-cli-check-*")))
        codex, _ = await self.client.list_providers(operation="auth")
        self.assertEqual(codex.error.code, "cli_missing")
        self.assertTrue(codex.installer.available)
        self.offer("codex", "codex-cli 0.179.0")
        self.assertEqual((await self.install()).outcome, "installed")

    async def test_tls_truncation_size_and_blocked_redirect_never_execute(self):
        self.ca.rename(self.root / "untrusted.pem")
        self.assertEqual((await self.install()).error.code, "installer_download_failed")
        self.assertEqual(self.requests, [])
        (self.root / "untrusted.pem").rename(self.ca)
        marker = self.home / "unsafe"
        body = f"touch {shlex.quote(str(marker))}\n".encode()
        for reply, count in [
            ((200, body, {"Content-Length": str(len(body) + 10)}), 2),
            ((200, body + b"\n" * 262144, {}), 2),
            ((200, body + b"\n" * 262144, {"Transfer-Encoding": "chunked"}), 2),
            ((302, b"", {"Location": "https://blocked.invalid/bootstrap.sh"}), 1),
        ]:
            with self.subTest(status=reply[0], count=count):
                self.reply = reply
                self.requests.clear()
                self.assertEqual((await self.install()).error.code, "installer_download_failed")
                self.assertEqual(len(self.requests), count)
                self.assertFalse(marker.exists())
                self.assertFalse(list(self.home.glob("provider-cli-check-*")))

    @skipUnless(sys.platform == "linux", "reads curl argv through Linux procfs")
    async def test_proxy_casing_and_diagnostic_redaction(self):
        requests = []
        secret = "installer-fixture-password"
        arguments = []
        frames = []
        accept_frame = CoreTransport._frame

        async def record_frame(transport, line):
            frames.append(bytes(line))
            await accept_frame(transport, line)

        class Proxy(Handler):
            def do_CONNECT(self):
                requests.append(self.headers.get("Proxy-Authorization"))
                for command in Path("/proc").glob("[0-9]*/cmdline"):
                    try:
                        argv = command.read_bytes().split(b"\0")
                    except OSError:
                        continue
                    if argv[0] == b"/usr/bin/curl" and b"--connect-to" in argv:
                        arguments.extend(argv)
                self.send_error(403)

        with serve(Proxy) as port, patch.object(CoreTransport, "_frame", record_frame):
            proxy = f"http://fixture:{secret}@127.0.0.1:{port}"
            for name in ("https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"):
                with self.subTest(name=name), patch.dict(os.environ, {name: proxy}):
                    with self.assertLogs("agent_subprocess", level="DEBUG") as records:
                        result = await self.install()
                    self.assertEqual(result.error.code, "installer_download_failed")
                    self.assertNotIn(secret, repr(result))
                    self.assertNotIn(secret, "\n".join(records.output))
            for name in ("no_proxy", "NO_PROXY"):
                with self.subTest(name=name), patch.dict(os.environ, {
                    "HTTPS_PROXY": proxy, name: "chatgpt.com,releases.openai.com",
                }):
                    self.assertEqual((await self.install()).error.code, "installer_no_change")
            for name in ("http_proxy", "HTTP_PROXY"):
                with self.subTest(name=name), patch.dict(os.environ, {name: proxy}):
                    self.assertEqual((await self.install()).error.code, "installer_no_change")

        auth = "Basic " + base64.b64encode(f"fixture:{secret}".encode()).decode()
        self.assertEqual(requests, [auth] * 4)
        self.assertTrue(arguments)
        self.assertNotIn(secret.encode(), b" ".join(arguments))
        wire = b"\n".join(frames)
        self.assertNotIn(secret.encode(), wire)
        self.assertNotIn(auth.split()[1].encode(), wire)
        finished = [
            frame["install_cli"] for raw in frames
            if (frame := json.loads(raw))["type"] == "finished"
        ]
        download_errors = [result for result in finished if result["error"]["code"] == "installer_download_failed"]
        self.assertEqual(len(download_errors), 4)

    async def test_gui_inventory_rejects_mismatched_home(self):
        with patch.dict(os.environ, {"HOME": str(self.root)}):
            entries = await self.client.list_providers(operation="auth")
            self.assertTrue(all(entry.installer.reason == "unsafe_home" for entry in entries))
            self.assertEqual((await self.install()).error.reason, "unsafe_home")

    async def test_slow_installer_prerequisites_leave_auth_inventory_intact(self):
        gate = self.root / "prerequisite-gate"
        gate.mkdir()
        executable = self.path / "codex"
        install_sidecar(self.cli, executable, self.scenario("codex", "codex-cli 0.179.0"), "auth.jsonl")
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"installer-home:{gate}"}):
            try:
                codex, _ = await self.client.list_providers(operation="auth", deadline_seconds=3)
                self.assertTrue((gate / "exited").exists())
            finally:
                (gate / "resume").touch()
        self.assertTrue(codex.compatible)
        self.assertEqual(codex.executable, executable)
        self.assertEqual(codex.auth_status, "signed_out")
        self.assertEqual(codex.installer.reason, "prerequisite_check_failed")

    @skipUnless(sys.platform == "darwin", "macOS destination preflight")
    async def test_macos_refuses_homebrew_and_npm_before_downloading(self):
        cask = self.root / "Caskroom" / "codex" / "fixture" / "codex"
        npm = (self.home / ".local/lib/node_modules/@openai/codex/vendor"
               / "aarch64-apple-darwin/bin/codex")
        launcher = self.path / "codex"
        launcher.symlink_to(cask)
        for executable in (cask, npm):
            with self.subTest(package=executable):
                executable.parent.mkdir(parents=True)
                install_sidecar(self.cli, executable, self.scenario("codex", "codex-cli 0.179.0"), "package.jsonl")
                codex, _ = await self.client.list_providers(operation="auth")
                self.assertEqual(codex.executable, executable)
                self.assertEqual(codex.installer.reason, "package_managed_installation")
                self.assertEqual(codex.installer.remedy, "manual_install")
                result = await self.install()
                self.assertEqual(result.error.code, "installer_unavailable")
                self.assertEqual(result.error.reason, codex.installer.reason)
                self.assertEqual(result.remedy, codex.installer.remedy)
                self.assertEqual(result.setup_url, codex.installer.setup_url)
                self.assertTrue(executable.exists())
                if launcher.is_symlink():
                    self.assertEqual(launcher.resolve(), cask)
                    launcher.unlink()
        self.assertEqual(self.requests, [])
        self.assertFalse((self.home / ".local/bin/codex").exists())

        native = self.offer("codex", "codex-cli 0.179.0")
        native.parent.mkdir(parents=True)
        install_sidecar(self.cli, native, self.scenario("codex", "codex-cli 0.179.0"), "native.jsonl")
        native_launcher = self.home / ".local/bin/codex"
        native_launcher.parent.mkdir()
        native_launcher.symlink_to(native)
        codex, _ = await self.client.list_providers(operation="auth")
        self.assertEqual(codex.executable, native)
        self.assertTrue(codex.installer.available)
        self.assertEqual((await self.install()).error.code, "installer_no_change")
        self.assertTrue(npm.exists())
        self.assertTrue(self.requests)

    @skipUnless(sys.platform == "darwin", "macOS account shell")
    async def test_macos_bootstrap_receives_account_shell(self):
        import pwd

        self.reply = (200, b"""printf '%s' "$SHELL" > "$HOME/installer-shell"\n""", {})
        with patch.dict(os.environ, {"SHELL": "/synthetic/untrusted-shell"}):
            result = await self.install()
        self.assertEqual(result.error.code, "installer_no_change")
        self.assertEqual((self.home / "installer-shell").read_text(),
                         pwd.getpwuid(os.getuid()).pw_shell)

    @skipUnless(sys.platform == "darwin", "macOS destination preflight")
    async def test_macos_refuses_unwritable_destination_before_downloading(self):
        destination = self.home / ".local/bin"
        destination.mkdir(parents=True)
        destination.chmod(0o500)
        try:
            result = await self.install()
        finally:
            destination.chmod(0o700)
        self.assertEqual(result.error.code, "installer_verification_failed")
        self.assertIn("not writable", result.error.message)
        self.assertEqual(self.requests, [])

    async def test_invalid_installed_payload_is_refused_and_scratch_removed(self):
        self.reply = (200, b"""
mkdir -p "$HOME/.local/bin" "$HOME/.codex/packages/standalone/releases"
target="$HOME/.codex/packages/standalone/releases/invalid"
printf 'not a native executable\n' > "$target"
chmod 700 "$target"
ln -s "$target" "$HOME/.local/bin/codex"
""", {})
        self.assertEqual((await self.install()).error.code, "installer_verification_failed")
        self.assertFalse(list(self.home.glob("provider-cli-check-*")))

    async def test_timeout_removes_children_and_scratch(self):
        marker = self.home / "child"
        self.reply = (200, b"sleep 30 &\nprintf '%s\n' \"$!\" > \"$HOME/child\"\nwait\n", {})
        result = await self.client.install_cli("codex", deadline_seconds=4)
        self.assertEqual(result.error.code, "timeout")
        with self.assertRaises(ProcessLookupError):
            os.kill(int(marker.read_text()), 0)
        self.assertFalse(list(self.home.glob("provider-cli-check-*")))
