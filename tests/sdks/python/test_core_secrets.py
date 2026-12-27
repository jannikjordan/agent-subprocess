"""Send marked synthetic secrets through every fake CLI route and find none of them.

The check reads the frames the core sent, before the SDK words anything again,
and what the SDK handed to the app.
"""

import contextlib
import os
import time
import uuid
from unittest import IsolatedAsyncioTestCase, skipUnless
from unittest.mock import patch

import test_host_auth as host_auth
from _binaries import needs_debug_core
from _update_fixture import VERSIONS, FakeInstall, official_directory
from test_install_unix import InstallerFixture, installer_host
import test_install_windows as windows
from test_host_auth import ELIGIBLE, HANDSHAKE, LOGIN_ID, OUT, challenge, completed, read_account, start

from agent_subprocess import Client
from agent_subprocess._auth import AuthFrames
from agent_subprocess._install import InstallOperation
from agent_subprocess._update import UpdateOperation
from agent_subprocess._wire import InboundFrames

_PROVIDERS = ("claude", "codex")
# Long enough to start the fake CLI, short enough to run a case past it.
_DEADLINE, _TIMEOUT, _STUCK = 20.0, 4.0, 30000
# What the four ways a route can end look like to the app.
_OUTCOMES = {"success": "succeeded", "failure": "failed", "timeout": "timed_out", "crash": "failed"}


def new_secret():
    return "SYNTHETIC-SECRET-" + uuid.uuid4().hex


@contextlib.contextmanager
def core_frames():
    """Collect every line the core sends, as it arrives."""
    lines = []

    def tap(decoder):
        original = decoder.accept

        def accept(self, line):
            lines.append(bytes(line))
            return original(self, line)

        return patch.object(decoder, "accept", accept)

    with tap(InboundFrames), tap(AuthFrames), tap(InstallOperation), tap(UpdateOperation):
        yield lines


