"""Send marked synthetic secrets through every fake CLI route and find none of them.

The check reads every byte of the core's stdout and stderr until both end,
late frames included, and what the SDK handed to the app. Each route also proves
that the marked secret was emitted, so a silent route cannot pass.
"""

import contextlib
import os
import shlex
import time
import uuid
from unittest import IsolatedAsyncioTestCase, skipUnless
from unittest.mock import Mock, patch

import test_host_auth as host_auth
from _binaries import needs_debug_core
from _scenarios import wait_until
from _update_fixture import VERSIONS, FakeInstall, official_directory
from test_install_unix import InstallerFixture, installer_host
from test_install_windows import WindowsInstallerFixture
from test_host_auth import ELIGIBLE, HANDSHAKE, LOGIN_ID, OUT, challenge, completed, read_account, start

from agent_subprocess import Client
from agent_subprocess._auth import AuthBrowserChallenge, AuthDeviceChallenge
from agent_subprocess._transport.core_process import _CorePipe

_PROVIDERS = ("claude", "codex")
# Long enough to start the fake CLI, short enough to run a case past it.
_DEADLINE, _TIMEOUT, _STUCK = 20.0, 4.0, 30000
# What the four ways a route can end look like to the app.
_OUTCOMES = {"success": "succeeded", "failure": "failed", "timeout": "timed_out", "crash": "failed"}


def new_secret():
    return "SYNTHETIC-SECRET-" + uuid.uuid4().hex


def sent(secret):
    """The file a fake writes, beside its scenario, once it has emitted `secret`."""
    return "sent-" + secret.rsplit("-", 1)[1]


def marked(secret, name=None):
    """A step that writes `secret` to stderr and confirms that it did."""
    return {"stderr": secret, "confirm": name or sent(secret)}


@contextlib.asynccontextmanager
async def core_output():
    """Collect every byte of every core's pipes, and wait for them all to end.

    Each pipe keeps its own buffer, so output of another one cannot split a marker.
    """
    buffers, opened, ended = {}, [], []
    made, received = _CorePipe.connection_made, _CorePipe.data_received

    def connection_made(pipe, transport):
        if pipe._fd:
            opened.append(pipe)
        made(pipe, transport)

    def data_received(pipe, data):
        buffers.setdefault(pipe, bytearray()).extend(data)
        received(pipe, data)

    def eof_received(pipe):
        ended.append(pipe)

    with patch.object(_CorePipe, "connection_made", connection_made), \
            patch.object(_CorePipe, "data_received", data_received), \
            patch.object(_CorePipe, "eof_received", eof_received):
        yield buffers
        if not await wait_until(lambda: len(ended) >= len(opened), _DEADLINE):
            raise AssertionError("the core's output did not end")


def contents(event):
    """What an event shows its reader; a challenge's repr hides its address and code."""
    if isinstance(event, AuthDeviceChallenge):
        return event.url, event.code
    if isinstance(event, AuthBrowserChallenge):
        return event.url
    return repr(event)


class SecretAssertions:
    def assert_absent(self, secret, output, shown):
        self.assertTrue(output, "the core sent nothing")
        for stream in output.values():
            self.assertNotIn(secret.encode(), stream)
        self.assertNotIn(secret, repr(shown))

    def assert_sent(self, secret, directory):
        self.assertTrue((directory / sent(secret)).exists(), "the fake did not emit the secret")


class CoreOutputTest(SecretAssertions, IsolatedAsyncioTestCase):
    async def test_a_marker_split_by_the_other_stream_is_found(self):
        stdout, stderr = (_CorePipe.__new__(_CorePipe) for _ in range(2))
        stdout._fd, stderr._fd = 1, 2
        stdout._owner = stderr._owner = Mock()
        secret = new_secret()
        async with core_output() as output:
            stdout.data_received(secret[:8].encode())
            stderr.data_received(b"noise")
            stdout.data_received(secret[8:].encode())
        with self.assertRaises(AssertionError):
            self.assert_absent(secret, output, ())