class SecretAssertions:
    def assert_absent(self, secret, frames, shown):
        self.assertTrue(frames, "the core sent nothing")
        self.assertNotIn(secret.encode(), b"".join(frames))
        self.assertNotIn(secret, repr(shown))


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
        noise = {"stderr": secret}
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
        with core_frames() as frames, self.assertNoLogs("agent_subprocess", level="DEBUG"):
            events, result = await self.operate(
                client, provider, action, method, _TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(result.outcome, _OUTCOMES[way], (way, result))
        # A device code and URL are for the caller to show; nothing else is.
        shown = (result, [type(event).__name__ for event in events])
        self.assert_absent(secret, frames, shown)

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
        return [{"stdout": secret + "\n"}, {"stderr": secret + "\n"}]

    def claude_end(self, way, secret):
        """The steps that make a command end as `way` does, after its output."""
        return [*self.noise(secret), *{
            "success": [], "failure": [{"exit": 1}],
            "timeout": [{"sleep_ms": _STUCK}], "crash": [{"exit": 134}],
        }[way]]

    def claude_cli(self, action, way, secret):
        status = {**self.claude_account(secret), "before": [{"stderr": secret}]}
        if action == "status":
            broken = {
                "success": {}, "failure": {"raw": secret},
                "timeout": {"before": [{"sleep_ms": _STUCK}]},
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
        codex = self.install(read_account(2, self.codex_account(secret)))
        claude = self.install_claude(self.claude_account(secret))
        client = Client(executables={
            "codex": codex._executables["codex"][0], "claude": claude})
        for provider in _PROVIDERS:
            with self.subTest(provider=provider), core_frames() as frames:
                _, result = await self.operate(client, provider, "sign_in", "browser", _DEADLINE)
                self.assertEqual(result.error.code, "unsupported_setting")
                self.assert_absent(secret, frames, result)
        with core_frames() as frames:
            inventory = await client.list_providers(operation="auth")
        self.assert_absent(secret, frames, inventory)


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
        with core_frames() as frames:
            result = await self.client.install_cli(provider, deadline_seconds=deadline)
        self.assert_absent(secret, frames, result)
        return result

    async def assert_update_case(self, provider, way, secret):
        cli = FakeInstall(official_directory(self.home, provider), provider, "1.0.0")
        noise = [{"stdout": secret + "\n"}, {"stderr": secret + "\n"}]
        cli.script("1.0.0", *noise, *{
            "success": [cli.stage("1.1.0")], "failure": [{"exit": 1}],
            "timeout": [{"sleep_ms": _STUCK}], "crash": [{"exit": 134}],
        }[way])
        with patch.dict(os.environ, {"PATH": str(cli.directory)}), core_frames() as frames:
            result = await self.client.update_cli(
                provider, deadline_seconds=_TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(
            result.outcome if way == "success" else result.error.code,
            {"success": "updated", "failure": "installer_execution_failed", "timeout": "timeout",
             "crash": "installer_execution_failed"}[way], result)
        self.assert_absent(secret, frames, result)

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
        self.reply = {
            "success": (200, body, {}), "failure": (500, secret.encode(), {"X-Token": secret}),
            "timeout": (200, secret.encode(), {}),
            # A connection that closes before the promised length.
            "crash": (200, secret.encode(), {"Content-Length": "4096"}),
        }[way]
        self.before_reply = (lambda: time.sleep(_TIMEOUT + 2)) if way == "timeout" else (lambda: None)
        with patch.dict(os.environ, {"PATH": str(cli.directory)}), core_frames() as frames:
            result = await self.client.check_cli_update(
                provider, deadline_seconds=_TIMEOUT if way == "timeout" else _DEADLINE)
        self.assertEqual(
            result.outcome if way == "success" else result.error.code,
            {"success": "checked", "failure": "update_check_failed", "timeout": "timeout",
             "crash": "update_check_failed"}[way], result)
        self.assert_absent(secret, frames, result)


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
                    noise = f"echo {secret}; echo {secret} >&2\n".encode()
                    end = {"success": script, "failure": b"exit 1\n", "timeout": b"sleep 30\n",
                           "crash": b"kill -9 $$\n", "download": b""}[way]
                    self.reply = (500, noise, {}) if way == "download" else (status, noise + end, headers)
                    result = await self.install_case(
                        provider, secret, _TIMEOUT if way == "timeout" else _DEADLINE)
                    self.assertEqual(
                        result.outcome if way == "success" else result.error.code, _INSTALLED[way], result)


@needs_debug_core
@skipUnless(os.name == "nt", "the Windows recipes")
class WindowsMaintenanceSecretTest(MaintenanceSecrets, InstallerFixture):
    asyncSetUp = windows.WindowsInstallTest.asyncSetUp
    powershell = windows.WindowsInstallTest.powershell
    cli_file = windows.WindowsInstallTest.cli_file
    serve_script = windows.WindowsInstallTest.serve_script
    offer = windows.WindowsInstallTest.offer
    scenario = windows.WindowsInstallTest.scenario

    async def test_install_routes(self):
        for provider in _PROVIDERS:
            for way in _INSTALLED:
                with self.subTest(provider=provider, way=way):
                    secret = new_secret()
                    if provider == "claude":
                        noise = [f"echo {secret}", f"echo {secret} 1>&2"]
                        end = {"failure": ["exit /b 1"], "timeout": ["ping -n 30 127.0.0.1 >nul"],
                               "crash": ["exit /b -1073741819"]}
                    else:
                        noise = [{"stdout": secret}, {"stderr": secret}]
                        end = {"failure": [{"exit": 1}], "timeout": [{"sleep_ms": _STUCK}],
                               "crash": [{"exit": -1073741819}]}
                    self.offer(provider, steps=[*noise, *end.get(way, [])])
                    if way == "download":
                        self.reply = (500, secret.encode(), {})
                    result = await self.install_case(
                        provider, secret, _TIMEOUT if way == "timeout" else _DEADLINE)
                    if way == "download" and provider == "codex":
                        # The Codex command fetches its script itself.
                        continue
                    self.assertEqual(
                        result.outcome if way == "success" else result.error.code, _INSTALLED[way], result)