@needs_debug_core
class AuthSecretTest(SecretAssertions, IsolatedAsyncioTestCase):
    asyncSetUp = host_auth.HostAuthTest.asyncSetUp
    install = host_auth.HostAuthTest.install
    install_claude = host_auth.HostAuthTest.install_claude
    gui_desktop = host_auth.HostAuthTest.gui_desktop
    run_in_test_terminal = host_auth.HostAuthTest.run_in_test_terminal

    def codex_account(self, secret):
        account = {**ELIGIBLE["account"], "email": secret, "accessToken": secret}
        return {**ELIGIBLE, "account": account, "token": secret}

    def codex_steps(self, action, way, secret):
        """The App Server dialogue after the handshake, with `secret` in every place."""
        noise = marked(secret)
        stuck = {"sleep_ms": _STUCK}
        refused = {"code": -32000, "message": secret, "data": secret}
        signed_in = read_account(2, self.codex_account(secret))
        if action == "status":
            ask = signed_in[0]
            return [noise, *{
                "success": signed_in,
                "failure": [ask, {"send": {"id": 2, "error": refused}}],
                "timeout": [ask, stuck],
                "crash": [ask, {"emit_raw": "{" + secret}, {"exit": 3}],
            }[way]]
        if action == "sign_in":
            shown = [start(), challenge("ABCD-1234")]
            return [noise, *{
                "success": [*shown, completed(LOGIN_ID, True, secret),
                            *read_account(3, self.codex_account(secret))],
                "failure": [start(), {"send": {"id": 2, "error": refused}}],
                "timeout": [*shown, stuck],
                "crash": [*shown, {"exit": 3}],
            }[way]]
        logout = {"expect": {"id": 3, "method": "account/logout"}, "exact": True}
        updated = {"send": {"method": "account/updated", "emittedAtMs": 1,
                            "params": {"authMode": None, "planType": None, "reason": secret}}}
        rejected = {"code": -32603, "data": secret,
                    "message": f"logout failed: failed to delete auth from keyring: {secret}"}
        return [noise, *signed_in, logout, *{
            "success": [{"send": {"id": 3, "result": {}}}, updated, *read_account(4, OUT)],
            "failure": [{"send": {"id": 3, "error": rejected}}],
            "timeout": [stuck],
            "crash": [{"exit": 3}],
        }[way]]

    async def operate(self, client, provider, action, method, deadline):
        """Run one public operation and return its events and result."""
        if action == "status":
            return [], await client.auth_status(provider, deadline_seconds=deadline)
        if action == "sign_out":
            return [], await client.sign_out(provider, deadline_seconds=deadline)
        async with client.start_sign_in(provider, method=method, deadline_seconds=deadline) as sign_in:
            events = [event async for event in sign_in.events()]
            return events, await sign_in.wait()

    async def check(self, client, secret, provider, action, way, method=None):
        async with core_output() as output:
            with self.assertNoLogs("agent_subprocess", level="DEBUG"):
                events, result = await self.operate(
                    client, provider, action, method, _TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(result.outcome, _OUTCOMES[way], (way, result))
        # A device code and URL are for the caller to show; nothing else is.
        shown = (result, [contents(event) for event in events])
        self.assert_absent(secret, output, shown)
        self.assert_sent(secret, self.root)

    async def test_codex_routes(self):
        for action, method in (("status", None), ("sign_in", "device"), ("sign_out", None)):
            for way in _OUTCOMES:
                with self.subTest(action=action, way=way):
                    secret = new_secret()
                    client = self.install(self.codex_steps(action, way, secret),
                                          name=f"codex-{action}-{way}")
                    await self.check(client, secret, "codex", action, way, method)

    def claude_account(self, secret, **changes):
        signed_in = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                     "subscriptionType": "pro", "email": secret, "orgId": secret, "token": secret,
                     **changes}
        return {"report_config_dir": True, "result": signed_in}

    def noise(self, secret):
        return [{"stdout": secret + "\n"}, marked(secret + "\n", sent(secret))]

    def claude_end(self, way, secret):
        """The steps that make a command end as `way` does, after its output."""
        return [*self.noise(secret), *{
            "success": [], "failure": [{"exit": 1}],
            "timeout": [{"sleep_ms": _STUCK}], "crash": [{"exit": 134}],
        }[way]]

    def claude_cli(self, action, way, secret):
        status = {**self.claude_account(secret), "before": [{"stderr": secret}]}
        if action == "status":
            status["before"] = said = [marked(secret)]
            broken = {
                "success": {}, "failure": {"raw": secret},
                "timeout": {"before": [*said, {"sleep_ms": _STUCK}]},
                "crash": {"before": [*self.noise(secret), {"exit": 3}]},
            }[way]
            return self.install_claude({**status, **broken})
        signed_out = {"report_config_dir": True, "result": {"loggedIn": False, "authMethod": "none",
                                                            "email": secret}}
        command = {"before": self.claude_end(way, secret),
                   "next_account": signed_out if action == "sign_out" else self.claude_account(secret)}
        if action == "sign_out":
            return self.install_claude(status, logout={"expect_argv": ["auth", "logout"], **command})
        return self.install_claude(signed_out, login={"expect_argv": ["auth", "login"], **command})

    async def test_claude_status_and_sign_out_routes(self):
        for action in ("status", "sign_out"):
            for way in _OUTCOMES:
                with self.subTest(action=action, way=way):
                    secret = new_secret()
                    client = Client(executables={"claude": self.claude_cli(action, way, secret)})
                    await self.check(client, secret, "claude", action, way)

    async def claude_sign_in(self, method):
        for way in _OUTCOMES:
            with self.subTest(method=method, way=way):
                secret = new_secret()
                client = Client(executables={"claude": self.claude_cli("sign_in", way, secret)})
                await self.check(client, secret, "claude", "sign_in", way, method)

    async def test_claude_gui_sign_in_routes(self):
        self.gui_desktop()
        if await self.run_in_test_terminal():
            return
        await self.claude_sign_in("gui")

    async def test_claude_terminal_sign_in_routes(self):
        if await self.run_in_test_terminal():
            return
        await self.claude_sign_in("terminal")

    async def test_refused_browser_routes_and_the_auth_inventory(self):
        secret = new_secret()
        marks = {provider: f"{sent(secret)}-{provider}" for provider in _PROVIDERS}
        codex = self.install([marked(secret, marks["codex"]), *read_account(2, self.codex_account(secret))])
        claude = self.install_claude(
            {**self.claude_account(secret), "before": [marked(secret, marks["claude"])]})
        client = Client(executables={
            "codex": codex._executables["codex"][0], "claude": claude})
        for provider in _PROVIDERS:
            with self.subTest(provider=provider):
                async with core_output() as output:
                    events, result = await self.operate(client, provider, "sign_in", "browser", _DEADLINE)
                self.assertEqual(result.error.code, "unsupported_setting")
                self.assert_absent(secret, output, (result, [contents(event) for event in events]))
                # Refused before any CLI starts, so no fake has anything to emit.
                self.assertFalse(any((self.root / mark).exists() for mark in marks.values()))
        async with core_output() as output:
            inventory = await client.list_providers(operation="auth")
        self.assert_absent(secret, output, inventory)
        for provider, mark in marks.items():
            self.assertTrue((self.root / mark).exists(), f"the {provider} fake did not emit the secret")


class MaintenanceSecrets(SecretAssertions):
    """The install and update routes, shared by both systems' installers."""

    def account_fields(self, provider, secret):
        """A verification probe that answers with `secret` in its account."""
        if provider == "codex":
            account = {"account": {"type": "chatgpt", "planType": "plus", "email": secret},
                       "requiresOpenaiAuth": True}
            return {"session": {"script": [*HANDSHAKE, {"stderr": secret}, *read_account(2, account)]}}
        return {"account": {"before": [{"stderr": secret}], "report_config_dir": True,
                            "result": {"loggedIn": False, "authMethod": "none", "email": secret}}}

    async def install_case(self, provider, secret, deadline):
        async with core_output() as output:
            result = await self.client.install_cli(provider, deadline_seconds=deadline)
        self.assert_absent(secret, output, result)
        return result

    def assert_served(self, secret):
        """The loopback server wrote a reply that carries `secret`."""
        self.assertTrue(any(secret.encode() in body or secret in headers.values()
                            for _, body, headers in self.served), "the server did not send the secret")

    async def assert_update_case(self, provider, way, secret):
        cli = FakeInstall(official_directory(self.home, provider), provider, "1.0.0")
        noise = [{"stdout": secret + "\n"}, marked(secret + "\n", sent(secret))]
        cli.script("1.0.0", *noise, *{
            "success": [cli.stage("1.1.0")], "failure": [{"exit": 1}],
            "timeout": [{"sleep_ms": _STUCK}], "crash": [{"exit": 134}],
        }[way])
        with patch.dict(os.environ, {"PATH": str(cli.directory)}):
            async with core_output() as output:
                result = await self.client.update_cli(
                    provider, deadline_seconds=_TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(
            result.outcome if way == "success" else result.error.code,
            {"success": "updated", "failure": "installer_execution_failed", "timeout": "timeout",
             "crash": "installer_execution_failed"}[way], result)
        self.assert_absent(secret, output, result)
        self.assert_sent(secret, cli.directory)

    async def test_update_routes(self):
        for provider in _PROVIDERS:
            for way in _OUTCOMES:
                with self.subTest(provider=provider, way=way):
                    await self.assert_update_case(provider, way, new_secret())

    async def test_update_check_routes(self):
        for provider in _PROVIDERS:
            for way in _OUTCOMES:
                with self.subTest(provider=provider, way=way):
                    await self.assert_check_case(provider, way, new_secret())

    async def assert_check_case(self, provider, way, secret):
        cli = FakeInstall(official_directory(self.home, provider), provider, "1.0.0")
        version = b'{"tag_name":"rust-v1.1.0","body":"%s"}' if provider == "codex" else b"1.1.0"
        body = version.replace(b"%s", secret.encode())
        # A header carries the secret where the body cannot. A connection that
        # ends before the promised length is a crash, one that stays open a timeout.
        headers = {"X-Token": secret}
        unfinished = {**headers, "Content-Length": "4096"}
        self.served.clear()
        self.reply = {
            "success": (200, body, headers), "failure": (500, secret.encode(), headers),
            "timeout": (200, secret.encode(), unfinished),
            "crash": (200, secret.encode(), unfinished),
        }[way]
        self.after_reply = (lambda: time.sleep(_TIMEOUT + 2)) if way == "timeout" else (lambda: None)
        with patch.dict(os.environ, {"PATH": str(cli.directory)}):
            async with core_output() as output:
                result = await self.client.check_cli_update(
                    provider, deadline_seconds=_TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(
            result.outcome if way == "success" else result.error.code,
            {"success": "checked", "failure": "update_check_failed", "timeout": "timeout",
             "crash": "update_check_failed"}[way], result)
        self.assert_absent(secret, output, result)
        self.assert_served(secret)


_INSTALLED = {"success": "installed", "failure": "installer_execution_failed", "timeout": "timeout",
              "crash": "installer_execution_failed", "download": "installer_download_failed"}


@installer_host
class UnixMaintenanceSecretTest(MaintenanceSecrets, InstallerFixture):
    async def test_install_routes(self):
        for provider, version in (("claude", "2.1.353"), ("codex", "0.179.0")):
            for way in _INSTALLED:
                with self.subTest(provider=provider, way=way):
                    secret = new_secret()
                    self.offer(provider, VERSIONS[provider].format(version),
                               **self.account_fields(provider, secret))
                    status, script, headers = self.reply
                    mark = self.root / sent(secret)
                    noise = f"echo {secret} && echo {secret} >&2 && : > {shlex.quote(str(mark))}\n".encode()
                    end = {"success": script, "failure": b"exit 1\n", "timeout": b"sleep 30\n",
                           "crash": b"kill -9 $$\n", "download": b""}[way]
                    self.reply = (500, noise, {}) if way == "download" else (status, noise + end, headers)
                    self.served.clear()
                    result = await self.install_case(
                        provider, secret, _TIMEOUT if way == "timeout" else _DEADLINE)
                    self.assertEqual(
                        result.outcome if way == "success" else result.error.code, _INSTALLED[way], result)
                    if way == "download":
                        self.assert_served(secret)
                    else:
                        self.assert_sent(secret, self.root)


@needs_debug_core
@skipUnless(os.name == "nt", "the Windows recipes")
class WindowsMaintenanceSecretTest(MaintenanceSecrets, WindowsInstallerFixture):
    async def test_install_routes(self):
        for provider in _PROVIDERS:
            for way in _INSTALLED:
                with self.subTest(provider=provider, way=way):
                    secret = new_secret()
                    mark = self.root / sent(secret)
                    if provider == "claude":
                        noise = [f'echo {secret} && echo {secret} 1>&2 && type nul > "{mark}"']
                        end = {"failure": ["exit /b 1"], "timeout": ["ping -n 30 127.0.0.1 >nul"],
                               "crash": ["exit /b -1073741819"]}
                    else:
                        noise = [{"stdout": secret}, marked(secret)]
                        end = {"failure": [{"exit": 1}], "timeout": [{"sleep_ms": _STUCK}],
                               "crash": [{"exit": -1073741819}]}
                    self.offer(provider, steps=[*noise, *end.get(way, [])])
                    if way == "download":
                        self.reply = (500, secret.encode(), {})
                    self.served.clear()
                    result = await self.install_case(
                        provider, secret, _TIMEOUT if way == "timeout" else _DEADLINE)
                    if way == "download" and provider == "claude":
                        self.assert_served(secret)
                    else:
                        self.assert_sent(secret, self.root)
                    if way == "download" and provider == "codex":
                        # The Codex command fetches its script itself.
                        continue
                    self.assertEqual(
                        result.outcome if way == "success" else result.error.code, _INSTALLED[way], result)
