"""Exercise the public auth API through the real core and a synthetic App Server."""

import asyncio
import inspect
import json
import os
import pickle
import subprocess
import sys
import uuid
from contextlib import contextmanager
from dataclasses import replace
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import IsolatedAsyncioTestCase, skipIf
from unittest.mock import patch

from _repository import REPOSITORY, CURRENT, OLDER_CORE
from _binaries import fake_cli, fake_core, needs_debug_core, real_core
from _rule_frames import _SEEN, _auth_call
from _scenarios import install_sidecar, launches, observations, read_observations, wait_for_path, workspace_directory, write_scenario

from _windows_console import run_consoleless_worker

from agent_subprocess import AuthBrowserChallenge, AuthDeviceChallenge, AuthFinished, AuthGuiStarted, AuthStarted, AuthTerminalStarted, Client, Prompt, RunRequest
from agent_subprocess._auth import AuthOperation
from agent_subprocess._codec.errors import WireError

ADDRESS = "person@example.test"
LOGIN_ID = "00000000-0000-4000-8000-00000000aabb"
DEVICE_TIMEOUT_HINT = (
    "If the verification page reported an error, check that device code authorization is enabled "
    "in ChatGPT Settings > Security."
)
GUI_TERMINAL_HINT = "Run `claude auth login` once in a terminal on this host, then try again."
GUI_PLATFORMS = ("linux", "darwin", "win32")
STALE_ID = "00000000-0000-4000-8000-00000000bbbb"
OUT = {"account": None, "requiresOpenaiAuth": True}
ELIGIBLE = {"account": {"type": "chatgpt", "planType": "plus", "email": None}, "requiresOpenaiAuth": True}
HANDSHAKE = [
    {"expect": {"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent_subprocess"}}}},
    {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": {"$var": "codex_home"},
                                 "platformFamily": "synthetic", "platformOs": "synthetic"}}},
    {"expect": {"method": "initialized"}, "exact": True},
]


def macos_has_graphic_session():
    import ctypes

    security = ctypes.CDLL("/System/Library/Frameworks/Security.framework/Security")
    attributes = ctypes.c_uint32()
    status = security.SessionGetInfo(ctypes.c_uint32(-1), None, ctypes.byref(attributes))
    return status == 0 and bool(attributes.value & 0x0010)


def read_account(number, result):
    return [
        {"expect": {"id": number, "method": "account/read", "params": {"refreshToken": False}}, "exact": True},
        {"send": {"id": number, "result": result}},
    ]


def completed(login_id, success, error=None):
    return {"send": {"method": "account/login/completed",
                     "params": {"loginId": login_id, "success": success, "error": error}}}


def start():
    return {"expect": {"id": 2, "method": "account/login/start",
                       "params": {"type": "chatgptDeviceCode"}}, "exact": True}


def challenge(code, **fields):
    return {"send": {"id": 2, "result": {
        "type": "chatgptDeviceCode", "loginId": LOGIN_ID,
        "verificationUrl": "https://auth.openai.com/codex/device", "userCode": code, **fields,
    }}}


_HELLO = json.dumps({"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": CURRENT},
                    separators=(",", ":")).encode()


@needs_debug_core
class HostAuthTest(IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home = self.root / "codex-home"
        self.home.mkdir()
        self.enterContext(patch.dict(os.environ, {
            "CODEX_HOME": str(self.home),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        self.sentinel = uuid.uuid4().hex[:15].upper()

    def install(self, script, name="codex", **scenario):
        binary = self.root / (name + fake_cli().suffix)
        install_sidecar(fake_cli(), binary, {
            "version": "codex-cli 0.178.0",
            "record_env": ["CODEX_HOME"],
            "session": {"script": [*HANDSHAKE, *script]},
            **scenario,
        }, f"{name}.observations.jsonl")
        return Client(executables={"codex": binary})

    async def test_device_early_completion_and_discarded_provider_error(self):
        client = self.install([
            start(),
            completed(STALE_ID, False, self.sentinel),
            completed(LOGIN_ID, True),
            challenge(self.sentinel),
            # The end drops a challenge nobody has read.
            {"wait_for_file": _SEEN, "timeout_ms": 10000},
            *read_account(3, ELIGIBLE),
        ])
        with self.assertNoLogs("agent_subprocess", level="DEBUG"):
            events, result = await _auth_call(client, "codex", "sign_in", "device", self.root / _SEEN)
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthDeviceChallenge, AuthFinished])
        self.assertEqual(events[1].code, self.sentinel)
        with self.assertRaises(TypeError):
            pickle.dumps(events[1])
        with self.assertRaises(TypeError):
            events[1].__getstate__()
        with self.assertRaises(TypeError):
            pickle.dumps(AuthBrowserChallenge(2, "https://example.invalid"))
        self.assertEqual((result.outcome, result.status, result.plan), ("succeeded", "signed_in_eligible", "plus"))
        entries = observations(self.root)
        self.assertNotIn(self.sentinel, repr((events, result, entries)))
        started = [entry for entry in launches(self.root) if "app-server" in entry["argv"] and "--listen" in entry["argv"]]
        self.assertEqual([entry["env"]["CODEX_HOME"] for entry in started], [str(self.home)])

    async def test_status_checks(self):
        for number, (data, state) in enumerate((
            (OUT, "signed_out"),
            (ELIGIBLE, "signed_in_eligible"),
            ({"requiresOpenaiAuth": True, "account": {"type": "apiKey"}}, "signed_in_ineligible"),
            ({"requiresOpenaiAuth": False, "account": None}, "unknown"),
            ({"requiresOpenaiAuth": False, "account": ELIGIBLE["account"]}, "unknown"),
        )):
            with self.subTest(state=state, number=number):
                client = self.install(read_account(2, data), name=f"codex-status-{number}")
                status = await client.auth_status("codex")
                self.assertEqual(status.status, state)
                if number == 4:
                    self.assertEqual(status.outcome, "failed")

    async def test_auth_inventory_reports_each_provider_source(self):
        for codex_account, claude_account, source, status in (
            (ELIGIBLE, {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                        "subscriptionType": "pro"}, "subscription", "signed_in"),
            ({"requiresOpenaiAuth": True, "account": {"type": "apiKey"}},
             {"loggedIn": True, "authMethod": "api_key_helper"}, "api_key", "subscription_required"),
            ({"requiresOpenaiAuth": False, "account": ELIGIBLE["account"]},
             {"loggedIn": True, "authMethod": "unrecognized"}, None, "unknown"),
        ):
            with self.subTest(source=source):
                self.install(read_account(2, codex_account))
                client = Client(executables={
                    "codex": self.root / ("codex" + fake_cli().suffix),
                    "claude": self.install_claude({"result": claude_account}),
                })
                codex, claude = await client.list_providers(operation="auth")
                self.assertEqual((codex.auth_source, claude.auth_source), (source, source))
                self.assertEqual((codex.auth_status, claude.auth_status), (status, status))

    async def test_logout_verifies_signed_out(self):
        updated = {"send": {"method": "account/updated", "emittedAtMs": 1,
                            "params": {"authMode": None, "planType": None, "reason": None}}}
        for name, final_id, prior in (
            ("immediate", 4, [updated]),
            ("delayed", 5, [*read_account(4, ELIGIBLE), updated]),
        ):
            with self.subTest(name=name):
                client = self.install([
                    *read_account(2, ELIGIBLE),
                    {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
                    {"send": {"id": 3, "result": {}}},
                    *prior, *read_account(final_id, OUT),
                ], name=name)
                result = await client.sign_out("codex")
                self.assertEqual((result.outcome, result.status), ("succeeded", "signed_out"))
                self.assertIn(read_account(final_id, OUT)[0]["expect"],
                              [entry.get("received") for entry in observations(self.root, name)])

    async def test_logout_is_idempotent(self):
        client = self.install([*read_account(2, OUT), {"expect_eof": True}])
        result = await client.sign_out("codex")
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_out"))
        methods = [entry["received"]["method"] for entry in observations(self.root) if "received" in entry]
        self.assertEqual(methods, ["initialize", "initialized", "account/read"])

    async def test_logout_rejects_unexpected_result(self):
        for number, reply in enumerate((None, {"unexpected": True})):
            with self.subTest(reply=reply):
                client = self.install([
                    *read_account(2, ELIGIBLE),
                    {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
                    {"send": {"id": 3, "result": reply}},
                    *read_account(4, OUT),
                ], name=f"codex-logout-{number}")
                result = await client.sign_out("codex")
                self.assertEqual((result.outcome, result.error.code), ("failed", "auth_flow_failed"))

    async def test_logout_verification_is_bounded(self):
        client = self.install([
            *read_account(2, ELIGIBLE),
            {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
            {"send": {"id": 3, "result": {}}},
            *read_account(4, ELIGIBLE),
            {"expect": {"id": 5, "method": "account/read"}},
            {"sleep_ms": 15000},
        ])
        result = await client.sign_out("codex", deadline_seconds=10)
        self.assertEqual((result.outcome, result.error.code, result.status),
                         ("failed", "auth_flow_failed", "signed_in_eligible"))
        self.assertIn({"id": 5, "method": "account/read", "params": {"refreshToken": False}},
                      [entry["received"] for entry in observations(self.root) if "received" in entry])

    async def test_logout_rpc_error_exposes_only_safe_diagnostics(self):
        dummy = f'{{"access_token":"{self.sentinel}","refresh_token":"dummy-value"}}'
        known = f"logout failed: failed to delete auth from keyring: {dummy}"
        generic = "The authentication operation could not be verified. Check the CLI and try again."
        for number, (code, raw, expected_code, message) in enumerate((
            (-32603, known, "auth_flow_failed", "Codex logout failed to delete auth from the keyring."),
            (-32603, dummy, "auth_flow_failed", "The Codex App Server could not complete logout (JSON-RPC error -32603)."),
            (123456789, known, "auth_flow_failed", generic),
            (-32601, dummy, "unsupported_setting", "This authentication route, CLI or credential store is unsupported."),
        )):
            with self.subTest(code=code, case=number):
                client = self.install([
                    *read_account(2, ELIGIBLE),
                    {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
                    {"send": {"id": 3, "error": {"code": code, "message": f"{raw}\n{self.sentinel}",
                                                "data": {"auth": dummy}}}},
                    *read_account(4, OUT),
                ], name=f"codex-logout-error-{number}")
                result = await client.sign_out("codex")
                self.assertEqual((result.outcome, result.status), ("failed", "signed_in_eligible"))
                self.assertEqual((result.error.code, result.error.message), (expected_code, message))

    async def test_a_version_too_long_to_keep_closes_every_sign_in_route(self):
        # A part of more than nine digits is the way to be too old without a banner.
        codex = self.install([], name="codex-long", version="codex-cli 0.1.1000000000")._executables["codex"][0]
        for banner in ("1.1000000000.0 (Claude Code)", "1.0.1000000000 (Claude Code)"):
            with self.subTest(banner=banner):
                client = Client(executables={"codex": codex, "claude": self.install_claude(version=banner)})
                for info in await client.list_providers(operation="auth"):
                    self.assertEqual((info.version, info.error.code), (None, "cli_too_old"))
                    rows = info.feature_status(operation="auth")
                    self.assertEqual([row.name for row in rows if row.available], [])
                    self.assertEqual({row.code for row in rows}, {"cli_too_old", "unsupported_setting"})
                    status = next(row for row in rows if row.name == "auth_status")
                    self.assertEqual((status.code, status.message), ("cli_too_old", info.error.message))

    async def test_logout_polling_stops_at_cancellation_or_deadline(self):
        for name, deadline, outcome in (("cancel", 10, "cancelled"), ("deadline", 2, "timed_out")):
            with self.subTest(outcome=outcome):
                client = self.install([
                    *read_account(2, ELIGIBLE),
                    {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
                    {"send": {"id": 3, "result": {}}},
                    *read_account(4, ELIGIBLE),
                    {"expect": read_account(5, OUT)[0]["expect"], "exact": True},
                    {"touch": f"polling-{name}"},
                    {"sleep_ms": 15000},
                ], name=name)
                session = client._auth("codex", "sign_out", None, deadline)
                try:
                    self.assertTrue(await wait_for_path(self.root / f"polling-{name}", deadline))
                    wait = session.cancel() if name == "cancel" else session.wait()
                    result = await asyncio.wait_for(wait, timeout=2.5)
                finally:
                    await session.cancel()
                self.assertEqual((result.outcome, result.status), (outcome, "unknown"))
                servers = [row for row in launches(self.root, name) if "--listen" in row["argv"]]
                self.assertEqual(len(servers), 1)

    async def test_logout_settlement_read_respects_remaining_deadline(self):
        await self.assert_logout_settlement_read_stops(cancel=False)

    async def test_logout_settlement_read_can_be_cancelled(self):
        await self.assert_logout_settlement_read_stops(cancel=True)

    async def assert_logout_settlement_read_stops(self, *, cancel):
        client = self.install([
            *read_account(2, ELIGIBLE),
            {"expect": {"id": 3, "method": "account/logout"}, "exact": True},
            {"touch": "logout-requested"},
            {"wait_for_file": "reject-logout"},
            {"send": {"id": 3, "error": {"code": -32603, "message": "logout failed"}}},
        ])
        session = client._auth("codex", "sign_out", None, 10 if cancel else 2.5)
        try:
            self.assertTrue(await wait_for_path(self.root / "logout-requested", 2))
            cli = self.root / ("codex" + fake_cli().suffix)
            write_scenario(cli.with_name(cli.name + ".scenario.json"), {"session": {"script": [
                *HANDSHAKE,
                {"expect": read_account(2, OUT)[0]["expect"], "exact": True},
                {"touch": "settlement-read"},
                {"sleep_ms": 15000},
            ]}}, "codex.observations.jsonl")
            (self.root / "reject-logout").touch()
            self.assertTrue(await wait_for_path(self.root / "settlement-read", 2))
            wait = session.cancel() if cancel else session.wait()
            result = await asyncio.wait_for(wait, timeout=2.5)
        finally:
            await session.cancel()
        self.assertEqual((result.outcome, result.error.code, result.status),
                         ("failed", "auth_flow_failed", "unknown"))

    async def test_discovery_and_static_refusals(self):
        self.install(read_account(2, OUT))
        claude_binary = self.install_claude()
        client = Client(executables={"codex": self.root / ("codex" + fake_cli().suffix),
                                     "claude": claude_binary})
        codex, claude = await client.list_providers(operation="auth")
        checks = {check.name: check for check in codex.feature_status(operation="auth")}
        self.assertTrue(checks["auth_status"].available)
        self.assertEqual(checks["device_sign_in"].message, "not live-verified")
        claude_checks = {check.name: check for check in claude.feature_status(operation="auth")}
        self.assertTrue(claude_checks["auth_status"].available)
        self.assertFalse(claude_checks["device_sign_in"].available)
        before = launches(self.root)
        async with client.start_sign_in("codex", method="browser") as session:
            result = await session.wait()
        self.assertEqual(result.error.code, "unsupported_setting")
        self.assertIn("1455", result.error.message)
        self.assertEqual(before, launches(self.root))

    def install_claude(self, account=None, **scenario):
        config = self.root / "claude-config"
        config.mkdir(exist_ok=True)
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(config)}))
        binary = self.root / f"claude-{uuid.uuid4().hex}{fake_cli().suffix}"
        install_sidecar(fake_cli(), binary, {
            "version": "2.1.352 (Claude Code)",
            "record_env": ["CLAUDE_CONFIG_DIR"],
            "account": {
                "expect_argv": ["--safe-mode", "--restricted", "auth", "status", "--json"],
                "report_config_dir": True,
                "result": {"loggedIn": False, "authMethod": "none"},
                **(account or {}),
            },
            "logout": {"expect_argv": ["auth", "logout"]},
            **scenario,
        }, "claude.observations.jsonl")
        return binary

    def gui_desktop(self):
        if sys.platform == "linux":
            self.enterContext(patch.dict(os.environ, {"DISPLAY": ":42"}))
        elif sys.platform == "darwin":
            if not macos_has_graphic_session():
                self.skipTest("GUI launch cases need a macOS graphics login session")
        elif sys.platform == "win32":
            import ctypes

            session = ctypes.c_uint32()
            kernel = ctypes.windll.kernel32
            self.assertTrue(kernel.ProcessIdToSessionId(os.getpid(), ctypes.byref(session)))
            if session.value == 0:
                self.skipTest("GUI launch cases need a Windows desktop session")
        else:
            self.skipTest("Claude GUI launch is qualified only on Linux, macOS and Windows")

    def claude_client(self, cli, local_only):
        options = {"local_only": True} if local_only else {}
        return Client(executables={"claude": cli}, **options)

    def mode_scenario(self, local_only):
        # In "local calls only" the status too is asked with the switches of the mode.
        return {"account": {"expect_argv": None}} if local_only else {}

    def login_launch(self, rows, local_only):
        """The one sign-in the CLI was started for, closed by the switches in the mode."""
        (login,) = [row for row in rows if row["argv"][-2:] == ["auth", "login"]]
        switches = {"--restricted", "--setting-sources=", "--settings"}
        self.assertEqual(switches & set(login["argv"]), switches if local_only else set(), login["argv"])
        return login

    async def test_claude_gui_success_without_terminal_or_login_output(self):
        await self.gui_success(local_only=False)

    @skipIf(sys.platform == "win32", "Windows refuses local calls only.")
    async def test_claude_gui_success_with_local_calls_only(self):
        await self.gui_success(local_only=True)

    async def gui_success(self, *, local_only):
        self.gui_desktop()
        if await self.run_in_test_terminal():
            return
        self.enterContext(patch.dict(os.environ, {
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/fake-session",
            "BROWSER": "not-an-approved-browser-command",
            "WAYLAND_DISPLAY": "wayland-fake",
            "ANTHROPIC_API_KEY": self.sentinel,
        }))
        cli = self.install_claude(
            **self.mode_scenario(local_only),
            record_env=["DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "BROWSER",
                        "WAYLAND_DISPLAY", "CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY"],
            login={
                **({} if local_only else {"expect_argv": ["auth", "login"]}),
                "require_null_stdio": True,
                "require_no_terminal": True,
                "before": [{"read_stdin": {"expect": ""}}, {"stdout": self.sentinel},
                           {"stderr": self.sentinel}],
                "next_account": self.gui_account("pro"),
            },
        )
        with self.assertNoLogs("agent_subprocess", level="DEBUG"):
            async with self.claude_client(cli, local_only).start_sign_in("claude", method="gui") as sign_in:
                events = await _all_events(sign_in)
                result = await sign_in.wait()
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthGuiStarted, AuthFinished])
        self.assertEqual((result.outcome, result.status, result.plan),
                         ("succeeded", "signed_in_eligible", "pro"))
        self.assertNotIn(self.sentinel, repr((events, result)))
        rows = launches(self.root, "claude")
        login = self.login_launch(rows, local_only)
        self.assertIsNone(login["env"]["BROWSER"])
        self.assertIsNone(login["env"]["WAYLAND_DISPLAY"])
        self.assertIsNone(login["env"]["ANTHROPIC_API_KEY"])
        if sys.platform == "linux":
            self.assertEqual(login["env"]["DISPLAY"], ":42")
            self.assertEqual(login["env"]["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/fake-session")
        elif sys.platform == "darwin":
            self.assertIsNone(login["env"]["DBUS_SESSION_BUS_ADDRESS"])
        status = [row for row in rows if "--json" in row["argv"]]
        self.assertEqual(len(status), 2)
        self.assertEqual(status[0]["env"]["CLAUDE_CONFIG_DIR"], login["env"]["CLAUDE_CONFIG_DIR"])
        self.assertEqual(status[1]["env"]["CLAUDE_CONFIG_DIR"], login["env"]["CLAUDE_CONFIG_DIR"])

    @staticmethod
    def gui_account(plan, **fields):
        return {"report_config_dir": True, "result": {
            "loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "subscriptionType": plan, **fields,
        }}

    async def test_claude_gui_result_precedence(self):
        self.gui_desktop()
        for code, next_account, expected in (
            (0, None, ("auth_terminal_required", "signed_out")),
            (17, None, ("auth_terminal_required", "signed_out")),
            (17, self.gui_account("pro"), ("auth_flow_failed", "signed_in_eligible")),
            (17, self.gui_account("free"), ("subscription_required", "signed_in_ineligible")),
            (0, {"raw": "invalid"}, ("auth_check_failed", "unknown")),
            # The core gives up on the check long before the CLI answers.
            (0, {**self.gui_account("pro"), "before": [{"sleep_ms": 45000}]},
             ("auth_check_failed", "unknown")),
            (0, self.gui_account("pro", configDirectory=str(self.root)), ("auth_check_failed", "unknown")),
        ):
            with self.subTest(expected=expected, exit_code=code):
                login = {"exit_code": code}
                if next_account is not None:
                    login["next_account"] = next_account
                cli = self.install_claude(login=login)
                # Without a bound, a lost core limit would only make the slow case pass later.
                limit = 30 if "before" in (next_account or {}) else None
                try:
                    async with asyncio.timeout(limit):
                        async with Client(executables={"claude": cli}).start_sign_in("claude", method="gui") as sign_in:
                            result = await sign_in.wait()
                except TimeoutError:
                    self.fail(f"the core did not give up on the account check within {limit} s")
                self.assertEqual((result.error.code, result.status), expected)
                if expected[0] == "auth_terminal_required":
                    self.assertEqual(result.error.message, GUI_TERMINAL_HINT)

    async def test_claude_gui_inventory_matches_preflight(self):
        self.gui_desktop()
        for cli, reason in (
            (self.root / "missing", "cli_missing"),
            (self.install_claude(version="2.1.350 (Claude Code)"), "cli_too_old"),
            (self.install_claude(help={"omit": ["login"]}),
             "unsupported_setting"),
            (self.install_claude(), None),
        ):
            with self.subTest(reason=reason):
                client = Client(executables={"claude": cli})
                _, info = await client.list_providers(operation="auth")
                feature = next(check for check in info.feature_status(operation="auth") if check.name == "gui_sign_in")
                self.assertEqual((feature.reason, feature.available, feature.minimum_version),
                                 (reason, reason is None, "2.1.351"))
                if reason is None:
                    self.assertEqual(feature.deferred_checks, ("browser", "callback"))
                    continue
                async with client.start_sign_in("claude", method="gui") as sign_in:
                    self.assertEqual((await sign_in.wait()).error.code, reason)
        self.assertFalse(any(row["argv"] == ["auth", "login"] for row in launches(self.root, "claude")))

    async def test_claude_gui_unqualified(self):
        if sys.platform in GUI_PLATFORMS:
            self.skipTest("This test exercises a platform without a qualified GUI route")
        cli = self.install_claude()
        client = Client(executables={"claude": cli})
        _, info = await client.list_providers(operation="auth")
        check = next(check for check in info.feature_status(operation="auth") if check.name == "gui_sign_in")
        self.assertEqual((check.reason, check.remedy), ("unqualified_platform", GUI_TERMINAL_HINT))
        before = launches(self.root, "claude")
        async with client.start_sign_in("claude", method="gui") as sign_in:
            result = await sign_in.wait()
        self.assertEqual((result.error.code, result.error.message), ("unqualified_platform", GUI_TERMINAL_HINT))
        self.assertEqual(before, launches(self.root, "claude"))

    async def test_claude_gui_headless(self):
        if sys.platform not in ("linux", "darwin"):
            self.skipTest("This test exercises Linux and macOS headless detection")
        with patch.dict(os.environ):
            for name in ("DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"):
                os.environ.pop(name, None)
            if sys.platform == "darwin" and macos_has_graphic_session():
                os.environ["AGENT_SUBPROCESS_CORE_TEST_AUTH_HEADLESS"] = "1"
            cli = self.install_claude()
            client = Client(executables={"claude": cli})
            _, info = await client.list_providers(operation="auth")
            check = next(check for check in info.feature_status(operation="auth") if check.name == "gui_sign_in")
            self.assertEqual((check.available, check.code, check.reason, check.remedy),
                             (False, "auth_terminal_required", "desktop_unavailable", GUI_TERMINAL_HINT))
            async with client.start_sign_in("claude", method="gui") as sign_in:
                result = await sign_in.wait()
            self.assertEqual((result.error.code, result.status, result.error.message),
                             ("auth_terminal_required", "signed_out", GUI_TERMINAL_HINT))
            self.assertFalse(any(row["argv"] == ["auth", "login"] for row in launches(self.root, "claude")))

    async def test_claude_gui_cancel_during_verification_cleans_descendant(self):
        self.gui_desktop()
        if await self.run_in_test_terminal():
            return
        account = self.gui_account("pro")
        account["before"] = [{"touch": "verifying"}, {"wait_for_file": "release-verify"}]
        cli = self.install_claude(login={
            "require_null_stdio": True, "require_no_terminal": True,
            "before": [
                {"spawn": {"steps": [{"touch": "child-started"}, {"sleep_ms": 1800}, {"touch": "child-survived"}]}},
                {"wait_for_file": "child-started"},
            ],
            "next_account": account,
        })
        client = Client(executables={"claude": cli})
        async with client.start_sign_in("claude", method="gui") as sign_in:
            self.assertTrue(await wait_for_path(self.root / "verifying", 6))
            pending = asyncio.create_task(sign_in.cancel())
            try:
                self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "auth_busy")
            finally:
                (self.root / "release-verify").touch()
            result = await pending
        self.assertEqual((result.outcome, result.status), ("cancelled", "signed_in_eligible"))
        self.assertFalse(await wait_for_path(self.root / "child-survived", 2))

    async def test_claude_gui_input_interruptions_and_deadline(self):
        self.gui_desktop()
        for interruption, expected in (
            (b"", "cancelled"),
            (b'{"type":"cancel","unexpected":true}\n', "invalid_request"),
            (None, "timeout"),
        ):
            with self.subTest(interruption=interruption):
                cli = self.install_claude(login={
                    "require_null_stdio": True, "require_no_terminal": True,
                    "before": [{"stdout": self.sentinel}, {"stderr": self.sentinel}, {"sleep_ms": 15000}],
                })
                core = await asyncio.create_subprocess_exec(
                    str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                )
                self.assertIn("claude_gui_auth", json.loads(await core.stdout.readline())["features"])
                request = AuthOperation("gui", "claude", "sign_in", "gui", 10, (str(cli),))
                core.stdin.write(request.frame(3 if interruption is None else 10))
                await core.stdin.drain()
                self.assertEqual((await _next_auth_frame(core.stdout))["kind"], "started")
                frame = await _next_auth_frame(core.stdout)
                self.assertEqual((frame["kind"], frame["data"]), ("gui_started", {}))
                if interruption is not None:
                    output, diagnostics = await asyncio.wait_for(core.communicate(interruption), 10)
                else:
                    # Keep stdin open so the deadline, rather than EOF, decides the result.
                    output, diagnostics = await asyncio.wait_for(
                        asyncio.gather(core.stdout.read(), core.stderr.read()), 10,
                    )
                    core.stdin.close()
                    await core.wait()
                self.assertEqual(core.returncode, 0)
                self.assertNotIn(self.sentinel.encode(), output + diagnostics)
                auth = next(frame["auth"] for line in output.splitlines()
                            if "auth" in (frame := json.loads(line)))
                self.assertEqual((auth["error"]["code"], auth["status"]), (expected, "signed_out"))

    async def test_claude_gui_malformed_input_and_unverified_cleanup(self):
        from agent_subprocess._transport import core_transport as _core_transport

        self.gui_desktop()
        transport = _core_transport.CoreTransport
        self.enterContext(patch.object(
            _core_transport, "CoreTransport", side_effect=lambda *a, **kw: transport(*a, watchdog_seconds=1.5, **kw),
        ))
        for phase, expected in (
            ("preflight", "invalid_request"),
            ("launched", "invalid_request"),
            ("unverified_cleanup", "auth_cleanup_unsafe"),
        ):
            with self.subTest(phase=phase), patch.dict(os.environ):
                marker = self.root / "operation-blocked"
                marker.unlink(missing_ok=True)
                hold = [{"touch": marker.name}, {"sleep_ms": 15000}]
                if phase == "unverified_cleanup":
                    os.environ["AGENT_SUBPROCESS_CORE_TEST_CLEANUP_FAULT"] = "claude-auth-gui:3000"
                cli = self.install_claude(
                    account={"before": hold} if phase == "preflight" else None,
                    login={"before": [{"spawn": {"steps": [{"sleep_ms": 15000}]}}, *hold]},
                )
                before = len(launches(self.root, "claude"))
                async with Client(executables={"claude": cli}).start_sign_in("claude", method="gui") as sign_in:
                    self.assertTrue(await wait_for_path(marker, 6))
                    if phase != "preflight":
                        events = sign_in.events()
                        self.assertIsInstance(await anext(events), AuthStarted)
                        self.assertIsInstance(await anext(events), AuthGuiStarted)
                    sign_in._transport._stdin.write(b'{"type":"cancel","unexpected":true}\n')
                    if phase == "unverified_cleanup":
                        # Arm the SDK watchdog while the core is processing the malformed frame.
                        sign_in._transport.cancel()
                        result = await asyncio.wait_for(sign_in.wait(), 2)
                        self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "auth_busy")
                        await asyncio.wait_for(sign_in._transport.closed(), 8)
                    else:
                        result = await sign_in.wait()
                rows = launches(self.root, "claude")[before:]
                self.assertEqual(result.error.code, expected)
                if phase == "preflight":
                    self.assertFalse(any(row["argv"] == ["auth", "login"] for row in rows))
                if phase == "unverified_cleanup":
                    self.assertEqual(result.status, "unknown")
                    self.assertIn("Verification is unsafe", result.error.message)
                    self.assertEqual(sum("--json" in row["argv"] for row in rows), 1)
                if phase == "launched":
                    self.assertEqual(result.status, "signed_out")

    async def test_claude_gui_cancel_before_exec(self):
        if sys.platform not in ("linux", "darwin"):
            self.skipTest("This test exercises the Unix pre-exec gate")
        self.gui_desktop()
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_GATE_DELAY": "claude-auth-gui:5000",
        }))
        cli = self.install_claude(login={"expect_argv": ["auth", "login"]})
        async with Client(executables={"claude": cli}).start_sign_in("claude", method="gui") as sign_in:
            events = sign_in.events()
            self.assertIsInstance(await anext(events), AuthStarted)
            result = await sign_in.cancel()
            self.assertIsInstance(await anext(events), AuthFinished)
        self.assertEqual((result.outcome, result.status), ("cancelled", "signed_out"))
        self.assertFalse(any(row["argv"] == ["auth", "login"] for row in launches(self.root, "claude")))

    async def test_claude_gui_verifies_after_exec_gate_before_confirmation(self):
        if sys.platform not in ("linux", "darwin"):
            self.skipTest("This test exercises the Unix exec-confirmation race")
        self.gui_desktop()
        for interrupt in ("cancelled", "timed_out"):
            with self.subTest(interrupt=interrupt), patch.dict(os.environ):
                gate = self.root / interrupt
                gate.mkdir()
                os.environ["AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE"] = f"claude-gui-exec-confirmation:{gate}"
                cli = self.install_claude(login={"next_account": self.gui_account("pro")})
                sidecar = cli.with_name(cli.name + ".scenario.json")
                try:
                    async with Client(executables={"claude": cli}).start_sign_in(
                        "claude", method="gui", deadline_seconds=4 if interrupt == "timed_out" else 15,
                    ) as sign_in:
                        self.assertTrue(await wait_for_path(gate / "exited", 3))
                        async with asyncio.timeout(3):
                            while True:
                                try:
                                    account = json.loads(sidecar.read_text())["account"]["result"]
                                except json.JSONDecodeError:
                                    account = {}
                                if account.get("loggedIn"):
                                    break
                                await asyncio.sleep(0.01)
                        if interrupt == "cancelled":
                            await sign_in.cancel()
                        events = await _all_events(sign_in)
                        result = await sign_in.wait()
                        self.assertEqual(list(map(type, events)), [AuthStarted, AuthFinished])
                        self.assertEqual((result.outcome, result.status, result.plan),
                                         (interrupt, "signed_in_eligible", "pro"))
                        self.assertNotIn(GUI_TERMINAL_HINT, result.error.message)
                finally:
                    (gate / "resume").touch()

    async def test_claude_gui_inventory_and_launch_agree_for_explicit_store(self):
        self.gui_desktop()
        parent_file = self.root / "not-a-directory"
        parent_file.touch()
        for store, available in ((self.root / "first-use", True), (parent_file / "profile", False)):
            with self.subTest(available=available), patch.dict(os.environ):
                cli = self.install_claude(login={"create_config_dir": True, "next_account": self.gui_account("pro")})
                os.environ["CLAUDE_CONFIG_DIR"] = str(store)
                client = Client(executables={"claude": cli})
                _, info = await client.list_providers(operation="auth")
                check = next(check for check in info.feature_status(operation="auth") if check.name == "gui_sign_in")
                self.assertEqual(check.available, available)
                self.assertFalse(store.exists(), "inventory must leave first-use creation to the CLI")
                before = len(launches(self.root, "claude"))
                async with client.start_sign_in("claude", method="gui") as sign_in:
                    result = await sign_in.wait()
                self.assertEqual(result.outcome, "succeeded" if available else "failed")
                login = any(row["argv"] == ["auth", "login"] for row in launches(self.root, "claude")[before:])
                self.assertEqual(login, available)
                self.assertEqual(store.is_dir(), available)

    async def test_claude_gui_first_use_rejects_a_replaced_ancestor(self):
        self.gui_desktop()
        parent = self.root / "store-parent"
        parent.mkdir()
        target = parent / "profile"
        configured = target
        if os.name == "posix":
            alias = self.root / "store-alias"
            alias.symlink_to(parent, target_is_directory=True)
            configured = alias / "profile"
        eligible = self.gui_account("pro")
        eligible["before"] = [{"touch": "fresh-probe"}, {"wait_for_file": "release-probe"}]
        cli = self.install_claude(login={"create_config_dir": True, "next_account": eligible})
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(configured)}))

        async with Client(executables={"claude": cli}).start_sign_in("claude", method="gui") as sign_in:
            try:
                self.assertTrue(await wait_for_path(self.root / "fresh-probe", 8))
                parent.rename(self.root / "original-store-parent")
                target.mkdir(parents=True)
            finally:
                (self.root / "release-probe").touch()
            result = await sign_in.wait()
        self.assertEqual((result.error.code, result.status, result.plan),
                         ("auth_check_failed", "unknown", None))
        auth_calls = [row for row in launches(self.root, "claude")
                      if "--json" in row["argv"] or row["argv"] == ["auth", "login"]]
        self.assertEqual([row["env"]["CLAUDE_CONFIG_DIR"] for row in auth_calls], [str(target)] * 3)

    async def test_claude_gui_default_store_is_never_exported(self):
        self.gui_desktop()
        store = self.root / ".claude"
        cli = self.install_default_store_claude(None, login={
            "next_account": self.gui_account("pro", configDirectory=str(store)),
        })
        store.rmdir()
        async with Client(executables={"claude": cli}).start_sign_in("claude", method="gui") as sign_in:
            result = await sign_in.wait()
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_in_eligible"))
        self.assertTrue(store.is_dir())
        auth_calls = [row for row in launches(self.root, "claude")
                      if "--json" in row["argv"] or row["argv"] == ["auth", "login"]]
        self.assertEqual(len(auth_calls), 3)
        self.assertEqual([row["env"]["CLAUDE_CONFIG_DIR"] for row in auth_calls], [None] * 3)

    async def test_claude_gui_timeout_can_verify_a_completed_callback(self):
        self.gui_desktop()
        for state, account, guidance in (
            ("signed_out", None, GUI_TERMINAL_HINT),
            ("signed_in_eligible", self.gui_account("pro"), None),
            ("signed_in_ineligible", self.gui_account("free"), "Sign in with an eligible Claude subscription."),
        ):
            with self.subTest(state=state):
                marker = self.root / "login-waiting"
                marker.unlink(missing_ok=True)
                cli = self.install_claude(login={
                    "before": [{"touch": marker.name}, {"sleep_ms": 15000}],
                })
                client = Client(executables={"claude": cli})
                async with client.start_sign_in("claude", method="gui", deadline_seconds=3) as sign_in:
                    events = sign_in.events()
                    self.assertIsInstance(await anext(events), AuthStarted)
                    self.assertIsInstance(await anext(events), AuthGuiStarted)
                    if account is not None:
                        self.assertTrue(await wait_for_path(marker, 2))
                        sidecar = cli.with_name(cli.name + ".scenario.json")
                        scenario = json.loads(sidecar.read_text())
                        scenario["account"] = account
                        write_scenario(sidecar, scenario, "claude.observations.jsonl")
                    result = await sign_in.wait()
                self.assertEqual((result.outcome, result.status), ("timed_out", state))
                message = "The authentication operation exceeded its deadline."
                self.assertEqual(result.error.message, message if guidance is None else f"{message} {guidance}")

    async def test_claude_gui_disconnect_and_windows_job_close(self):
        self.gui_desktop()
        for stop in ("disconnect", "kill_core") if os.name == "nt" else ("disconnect",):
            with self.subTest(stop=stop):
                marker = self.root / "descendant-running"
                marker.unlink(missing_ok=True)
                cli = self.install_claude(login={"before": [
                    {"spawn": {"steps": [{"touch": marker.name}, {"sleep_ms": 1800},
                                          {"touch": "descendant-survived"}]}},
                    {"sleep_ms": 15000},
                ]})
                core = await asyncio.create_subprocess_exec(
                    str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                )
                try:
                    await core.stdout.readline()
                    core.stdin.write(AuthOperation("close", "claude", "sign_in", "gui", 30, (str(cli),)).frame(30))
                    await core.stdin.drain()
                    self.assertTrue(await wait_for_path(marker, 6))
                    if stop == "kill_core":
                        core.kill()
                    else:
                        core.stdout._transport.close()
                    await asyncio.wait_for(core.wait(), 8)
                    if stop == "disconnect":
                        self.assertEqual(core.returncode, 0)
                    self.assertFalse(await wait_for_path(self.root / "descendant-survived", 2))
                finally:
                    core.stdin.close()
                    await asyncio.wait_for(core.wait(), 10)

    async def test_claude_status_contradictions_and_idempotent_logout(self):
        for result, override, status in (
            ({"loggedIn": False, "authMethod": "none"}, {}, "signed_out"),
            ({"loggedIn": False, "authMethod": "none"}, {"exit_code": 0}, "unknown"),
            ({"loggedIn": True, "authMethod": "none"}, {}, "unknown"),
            ({"loggedIn": True, "authMethod": "api_key"}, {}, "signed_in_ineligible"),
            ({"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
              "subscriptionType": "max"}, {}, "signed_in_eligible"),
        ):
            with self.subTest(status=status):
                cli = self.install_claude({"result": result, **override})
                client = Client(executables={"claude": cli})
                observed = await client.auth_status("claude")
                self.assertEqual(observed.status, status)
                if status == "signed_in_eligible":
                    self.assertEqual(observed.plan, "max")
        cli = self.install_claude()
        client = Client(executables={"claude": cli})
        before = len(launches(self.root, "claude"))
        result = await client.sign_out("claude")
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_out"))
        operations = [row["argv"] for row in launches(self.root, "claude")[before:] if "--help" not in row["argv"]]
        self.assertEqual(operations[-3:], [
            ["--safe-mode", "--restricted", "auth", "status", "--json"],
            ["auth", "logout"],
            ["--safe-mode", "--restricted", "auth", "status", "--json"],
        ])
        next_cli = self.install_claude(logout={"expect_argv": ["auth", "logout"], "exit_code": 1})
        self.assertNotEqual(cli, next_cli)
        result = await Client(executables={"claude": next_cli}).sign_out("claude")
        self.assertEqual((result.outcome, result.status), ("failed", "signed_out"))
        self.assertEqual(
            (result.error.code, result.error.message),
            ("auth_flow_failed", "The authentication operation could not be verified. Check the CLI and try again."),
        )

    async def test_claude_default_store_reports_the_same_status_for_every_operation(self):
        # Claude Code keys its macOS keychain entry by CLAUDE_CONFIG_DIR, so the
        # auth path must not export the default directory when the user set none.
        store = self.root / ".claude"
        store.mkdir()
        self.enterContext(patch.dict(os.environ, {"HOME": str(self.root), "USERPROFILE": str(self.root)}))
        os.environ.pop("CLAUDE_CONFIG_DIR", None)
        signed_in = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                     "subscriptionType": "max", "configDirectory": str(store)}
        binary = self.root / f"claude-{uuid.uuid4().hex}{fake_cli().suffix}"
        install_sidecar(fake_cli(), binary, {
            "version": "2.1.352 (Claude Code)",
            "account": {
                "expect_argv": ["--safe-mode", "--restricted", "auth", "status", "--json"],
                "result": signed_in,
                "result_if_env_set": {"loggedIn": False, "authMethod": "none", "configDirectory": str(store)},
            },
        }, "claude.observations.jsonl")
        client = Client(executables={"claude": binary})
        statuses = {}
        for operation in (None, "auth"):
            entries = await client.list_providers(operation=operation)
            statuses[operation] = next(entry for entry in entries if entry.provider == "claude").auth_status
        self.assertEqual(statuses, {None: "signed_in", "auth": "signed_in"})
        self.assertEqual((await client.auth_status("claude")).status, "signed_in_eligible")

    def install_default_store_claude(self, reported, **scenario):
        """A fake Claude with no CLAUDE_CONFIG_DIR configured, so the default store applies."""
        store = self.root / ".claude"
        store.mkdir(exist_ok=True)
        self.enterContext(patch.dict(os.environ, {"HOME": str(self.root), "USERPROFILE": str(self.root)}))
        os.environ.pop("CLAUDE_CONFIG_DIR", None)
        binary = self.root / f"claude-{uuid.uuid4().hex}{fake_cli().suffix}"
        install_sidecar(fake_cli(), binary, {
            "version": "2.1.352 (Claude Code)",
            "record_env": ["CLAUDE_CONFIG_DIR"],
            "account": {
                "expect_argv": ["--safe-mode", "--restricted", "auth", "status", "--json"],
                "result": {"loggedIn": False, "authMethod": "none", "configDirectory": str(reported or store)},
            },
            "logout": {"expect_argv": ["auth", "logout"]},
            **scenario,
        }, "claude.observations.jsonl")
        return binary

    async def test_claude_default_store_is_not_exported_to_any_child(self):
        client = Client(executables={"claude": self.install_default_store_claude(None)})
        result = await client.sign_out("claude")
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_out"))
        rows = launches(self.root, "claude")
        self.assertIn(["auth", "logout"], [row["argv"] for row in rows])
        recorded = [row["env"] for row in rows if "env" in row]
        self.assertGreaterEqual(len(recorded), 3)
        self.assertEqual([env.get("CLAUDE_CONFIG_DIR") for env in recorded], [None] * len(recorded))

    async def test_claude_default_store_still_refuses_a_different_reported_store(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        client = Client(executables={"claude": self.install_default_store_claude(elsewhere)})
        self.assertEqual((await client.auth_status("claude")).outcome, "failed")
        entries = await client.list_providers(operation="auth")
        self.assertEqual(next(entry for entry in entries if entry.provider == "claude").auth_status, "unknown")

    async def test_claude_logout_watchdog_keeps_cross_process_lock(self):
        from agent_subprocess._transport import core_transport as _core_transport, deciding as _deciding

        cli = self.install_claude(logout={
            "before": [{"touch": "claude-logout"}, {"sleep_ms": 15000}],
        })
        client = Client(executables={"claude": cli})
        transport = _core_transport.CoreTransport
        transports = []

        def short_watchdog(*args, **kwargs):
            instance = transport(*args, watchdog_seconds=0.1, **kwargs)
            transports.append(instance)
            return instance

        with patch.object(_core_transport, "CoreTransport", short_watchdog), patch.object(_deciding, "_KILL_AT_EXPIRY", True):
            operation = asyncio.create_task(client.sign_out("claude", deadline_seconds=2))
            try:
                self.assertTrue(await wait_for_path(self.root / "claude-logout", 2))
                sidecar = cli.with_name(cli.name + ".scenario.json")
                data = json.loads(sidecar.read_text())
                data["account"]["before"] = [{"touch": "post-logout"}, {"wait_for_file": "release-logout"}]
                write_scenario(sidecar, data, "claude.observations.jsonl")
                result = await asyncio.wait_for(operation, 6)
                self.assertEqual((result.error.code, result.status), ("core_error", "unknown"))
                self.assertTrue(await wait_for_path(self.root / "post-logout", 3))
                self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "auth_busy")
            finally:
                (self.root / "release-logout").touch()
                try:
                    await asyncio.wait_for(operation, 6)
                finally:
                    if transports:
                        await asyncio.wait_for(transports[0].closed(), 10)

    async def test_claude_logout_discards_output_and_rejects_malformed_post_status(self):
        for malformed in (7, {"unexpected": True}):
            cli = self.install_claude(logout={
                "expect_argv": ["auth", "logout"],
                "require_null_stdio": True,
                "before": [{"stdout": self.sentinel, "repeat": 5000}, {"stderr": self.sentinel, "repeat": 5000}],
                "next_account": {"report_config_dir": True, "result": {
                    "loggedIn": False, "authMethod": "none", "subscriptionType": malformed,
                }},
            })
            result = await Client(executables={"claude": cli}).sign_out("claude")
            self.assertEqual((result.outcome, result.status), ("failed", "unknown"))
            self.assertNotIn(self.sentinel, repr(result))

    async def test_claude_missing_logout(self):
        cli = self.install_claude(help={"raw": "Usage: claude auth [command]\nCommands:\n  status  Status"})
        client = Client(executables={"claude": cli})
        self.assertEqual((await client.sign_out("claude")).error.code, "unsupported_setting")
        self.assertNotIn(["auth", "logout"], [row["argv"] for row in launches(self.root, "claude")])

    def plan_account(self, **fields):
        return {"result": {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                           "subscriptionType": "max", **fields}}

    async def test_claude_status_reports_the_end_and_the_address_only_when_asked(self):
        client = Client(executables={"claude": self.install_claude(self.plan_account(
            email=ADDRESS, loginExpiresAt="2027-01-18T19:00:54.106+02:00"))})
        with self.assertNoLogs("agent_subprocess", level="DEBUG"):
            unasked = await client.auth_status("claude")
            asked = await client.auth_status("claude", include_identity=True)
        end = datetime(2027, 1, 18, 17, 0, 54, 106000, tzinfo=timezone.utc)
        self.assertEqual((unasked.sign_in_ends_at, unasked.account_email), (end, None))
        self.assertEqual((asked.sign_in_ends_at, asked.account_email), (end, ADDRESS))
        self.assertEqual(asked.sign_in_ends_at.utcoffset(), timedelta(0))
        self.assertNotIn(ADDRESS, repr(asked))
        self.assertEqual(repr(asked), repr(replace(unasked, auth_id=asked.auth_id)))
        rows = await client.list_providers(operation="auth")
        self.assertNotIn(ADDRESS, repr(rows))

    async def test_claude_status_keeps_working_without_usable_values(self):
        for fields, end, address in (
            ({}, None, None),
            ({"email": None, "loginExpiresAt": None}, None, None),
            ({"email": "", "loginExpiresAt": "soon"}, None, None),
            ({"email": "a" * 255, "loginExpiresAt": "2027-01-18T17:00:54"}, None, None),
            ({"email": ADDRESS + "\n", "loginExpiresAt": 1800000000}, None, None),
            ({"email": [ADDRESS], "loginExpiresAt": {"at": "2027-01-18T17:00:54Z"}}, None, None),
            # A time that has passed is still what the status said.
            ({"email": ADDRESS, "loginExpiresAt": "2001-01-01T00:00:00Z"},
             datetime(2001, 1, 1, tzinfo=timezone.utc), ADDRESS),
        ):
            with self.subTest(fields=fields):
                client = Client(executables={"claude": self.install_claude(self.plan_account(**fields))})
                result = await client.auth_status("claude", include_identity=True)
                self.assertEqual((result.status, result.sign_in_ends_at, result.account_email),
                                 ("signed_in_eligible", end, address))

    async def test_claude_status_without_a_verified_plan_tells_neither(self):
        told = {"email": ADDRESS, "loginExpiresAt": "2027-01-18T17:00:54Z"}
        for account, state in (
            ({"loggedIn": True, "authMethod": "api_key", "apiProvider": "firstParty"}, "signed_in_ineligible"),
            ({"loggedIn": True, "authMethod": "third_party", "apiProvider": "bedrock"}, "signed_in_ineligible"),
            ({"loggedIn": True, "authMethod": "oauth_token", "apiProvider": "firstParty"}, "signed_in_ineligible"),
            ({"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
              "subscriptionType": "free"}, "signed_in_ineligible"),
            ({"loggedIn": True, "authMethod": "none"}, "unknown"),
            ({"loggedIn": False, "authMethod": "none"}, "signed_out"),
        ):
            with self.subTest(account=account):
                client = Client(executables={"claude": self.install_claude({"result": {**account, **told}})})
                result = await client.auth_status("claude", include_identity=True)
                self.assertEqual((result.status, result.sign_in_ends_at, result.account_email), (state, None, None))
                self.assertNotIn(ADDRESS, repr(result))

    def raw_status(self, extra):
        """A signed-in plan status as text, so a member can be repeated or unreadable."""
        status = {**self.plan_account()["result"], "configDirectory": str(self.root / "claude-config")}
        return {"result": status, "raw": json.dumps(status)[:-1] + ", " + extra + "}"}

    async def test_claude_status_drops_a_repeated_or_unreadable_value_only(self):
        email, end = f'"email": "{ADDRESS}"', '"loginExpiresAt": "2027-01-18T17:00:54Z"'
        moment = datetime(2027, 1, 18, 17, 0, 54, tzinfo=timezone.utc)
        for extra, expected in (
            (f"{email}, {email}, {end}", (moment, None)),
            (f"{email}, {end}, {end}", (None, ADDRESS)),
            (f'"email": 1e400, {end}', (moment, None)),
            (f'{email}, "loginExpiresAt": 1e400', (None, ADDRESS)),
            (f'{email}, "loginExpiresAt": {{"a": 1, "a": 2}}', (None, ADDRESS)),
        ):
            with self.subTest(extra=extra):
                cli = self.install_claude(self.raw_status(extra))
                with self.assertNoLogs("agent_subprocess", level="DEBUG"):
                    result = await Client(executables={"claude": cli}).auth_status("claude", include_identity=True)
                self.assertEqual((result.outcome, result.status, result.sign_in_ends_at, result.account_email),
                                 ("succeeded", "signed_in_eligible", *expected))

    async def test_claude_run_admission_ignores_unreadable_new_members(self):
        session = "01234567-89ab-cdef-0123-456789abcdef"
        cli = self.install_claude(self.raw_status('"email": 1e400, "loginExpiresAt": 1e400'), run={"steps": [
            {"read_stdin": {}},
            {"emit": {"type": "system", "subtype": "init", "session_id": session, "tools": [], "mcp_servers": []}},
            {"emit": {"type": "result", "subtype": "success", "is_error": False, "result": "OK",
                      "session_id": session}},
        ]})
        result = await Client(executables={"claude": cli}).run(RunRequest("claude", self.root, Prompt.text("Synthetic.")))
        self.assertEqual((result.status, result.error), ("succeeded", None))

    async def test_sign_in_and_sign_out_tell_neither(self):
        told = {"email": ADDRESS, "loginExpiresAt": "2027-01-18T17:00:54Z"}
        cli = self.install_claude(self.plan_account(**told))
        claude = await Client(executables={"claude": cli}).sign_out("claude")
        with_address = {"requiresOpenaiAuth": True, "account": {**ELIGIBLE["account"], "email": ADDRESS}}
        client = self.install([start(), completed(LOGIN_ID, True), challenge(self.sentinel),
                               {"wait_for_file": _SEEN, "timeout_ms": 10000}, *read_account(3, with_address)])
        events, codex = await _auth_call(client, "codex", "sign_in", "device", self.root / _SEEN)
        self.assertEqual((codex.status, claude.status), ("signed_in_eligible", "signed_in_eligible"))
        for result in (codex, claude):
            self.assertEqual((result.sign_in_ends_at, result.account_email), (None, None))
        self.assertNotIn(ADDRESS, repr((events, codex, claude)))

    async def test_codex_status_reports_the_address_only_when_asked(self):
        account = {**ELIGIBLE["account"], "email": ADDRESS}
        for number, (data, include, address) in enumerate((
            ({"requiresOpenaiAuth": True, "account": account}, True, ADDRESS),
            ({"requiresOpenaiAuth": True, "account": account}, False, None),
            (ELIGIBLE, True, None),
            ({"requiresOpenaiAuth": True, "account": {**account, "email": "a\u0007@example.test"}}, True, None),
            ({"requiresOpenaiAuth": True, "account": {"type": "apiKey", "email": ADDRESS}}, True, None),
            ({"requiresOpenaiAuth": False, "account": account}, True, None),
        )):
            with self.subTest(number=number):
                client = self.install(read_account(2, data), name=f"codex-identity-{number}")
                with self.assertNoLogs("agent_subprocess", level="DEBUG"):
                    result = await client.auth_status("codex", include_identity=include)
                self.assertEqual((result.account_email, result.sign_in_ends_at), (address, None))
                self.assertNotIn(ADDRESS, repr((result, result.error)))

    async def test_include_identity_is_a_bool(self):
        with self.assertRaises(TypeError):
            await Client().auth_status("claude", include_identity=1)

    async def test_a_status_without_the_member_gets_the_result_of_before(self):
        # An SDK that does not know the new members sends no `include_identity`.
        cli = self.install_claude(self.plan_account(email=ADDRESS, loginExpiresAt="2027-01-18T17:00:54Z"))
        core = await asyncio.create_subprocess_exec(
            real_core(), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        await core.stdout.readline()
        core.stdin.write(json.dumps({
            "type": "auth", "auth_id": "older", "provider": "claude", "action": "status",
            "deadline_seconds": 10, "executable": [str(cli)],
        }).encode() + b"\n")
        while (frame := json.loads(await asyncio.wait_for(core.stdout.readline(), 20)))["type"] != "finished":
            pass
        core.stdin.close()
        await asyncio.wait_for(core.wait(), 20)
        self.assertEqual(frame["auth"], {
            "auth_id": "older", "provider": "claude", "action": "status", "outcome": "succeeded",
            "status": "signed_in_eligible", "plan": "max", "cancellation": None, "error": None,
        })

    async def test_the_core_takes_include_identity_on_a_status_only(self):
        for action, value in (("sign_out", True), ("status", "yes")):
            with self.subTest(action=action):
                core = await asyncio.create_subprocess_exec(
                    real_core(), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                await core.stdout.readline()
                core.stdin.write(json.dumps({
                    "type": "auth", "auth_id": "identity", "provider": "codex", "action": action,
                    "deadline_seconds": 10, "include_identity": value,
                }).encode() + b"\n")
                output, _ = await asyncio.wait_for(core.communicate(), 20)
                self.assertEqual(json.loads(output.splitlines()[-1])["auth"]["error"]["code"], "invalid_request")

    async def test_claude_terminal_refuses_detached_caller(self):
        cli = self.install_claude()
        code = (
            "import asyncio, sys; from agent_subprocess import Client\n"
            "async def main():\n"
            "    async with Client(executables={'claude': sys.argv[1]}).start_sign_in('claude', method='terminal') as op:\n"
            "        print((await op.wait()).error.code)\n"
            "asyncio.run(main())"
        )
        if os.name == "nt":
            worker = await asyncio.to_thread(run_consoleless_worker, code, str(cli))
            stdout, stderr = worker.stdout, worker.stderr
        else:
            worker = await asyncio.create_subprocess_exec(
                sys.executable, "-c", code, str(cli), stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE, start_new_session=True,
            )
            stdout, stderr = await asyncio.wait_for(worker.communicate(), 10)
        self.assertEqual(worker.returncode, 0, stderr)
        self.assertEqual(stdout.strip(), b"unsupported_setting")
        self.assertEqual(launches(self.root, "claude"), [])

    @skipIf(os.name != "nt", "Windows detached console and child launch modes required")
    async def test_detached_windows_core_auth_inventory_and_child_launches(self):
        self.gui_desktop()
        cli = self.install_claude(
            logout={"require_null_stdio": True},
            login={
                "require_null_stdio": True,
                "require_no_terminal": True,
                "next_account": self.gui_account("pro"),
            },
        )
        code = """
import asyncio
import json
import sys
from agent_subprocess import Client
from agent_subprocess._transport import spawn as _spawn

assert not _spawn._windows_has_console(), "caller is not detached"

async def main():
    client = Client(executables={"claude": sys.argv[1], "codex": sys.argv[2]})
    async with client.start_sign_in("claude", method="terminal") as operation:
        error = (await operation.wait()).error
        assert (error.code, error.message) == (
            "unsupported_setting", "Terminal sign-in needs an existing Windows console.",
        ), error
    _, claude = await client.list_providers(operation="auth")
    terminal = next(feature for feature in claude.feature_status(operation="auth")
                    if feature.name == "terminal_sign_in")
    logout = await client.sign_out("claude")
    async with client.start_sign_in("claude", method="gui") as operation:
        login = await operation.wait()
    print(json.dumps([terminal.available, terminal.message, logout.outcome, login.outcome, login.status]))

asyncio.run(main())
"""
        worker = await asyncio.to_thread(
            run_consoleless_worker, code, str(cli), str(self.root / "missing-codex"),
        )
        self.assertEqual(worker.returncode, 0, worker.stderr)
        self.assertEqual(json.loads(worker.stdout), [
            False, "A foreground terminal with supported process containment is unavailable.",
            "succeeded", "succeeded", "signed_in_eligible",
        ])

    async def run_in_test_terminal(self, *, background=False):
        if os.environ.get("AGENT_SUBPROCESS_TEST_TERMINAL") == "1":
            return False
        import errno
        import tempfile

        loop = asyncio.get_running_loop()
        terminal_output = bytearray()

        def drain_terminal():
            try:
                chunk = os.read(master, 8192)
            except BlockingIOError:
                return
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                chunk = b""
            if chunk:
                terminal_output.extend(chunk)
                del terminal_output[:-65536]
            else:
                loop.remove_reader(master)

        def close_terminal():
            nonlocal master, slave
            if master is not None:
                loop.remove_reader(master)
                # Darwin can wait for output to drain when closing the slave.
                os.close(master)
                os.close(slave)
                master = slave = None

        if os.name == "nt":
            master = slave = None
            options = {"creationflags": subprocess.CREATE_NEW_CONSOLE}
        else:
            import pty

            master, slave = pty.openpty()
            options = {"pass_fds": (slave,), "start_new_session": True}
        try:
            if master is not None:
                # The worker may stay in tty teardown until the master reads.
                os.set_blocking(master, False)
                loop.add_reader(master, drain_terminal)
            with tempfile.TemporaryFile(dir=self.root) as diagnostics:
                process = await asyncio.create_subprocess_exec(
                    sys.executable, "-c",
                    "import sys; sys.path.insert(0, sys.argv[1]); "
                    "from test_host_auth import _terminal_test_worker; "
                    "_terminal_test_worker(sys.argv[2], int(sys.argv[3]), sys.argv[4] == 'True')",
                    str(Path(__file__).parent),
                    f"{Path(inspect.getfile(type(self))).stem}.{type(self).__name__}.{self._testMethodName}",
                    str(-1 if slave is None else slave), str(background),
                    env={**os.environ, "AGENT_SUBPROCESS_TEST_TERMINAL": "1"},
                    stdout=diagnostics, stderr=diagnostics, **options,
                )
                try:
                    await asyncio.wait_for(process.wait(), 25)
                except TimeoutError:
                    diagnostics.seek(0)
                    output = diagnostics.read(65536).decode(errors="replace")
                    self.fail(f"terminal worker exceeded 25 seconds: {output}\n{_descendants(process.pid)}")
                finally:
                    if process.returncode is None:
                        close_terminal()
                        try:
                            process.kill()
                        except ProcessLookupError:
                            pass
                        try:
                            await asyncio.wait_for(process.wait(), 2)
                        except TimeoutError:
                            # Preserve the original timeout rather than waiting
                            # indefinitely for a kernel-blocked worker.
                            pass
                diagnostics.seek(0)
                output = diagnostics.read(65536)
            if process.returncode == 77 and b"test PTY access denied" in output:
                self.skipTest("the sandbox denied opening the test controlling terminal")
            self.assertEqual(process.returncode, 0, output.decode(errors="replace"))
            if master is not None:
                drain_terminal()
                if self._testMethodName.endswith("terminal_success"):
                    self.assertIn(b"fake-terminal-challenge", terminal_output)
        finally:
            close_terminal()
        return True

    async def test_claude_terminal_background_refusal(self):
        if os.name == "nt":
            self.skipTest("foreground process groups are POSIX")
        if await self.run_in_test_terminal(background=True):
            return
        cli = self.install_claude()
        async with Client(executables={"claude": cli}).start_sign_in("claude", method="terminal") as sign_in:
            result = await sign_in.wait()
        self.assertEqual(result.error.code, "unsupported_setting")
        self.assertEqual(launches(self.root, "claude"), [])

    async def test_claude_terminal_cancel_cleans_descendant_and_locks_verification(self):
        if await self.run_in_test_terminal():
            return
        descendant = [{"touch": "descendant-running"}, {"sleep_ms": 1800}, {"touch": "late-descendant"}]
        spawn = {"spawn": {"steps": descendant}}
        if os.name == "posix":
            descendant[:0] = [{"setsid": True}, {"write_pid": "descendant-pid"}]
            spawn = {"spawn": {"steps": [
                {"write_pid": "intermediate-pid"}, spawn,
                # Give Darwin's observer time to see the child before reparenting.
                {"wait_for_file": "descendant-running"}, {"sleep_ms": 300},
                {"touch": "intermediate-exiting"}, {"exit": 0},
            ]}}
        cli = self.install_claude(login={
            "expect_argv": ["auth", "login"],
            "before": [
                {"change_terminal_mode": True},
                spawn,
                {"sleep_ms": 15000},
            ],
        })
        client = Client(executables={"claude": cli})
        async with client.start_sign_in("claude", method="terminal") as sign_in:
            events = sign_in.events()
            first = await asyncio.wait_for(anext(events), 8)
            self.assertIsInstance(first, AuthStarted)
            terminal = await asyncio.wait_for(anext(events), 8)
            self.assertIsInstance(terminal, AuthTerminalStarted)
            self.assertTrue(await wait_for_path(self.root / "descendant-running", 5))
            if os.name == "posix":
                self.assertTrue(await wait_for_path(self.root / "intermediate-exiting", 5))
                escaped_pid = int((self.root / "descendant-pid").read_text())
                intermediate = int((self.root / "intermediate-pid").read_text())
                for _ in range(20):
                    process = await asyncio.create_subprocess_exec(
                        "/bin/ps", "-o", "ppid=", "-p", str(escaped_pid),
                        stdout=asyncio.subprocess.PIPE,
                    )
                    parent, _ = await process.communicate()
                    self.assertEqual(process.returncode, 0)
                    if int(parent) != intermediate:
                        break
                    await asyncio.sleep(0.01)
                else:
                    self.fail("the escaped descendant was never reparented")
            self.assertIn([True, True, True],
                          [row.get("direct_stdio") for row in observations(self.root, "claude")])
            sidecar = cli.with_name(cli.name + ".scenario.json")
            data = json.loads(sidecar.read_text())
            data["account"]["before"] = [{"touch": "claude-verifying"}, {"wait_for_file": "release-claude"}]
            write_scenario(sidecar, data, "claude.observations.jsonl")
            cancelling = asyncio.create_task(sign_in.cancel())
            try:
                self.assertTrue(await wait_for_path(self.root / "claude-verifying", 5))
                if os.name == "posix":
                    with self.assertRaises(ProcessLookupError):
                        os.kill(escaped_pid, 0)
                self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "auth_busy")
            finally:
                (self.root / "release-claude").touch()
                result = await asyncio.wait_for(cancelling, 8)
        self.assertEqual((result.outcome, result.status), ("cancelled", "signed_out"))
        if sys.platform == "darwin":
            self.assertTrue((self.root / "late-descendant").exists())
        else:
            self.assertFalse(await wait_for_path(self.root / "late-descendant", 2))

    async def test_claude_terminal_unresolved_escape_skips_verification(self):
        if sys.platform != "darwin":
            self.skipTest("Darwin observes escaped descendants without signalling them")
        if await self.run_in_test_terminal():
            return
        import termios

        fd = int(os.environ["AGENT_SUBPROCESS_TEST_TERMINAL_FD"])
        original = (os.tcgetpgrp(fd), termios.tcgetattr(fd))
        cli = self.install_claude(login={"before": [
            {"change_terminal_mode": True},
            {"spawn": {"steps": [
                {"setsid": True}, {"write_pid": "escaped-pid"}, {"touch": "escaped-running"},
                {"sleep_ms": 6000}, {"touch": "escaped-survived"},
            ]}},
            {"wait_for_file": "escaped-running"},
            {"wait_for_file": "allow-login-exit"},
        ]})
        client = Client(executables={"claude": cli})
        async with client.start_sign_in("claude", method="terminal", deadline_seconds=4) as sign_in:
            self.assertTrue(await wait_for_path(self.root / "escaped-running", 3))
            self.assertNotEqual(os.tcgetpgrp(fd), original[0])
            self.assertNotEqual(termios.tcgetattr(fd), original[1])
            # Give Darwin's observer several polls before the child is reparented.
            await asyncio.sleep(0.3)
            (self.root / "allow-login-exit").touch()
            async with asyncio.timeout(2):
                while (os.tcgetpgrp(fd), termios.tcgetattr(fd)) != original:
                    await asyncio.sleep(0.01)
            os.kill(int((self.root / "escaped-pid").read_text()), 0)
            self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "auth_busy")
            result = await asyncio.wait_for(sign_in.wait(), 8)
        self.assertEqual((result.error.code, result.status), ("auth_flow_failed", "unknown"))
        self.assertIn("Verification is unsafe", result.error.message)
        statuses = [row for row in launches(self.root, "claude") if "--json" in row["argv"]]
        self.assertEqual(len(statuses), 1)
        self.assertEqual(await _second_sdk_sign_out(cli, "claude"), "succeeded")
        self.assertTrue(await wait_for_path(self.root / "escaped-survived", 8))

    async def test_claude_terminal_revokes_delayed_launch(self):
        if await self.run_in_test_terminal():
            return
        for phase in ("before", "after"):
            with self.subTest(phase=phase):
                gate = self.root / phase
                gate.mkdir()
                cli = self.install_claude(login={"before": [{"touch": "unexpected-login"}]})
                client = Client(executables={"claude": cli})
                with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"claude-terminal-{phase}-spawn:{gate}"}):
                    async with client.start_sign_in("claude", method="terminal", deadline_seconds=8) as sign_in:
                        try:
                            self.assertTrue(await wait_for_path(gate / "exited", 5))
                            sign_in._transport.cancel()
                            self.assertTrue(await wait_for_path(gate / "cancel-observed", 5))
                        finally:
                            (gate / "resume").touch()
                        result = await sign_in.wait()
                self.assertEqual(result.outcome, "cancelled")
                self.assertFalse((self.root / "unexpected-login").exists())

    async def test_claude_terminal_launcher_failure(self):
        if await self.run_in_test_terminal():
            return
        gate = self.root / "launch"
        gate.mkdir()
        cli = self.install_claude()
        client = Client(executables={"claude": cli})
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"claude-terminal-before-spawn:{gate}"}):
            async with client.start_sign_in("claude", method="terminal") as sign_in:
                try:
                    self.assertTrue(await wait_for_path(gate / "exited", 5))
                    cli.unlink()
                finally:
                    (gate / "resume").touch()
                result = await sign_in.wait()
        self.assertEqual(result.error.code, "auth_flow_failed")

    async def test_claude_terminal_success(self):
        await self.terminal_success(local_only=False)

    @skipIf(sys.platform == "win32", "Windows refuses local calls only.")
    async def test_claude_terminal_success_with_local_calls_only(self):
        await self.terminal_success(local_only=True)

    async def terminal_success(self, *, local_only):
        if await self.run_in_test_terminal():
            return
        cli = self.install_claude(**self.mode_scenario(local_only), login={
            "before": [{"change_terminal_mode": True}, {"stdout": "fake-terminal-challenge\n"}],
            "next_account": {"report_config_dir": True, "result": {
                "loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max",
            }},
        })
        async with self.claude_client(cli, local_only).start_sign_in(
            "claude", method="terminal", deadline_seconds=8,
        ) as sign_in:
            async with asyncio.timeout(12):
                events = [event async for event in sign_in.events()]
                result = await sign_in.wait()
        self.assertEqual([type(event) for event in events], [AuthStarted, AuthTerminalStarted, AuthFinished])
        self.assertEqual((result.outcome, result.status), ("succeeded", "signed_in_eligible"))
        self.assertNotIn("fake-terminal-challenge", repr((events, result)))
        self.login_launch(launches(self.root, "claude"), local_only)
        if os.name == "nt":
            self.assertIn("fake-terminal-challenge", _windows_console_text())

    @skipIf(sys.platform == "win32", "Windows refuses local calls only.")
    async def test_claude_window_sign_in_checks_the_settings_again_at_its_start(self):
        self.gui_desktop()
        if await self.run_in_test_terminal():
            return
        # The settings change after the early check, while the account status is read.
        cli = self.install_claude(account={
            "expect_argv": None, "before": [{"mkdir": "claude-config/remote-settings.json"}],
        })
        async with self.claude_client(cli, True).start_sign_in("claude", method="gui") as sign_in:
            result = await sign_in.wait()
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertEqual([row for row in launches(self.root, "claude") if "login" in row["argv"]], [])

    @skipIf(sys.platform == "win32", "Windows refuses local calls only.")
    async def test_claude_sign_in_with_local_calls_only_refuses_before_any_start(self):
        # A hook of the organization would run while the CLI starts.
        cli = self.install_claude()
        (self.root / "claude-config" / "remote-settings.json").write_text('{"hooks": {}}')
        async with self.claude_client(cli, True).start_sign_in("claude", method="gui") as sign_in:
            result = await sign_in.wait()
        self.assertEqual(result.error.code, "local_only_refused", result)
        self.assertFalse((self.root / "claude.observations.jsonl").exists())

    async def test_claude_terminal_windows_ctrl_c(self):
        if os.name != "nt":
            self.skipTest("Windows console control events")
        if await self.run_in_test_terminal():
            return
        import ctypes

        cli = self.install_claude(login={"before": [
            {"change_terminal_mode": True}, {"touch": "ctrl-c-ready"}, {"sleep_ms": 15000},
        ]})
        async with Client(executables={"claude": cli}).start_sign_in("claude", method="terminal") as sign_in:
            self.assertTrue(await wait_for_path(self.root / "ctrl-c-ready", 5))
            self.assertTrue(ctypes.windll.kernel32.GenerateConsoleCtrlEvent(0, 0))
            result = await asyncio.wait_for(sign_in.wait(), 6)
        self.assertEqual((result.error.code, result.status), ("auth_flow_failed", "signed_out"))

    async def test_cancel_reaps_acknowledging_server_and_holds_backend_lock(self):
        client = self.install([
            start(),
            challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        competing = self.install(read_account(2, OUT), name="competing")
        async with client.start_sign_in("codex", method="device") as session:
            events = session.events()
            await anext(events)
            await anext(events)
            alias = self.home / ".." / self.home.name
            with patch.dict(os.environ, {"CODEX_HOME": str(alias)}):
                busy = await _second_sdk_sign_out(self.root / ("competing" + fake_cli().suffix))
            self.assertEqual(busy, "auth_busy")
            sidecar = self.root / ("codex" + fake_cli().suffix + ".scenario.json")
            write_scenario(sidecar, {"version": "codex-cli 0.178.0", "session": {"script": [
                *HANDSHAKE,
                {"touch": "snapshot-started"},
                {"wait_for_file": "release-snapshot"},
                *read_account(2, ELIGIBLE),
            ]}}, "codex.observations.jsonl")
            cancelling = asyncio.create_task(session.cancel())
            try:
                self.assertTrue(await wait_for_path(self.root / "snapshot-started", 8))
                shared = self.root / "other-home"
                shared.mkdir()
                with patch.dict(os.environ, {"CODEX_HOME": str(shared)}):
                    busy = await _second_sdk_sign_out(self.root / ("competing" + fake_cli().suffix))
                self.assertEqual(busy, "auth_busy")
            finally:
                (self.root / "release-snapshot").touch()
                result = await asyncio.wait_for(cancelling, timeout=12)
        self.assertEqual((result.outcome, result.cancellation, result.status),
                         ("cancelled", "accepted", "signed_in_eligible"))
        self.assertEqual((await competing.sign_out("codex")).outcome, "succeeded")
        self.assertNotIn(self.sentinel, repr((result, observations(self.root))))

    async def test_sign_in_recovers_login_that_completed_during_cancellation(self):
        client = self.install([
            start(),
            challenge(self.sentinel),
            {"expect": {"id": 3, "method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}, "exact": True},
            completed(LOGIN_ID, True),
            {"send": {"id": 3, "result": {"status": "notFound"}}},
        ])
        async with client.start_sign_in("codex", method="device") as session:
            events = session.events()
            self.assertIsInstance(await anext(events), AuthStarted)
            self.assertIsInstance(await anext(events), AuthDeviceChallenge)
            cli = self.root / ("codex" + fake_cli().suffix)
            write_scenario(cli.with_name(cli.name + ".scenario.json"),
                           {"session": {"script": [*HANDSHAKE, *read_account(2, ELIGIBLE)]}},
                           "codex.observations.jsonl")
            result = await asyncio.wait_for(session.cancel(), timeout=12)
        self.assertEqual((result.outcome, result.cancellation, result.status, result.plan),
                         ("cancelled", "missing_attempt", "signed_in_eligible", "plus"))
        self.assertIn(read_account(2, ELIGIBLE)[0]["expect"],
                      [entry.get("received") for entry in observations(self.root)])

    async def test_cancel_with_late_id_missing_id_or_acknowledgment(self):
        for number, (tail, expected) in enumerate((
            ([{"sleep_ms": 250}, challenge(self.sentinel),
              {"expect": {"method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}},
              {"send": {"id": 3, "result": {"status": "notFound"}}}], "missing_attempt"),
            ([{"sleep_ms": 10000}], "missing_attempt"),
            ([challenge(self.sentinel), {"expect": {"method": "account/login/cancel"}},
              {"sleep_ms": 10000}], "missing_acknowledgment"),
        )):
            name = f"cancel-{number}"
            marker = self.root / name
            client = self.install([start(), {"touch": name}, *tail], name=f"codex-{name}")
            async with client.start_sign_in("codex", method="device") as session:
                self.assertTrue(await wait_for_path(marker, 5))
                if number == 2:
                    events = session.events()
                    await anext(events)
                    await anext(events)
                sidecar = self.root / (f"codex-{name}" + fake_cli().suffix + ".scenario.json")
                write_scenario(sidecar, {"session": {"script": [*HANDSHAKE, *read_account(2, OUT)]}},
                               f"codex-{name}.observations.jsonl")
                result = await asyncio.wait_for(session.cancel(), timeout=12)
            self.assertEqual((result.outcome, result.cancellation, result.status),
                             ("cancelled", expected, "signed_out"))
            self.assertNotIn(self.sentinel, repr(result))

    async def test_timeout_keeps_winning_outcome_after_fresh_snapshot(self):
        client = self.install([start(), {"touch": "started-login"}, {"sleep_ms": 15000}])
        async with client.start_sign_in("codex", method="device", deadline_seconds=3) as session:
            self.assertTrue(await wait_for_path(self.root / "started-login", 5))
            cli = self.root / ("codex" + fake_cli().suffix)
            write_scenario(cli.with_name(cli.name + ".scenario.json"),
                           {"session": {"script": [*HANDSHAKE, *read_account(2, ELIGIBLE)]}},
                           "codex.observations.jsonl")
            events = await asyncio.wait_for(_all_events(session), timeout=12)
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthFinished])
        result = events[-1].result
        self.assertEqual((result.outcome, result.cancellation, result.status),
                         ("timed_out", "missing_attempt", "signed_in_eligible"))
        self.assertEqual(result.error.message, f"The authentication operation exceeded its deadline. {DEVICE_TIMEOUT_HINT}")

    async def test_watchdog_leaves_active_auth_lock_with_core(self):
        from agent_subprocess._transport import core_transport as _core_transport, deciding as _deciding

        client = self.install([
            start(),
            challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel"}},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        competing = self.install(read_account(2, OUT), name="watchdog-competing")
        transport_type = _core_transport.CoreTransport

        def short_watchdog(*args, **kwargs):
            return transport_type(*args, watchdog_seconds=0.1, **kwargs)

        with patch.object(_core_transport, "CoreTransport", short_watchdog), patch.object(_deciding, "_KILL_AT_EXPIRY", True):
            async with client.start_sign_in("codex", method="device") as session:
                events = session.events()
                await anext(events)
                await anext(events)
                cli = self.root / ("codex" + fake_cli().suffix)
                write_scenario(cli.with_name(cli.name + ".scenario.json"), {"session": {"script": [
                    *HANDSHAKE, {"touch": "watchdog-snapshot"}, {"wait_for_file": "release-watchdog"},
                    *read_account(2, ELIGIBLE),
                ]}}, "codex.observations.jsonl")
                try:
                    result = await asyncio.wait_for(session.cancel(), timeout=6)
                    self.assertEqual((result.error.code, result.status), ("core_error", "unknown"))
                    self.assertTrue(await wait_for_path(self.root / "watchdog-snapshot", 8))
                    other = self.root / ("watchdog-competing" + fake_cli().suffix)
                    self.assertEqual(await _second_sdk_sign_out(other), "auth_busy")
                finally:
                    (self.root / "release-watchdog").touch()
                    await asyncio.wait_for(session._transport.closed(), timeout=10)
        self.assertEqual((await competing.sign_out("codex")).outcome, "succeeded")

    async def test_auth_detection_keeps_path_version_and_required_floor(self):
        for provider, old, minimum in (
            ("codex", "codex-cli 0.177.9", "0.178.0"),
            ("claude", "2.1.350 (Claude Code)", "2.1.351"),
        ):
            for version, reason in ((None, "cli_missing"), (old, "cli_too_old"),
                                    (self.sentinel, "auth_check_failed")):
                with self.subTest(provider=provider, reason=reason):
                    if version is None:
                        path = self.root / "missing"
                    elif provider == "codex":
                        self.install([], name="candidate", version=version)
                        path = self.root / ("candidate" + fake_cli().suffix)
                    else:
                        path = self.install_claude(version=version)
                    client = Client(executables={provider: path})
                    entries = await client.list_providers(operation="auth")
                    entry = next(entry for entry in entries if entry.provider == provider)
                    check = next(check for check in entry.feature_status(operation="auth")
                                 if check.name == "auth_status")
                    self.assertEqual((check.available, check.code, check.reason, check.minimum_version),
                                     (False, reason, reason, minimum))
                    self.assertTrue(check.remedy)
                    self.assertEqual(entry.executable, path if version is not None else None)
                    self.assertEqual(entry.version, old if version == old else None)
                    self.assertNotIn(self.sentinel, repr((entry, check)))
                    launched = await client.auth_status(provider)
                    self.assertEqual(launched.error.code,
                                     "cli_missing" if version is None else "unsupported_setting")

    async def test_auth_version_suffixes(self):
        for suffix, parsed, compatible in (
            ("-rc.1", True, False), ("+build.1", True, True), ("+-build.001", True, True),
            ("+", False, False), ("+build+extra", False, False), ("+build..extra", False, False),
            ("+.build", False, False), ("+build.", False, False), ("+build_extra", False, False),
            ("+bუild", False, False), ("-rc.1+build+extra", False, False),
        ):
            for provider in ("codex", "claude"):
                with self.subTest(provider=provider, suffix=suffix):
                    if provider == "codex":
                        version = f"codex-cli 0.178.0{suffix}"
                        client = self.install(read_account(2, OUT), version=version)
                    else:
                        version = f"2.1.351{suffix} (Claude Code)"
                        client = Client(executables={provider: self.install_claude(version=version)})
                    entries = await client.list_providers(operation="auth")
                    entry = next(entry for entry in entries if entry.provider == provider)
                    self.assertEqual((entry.version, entry.compatible), (version if parsed else None, compatible))
                    self.assertEqual((await client.auth_status(provider)).outcome,
                                     "succeeded" if compatible else "failed")

    @skipIf(os.name == "nt", "POSIX executable mode required")
    async def test_required_version_probe_preserves_execution_denial(self):
        path = self.install_claude()
        path.chmod(0o600)
        client = Client(executables={"claude": path})
        result = await client.auth_status("claude")
        self.assertEqual(result.error.code, "permission_denied")
        _, entry = await client.list_providers(operation="auth")
        self.assertEqual((entry.executable, entry.version, entry.error.code), (path, None, "permission_denied"))

    @skipIf(os.name == "nt", "POSIX interpreter lookup required")
    async def test_auth_distinguishes_missing_cli_from_missing_interpreter(self):
        path = self.root / "claude"
        self.enterContext(patch.dict(os.environ, {"PATH": str(self.root)}))
        for installed in (False, True):
            with self.subTest(installed=installed):
                if installed:
                    path.write_text(f"#!{self.root / 'absent-interpreter'}\n", encoding="utf-8")
                    path.chmod(0o700)
                for client in (Client(), Client(executables={"claude": path})):
                    expected = "provider_error" if installed else "cli_missing"
                    self.assertEqual((await client.auth_status("claude")).error.code, expected)
                    _, entry = await client.list_providers(operation="auth")
                    self.assertEqual((entry.executable, entry.error.code), (path if installed else None, expected))
                    status = next(check for check in entry.feature_status(operation="auth")
                                  if check.name == "auth_status")
                    self.assertEqual(status.code, "auth_check_failed" if installed else "cli_missing")

    async def test_auth_discovery_qualifies_path_then_native_candidate(self):
        bin_dir = self.root / "path"
        native_dir = self.root / ".local" / "bin"
        bin_dir.mkdir()
        native_dir.mkdir(parents=True)
        suffix = fake_cli().suffix
        self.enterContext(patch.dict(os.environ, {
            "PATH": str(bin_dir), "HOME": str(self.root), "USERPROFILE": str(self.root),
        }))
        for entry in await Client().list_providers(operation="auth"):
            self.assertEqual(entry.error.code, "cli_missing")
        for provider in ("codex", "claude"):
            old, current = (("codex-cli 0.177.9", "codex-cli 0.189.1") if provider == "codex"
                            else ("2.1.350 (Claude Code)", "2.2.1 (Claude Code)"))
            if provider == "claude":
                config = self.root / "claude-config"
                config.mkdir()
                self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(config)}))
            path = bin_dir / (provider + suffix)
            native = native_dir / (provider + suffix)
            launch = ({"session": {"script": [*HANDSHAKE, *read_account(2, OUT)]}} if provider == "codex"
                      else {"account": {"report_config_dir": True,
                                        "result": {"loggedIn": False, "authMethod": "none"}}})
            broken = ({"help": {"omit": ["--listen"]}},
                      {"session": {"script": [*HANDSHAKE, {"close_stdout": True}]}},
                      {"session": {"script": [HANDSHAKE[0], {"close_stdout": True}]}}) if provider == "codex" else (
                          {"account": {"result": {"loggedIn": True, "authMethod": "none"}}},)
            install_sidecar(fake_cli(), path, {"version": old}, f"{provider}-path.observed")
            entries = await Client().list_providers(operation="auth")
            entry = next(entry for entry in entries if entry.provider == provider)
            self.assertEqual((entry.executable, entry.version, entry.error.code), (path, old, "cli_too_old"))
            self.assertEqual((await Client().auth_status(provider)).error.code, "unsupported_setting")
            install_sidecar(fake_cli(), native, {"version": current, **launch}, f"{provider}-native.observed")
            for scenario in (None, *broken):
                with self.subTest(provider=provider, scenario=scenario):
                    if scenario is not None:
                        write_scenario(path.with_name(path.name + ".scenario.json"),
                                       {"version": current, **scenario}, f"{provider}-path.observed")
                    client = Client()
                    entries = await client.list_providers(operation="auth")
                    entry = next(entry for entry in entries if entry.provider == provider)
                    self.assertEqual((entry.executable, entry.version, entry.auth_status),
                                     (native, current, "signed_out"))
                    self.assertEqual((await client.auth_status(provider)).outcome, "succeeded")
                    explicit = Client(executables={provider: path})
                    entries = await explicit.list_providers(operation="auth")
                    entry = next(entry for entry in entries if entry.provider == provider)
                    self.assertEqual(entry.executable, path)
                    self.assertFalse(entry.compatible)
                    self.assertEqual((await explicit.auth_status(provider)).outcome, "failed")

    async def test_device_sign_in_falls_back_before_mutation(self):
        path_dir = self.root / "path"
        native_dir = self.root / ".local" / "bin"
        path_dir.mkdir()
        native_dir.mkdir(parents=True)
        self.enterContext(patch.dict(os.environ, {
            "PATH": str(path_dir), "HOME": str(self.root), "USERPROFILE": str(self.root),
        }))
        suffix = fake_cli().suffix
        install_sidecar(fake_cli(), path_dir / ("codex" + suffix), {
            "version": "codex-cli 0.178.0",
            "session": {"script": [HANDSHAKE[0], {"close_stdout": True}]},
        }, "path.observed")
        install_sidecar(fake_cli(), native_dir / ("codex" + suffix), {
            "version": "codex-cli 0.178.0",
            "session": {"script": [
                *HANDSHAKE, start(), challenge(self.sentinel), completed(LOGIN_ID, True),
                {"wait_for_file": _SEEN, "timeout_ms": 10000}, *read_account(3, ELIGIBLE),
            ]},
        }, "native.observed")
        path = path_dir / ("codex" + suffix)
        native_log = native_dir / "native.observed"
        sidecar = path.with_name(path.name + ".scenario.json")
        for request_id, explicit, early, succeeds in (
            (None, False, False, True), (2, False, False, True), (2, True, False, False),
            (99, False, False, False), (2, False, True, False),
        ):
            with self.subTest(request_id=request_id, explicit=explicit, early=early):
                if request_id is not None:
                    write_scenario(sidecar, {
                        "version": "codex-cli 0.189.1",
                        "session": {"script": [*HANDSHAKE, start(),
                                               *([completed(LOGIN_ID, True)] if early else []), {"send": {
                            "id": request_id, "error": {"code": -32601, "message": "Method not found"},
                        }}]},
                    }, "path.observed")
                before = read_observations(native_log)
                client = Client(executables={"codex": path} if explicit else None)
                seen = native_dir / _SEEN
                seen.unlink(missing_ok=True)
                events, result = await _auth_call(client, "codex", "sign_in", "device", seen)
                if succeeds:
                    self.assertEqual(list(map(type, events)), [AuthStarted, AuthDeviceChallenge, AuthFinished])
                    self.assertEqual(result.status, "signed_in_eligible")
                else:
                    self.assertEqual(result.error.code,
                                     "unsupported_setting" if explicit or early else "auth_flow_failed")
                    self.assertEqual(read_observations(native_log), before)

        logout = {"expect": {"id": 3, "method": "account/logout"}, "exact": True}
        native = native_dir / ("codex" + suffix)
        write_scenario(native.with_name(native.name + ".scenario.json"), {
            "version": "codex-cli 0.189.1",
            "session": {"script": [*HANDSHAKE, *read_account(2, ELIGIBLE), logout,
                                   {"send": {"id": 3, "result": {}}}, *read_account(4, OUT)]},
        }, "native.observed")
        write_scenario(sidecar, {
            "version": "codex-cli 0.189.1",
            "session": {"script": [*HANDSHAKE, *read_account(2, ELIGIBLE), logout, {"send": {
                "id": 3, "error": {"code": -32601, "message": "Method not found"},
            }}]},
        }, "path.observed")
        self.assertEqual((await Client().sign_out("codex")).status, "signed_out")
        before = read_observations(native_log)
        self.assertEqual((await Client(executables={"codex": path}).sign_out("codex")).error.code,
                         "unsupported_setting")
        self.assertEqual(read_observations(native_log), before)

    async def test_legacy_inventory_request_keeps_auth_shape(self):
        self.install([], version="codex-cli 0.177.9")
        request = {"type": "list_providers", "include_usage": False, "operation": "auth",
                   "deadline_seconds": 5, "executables": {
                       "codex": [str(self.root / ("codex" + fake_cli().suffix))],
                       "claude": [str(self.root / "missing")],
                   }}
        core = await asyncio.create_subprocess_exec(
            str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        )
        self.assertIn("operation_facts_v1", json.loads(await core.stdout.readline())["features"])
        # Keep stdin open until the inventory settles so it does not cancel the probes.
        core.stdin.write(json.dumps(request).encode() + b"\n")
        await core.stdin.drain()
        frame = json.loads(await asyncio.wait_for(core.stdout.readline(), 10))
        core.stdin.close()
        self.assertEqual(await asyncio.wait_for(core.wait(), 10), 0)
        codex, claude = frame["providers"]
        self.assertEqual(codex["error"]["code"], "unsupported_setting")
        for entry in (codex, claude):
            self.assertNotIn("operation_facts_v1", entry)
            checks = entry["feature_checks"]["auth"]
            self.assertEqual(set(checks), {"auth_status", "device_sign_in", "browser_sign_in",
                                           "terminal_sign_in", "code_sign_in", "sign_out"})
            self.assertTrue(all(value is None or isinstance(value, str) for value in checks.values()))

    async def test_missing_incompatible_and_prefixed_candidates(self):
        not_installed = Client(executables={"codex": self.root / "no-provider"})
        self.assertEqual((await not_installed.auth_status("codex")).error.code, "cli_missing")
        for extra in (
            {"version": "codex-cli 0.177.9"},
            {"help": {"omit": ["--listen"]}},
        ):
            name = f"old-{len(list(self.root.iterdir()))}"
            client = self.install([], name=name, **extra)
            self.assertEqual((await client.auth_status("codex")).error.code, "unsupported_setting")
            self.assertFalse(any("--listen" in entry["argv"] for entry in launches(self.root, name)))
        before = launches(self.root)
        client = Client(executables={"codex": (fake_cli(), self.sentinel)})
        self.assertEqual((await client.sign_out("codex")).error.code, "unsupported_setting")
        self.assertEqual(before, launches(self.root))

    async def test_invalid_operation_input_settles_after_cancel_cleanup(self):
        self.install([
            start(),
            {"stderr": self.sentinel},
            challenge(self.sentinel),
            {"expect": {"id": 3, "method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}, "exact": True},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        core = await asyncio.create_subprocess_exec(
            str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        self.assertIn("auth", json.loads(await core.stdout.readline())["features"])
        cli = self.root / ("codex" + fake_cli().suffix)
        request = AuthOperation("mid", "codex", "sign_in", "device", 20, (str(cli),))
        core.stdin.write(request.frame(20))
        await core.stdin.drain()
        self.assertEqual((await _next_auth_frame(core.stdout))["kind"], "started")
        self.assertEqual((await _next_auth_frame(core.stdout))["kind"], "device_challenge")
        write_scenario(cli.with_name(cli.name + ".scenario.json"),
                       {"session": {"script": [*HANDSHAKE, *read_account(2, OUT)]}},
                       "codex.observations.jsonl")
        terminal, diagnostics = await asyncio.wait_for(
            core.communicate(b'{"type":"cancel","unexpected":true}\n'), timeout=12,
        )
        self.assertEqual(core.returncode, 0)
        self.assertNotIn(self.sentinel.encode(), terminal + diagnostics)
        frames = [json.loads(line) for line in terminal.splitlines()]
        frames = [frame for frame in frames if frame != {"type": "auth_keepalive"}]
        self.assertEqual(len(frames), 1)
        self.assertEqual(frames[0]["type"], "finished")
        result = frames[0]["auth"]
        self.assertEqual(result["error"]["code"], "invalid_request")
        self.assertEqual((result["cancellation"], result["status"]), ("accepted", "signed_out"))

    async def test_stdout_disconnect_cancels_active_provider(self):
        client = self.install([
            start(), challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}},
            {"touch": "provider-cancelled"},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        cli = self.root / ("codex" + fake_cli().suffix)
        core = await asyncio.create_subprocess_exec(
            str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            await core.stdout.readline()
            core.stdin.write(AuthOperation("disconnect", "codex", "sign_in", "device", 60, (str(cli),)).frame(60))
            await core.stdin.drain()
            while json.loads(await core.stdout.readline()).get("kind") != "device_challenge":
                pass
            write_scenario(cli.with_name(cli.name + ".scenario.json"), {"session": {"script": [
                *HANDSHAKE, *read_account(2, OUT),
            ]}}, "codex.observations.jsonl")
            core.stdout._transport.close()
            self.assertTrue(await wait_for_path(self.root / "provider-cancelled", 5))
            self.assertEqual(await asyncio.wait_for(core.wait(), 8), 0)
            self.assertNotIn(self.sentinel.encode(), await core.stderr.read())
        finally:
            core.stdin.close()
            await asyncio.wait_for(core.wait(), 12)
        write_scenario(cli.with_name(cli.name + ".scenario.json"), {
            "version": "codex-cli 0.178.0", "session": {"script": [
                *HANDSHAKE, *read_account(2, OUT),
            ]},
        }, "codex.observations.jsonl")
        self.assertEqual((await client.sign_out("codex")).outcome, "succeeded")

    async def test_gated_store_revalidation_can_be_abandoned(self):
        client = self.install([])
        gate = self.root / "verify-gate"
        gate.mkdir()
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"auth-verify-reported:{gate}"}):
            async with client.start_sign_in("codex", method="device", deadline_seconds=30) as session:
                try:
                    self.assertTrue(await wait_for_path(gate / "exited", 5))
                    result = await asyncio.wait_for(session.cancel(), 8)
                    self.assertEqual(result.outcome, "cancelled")
                    other = self.install(read_account(2, OUT), name="reacquire")
                    with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": ""}):
                        self.assertEqual((await other.sign_out("codex")).outcome, "succeeded")
                finally:
                    (gate / "resume").touch()

    async def test_timeout_removes_challenge_for_a_slow_consumer(self):
        client = self.install([
            start(), challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel"}},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
        ])
        async with client.start_sign_in("codex", method="device", deadline_seconds=2) as session:
            result = await asyncio.wait_for(session.wait(), 10)
            events = await _all_events(session)
        self.assertEqual(result.outcome, "timed_out")
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthFinished])

    async def test_delayed_writer_omits_expired_challenge(self):
        self.install([
            start(), challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel"}},
            {"touch": "deadline-cancelled"},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
        ])
        gate = self.root / "writer-gate"
        gate.mkdir()
        cli = self.root / ("codex" + fake_cli().suffix)
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_WRITER_GATE": str(gate)}):
            core = await asyncio.create_subprocess_exec(
                str(real_core()), stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
        await core.stdout.readline()
        core.stdin.write(AuthOperation("delayed", "codex", "sign_in", "device", 2, (str(cli),)).frame(2))
        await core.stdin.drain()
        try:
            self.assertTrue(await wait_for_path(gate / "writer-paused", 4))
            self.assertTrue(await wait_for_path(self.root / "deadline-cancelled", 6))
        finally:
            (gate / "resume").touch()
        stdout = await asyncio.wait_for(core.stdout.read(), 10)
        await asyncio.wait_for(core.wait(), 5)
        core.stdin.close()
        self.assertNotIn(self.sentinel.encode(), stdout)
        result = json.loads(stdout.splitlines()[-1])["auth"]
        self.assertEqual(result["outcome"], "timed_out")
        self.assertTrue(result["error"]["message"].endswith(DEVICE_TIMEOUT_HINT))

    async def test_raw_provider_failures_are_fixed(self):
        for number, (step, code) in enumerate((
            ({"send": {"id": 2, "error": {"code": -32000, "message": self.sentinel}}}, "auth_flow_failed"),
            ({"send": {"id": 2, "error": {"code": -32600, "message":
                "device code login is not enabled for this Codex server. Use the browser login or verify the server URL."}}}, "auth_device_disabled"),
            ({"send": {"id": 2, "error": {"code": -32600, "message":
                f"Request rejected. Device Code Login Is Not Enabled on this host. {self.sentinel}"}}}, "auth_device_disabled"),
            ({"send": {"id": 2, "error": {"code": -32600, "message":
                f"Invalid account parameters. {self.sentinel}"}}}, "auth_flow_failed"),
            ({"send": {"id": 2, "error": {"code": -32000, "message":
                "device code login is not enabled"}}}, "auth_flow_failed"),
            ({"emit_raw": "{" + self.sentinel}, "auth_flow_failed"),
            ({"stdout": self.sentinel * 5000 + "\n"}, "auth_flow_failed"),
            (completed(STALE_ID, False, self.sentinel) | {"repeat": 17}, "auth_flow_failed"),
            (challenge(self.sentinel, type="apiKey", loginId=None), "auth_flow_failed"),
        )):
            with self.subTest(case=number):
                client = self.install([start(), step], name=f"codex-error-{number}")
                async with client.start_sign_in("codex", method="device", deadline_seconds=8) as session:
                    result = await session.wait()
                self.assertEqual(result.error.code, code)
                self.assertNotIn(self.sentinel, repr(result))


def test_sdk_invalid_auth_frame_is_redacted():
    secret = uuid.uuid4().hex
    operation = AuthOperation("id", "codex", "sign_in", "device", 10, None)
    decoder = operation.inbound()
    decoder.accept(_HELLO)
    invalid = json.dumps({"type": "auth_event", **operation.identity(), "sequence": 1,
                          "kind": "device_challenge", "data": {"code": secret}}).encode()
    try:
        decoder.accept(invalid)
    except WireError as error:
        assert secret not in repr(error)
        assert error.__cause__ is None and error.__context__ is None
    else:
        raise AssertionError("Invalid challenge was accepted")


async def _next_auth_frame(stream):
    while True:
        frame = json.loads(await stream.readline())
        if frame["type"] != "auth_keepalive":
            return frame


@contextmanager
def _windows_console_handle(name):
    """Borrow a console device directly, without CPython's stream access rules."""
    import ctypes
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    create = kernel.CreateFileW
    create.argtypes = (
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    )
    create.restype = wintypes.HANDLE
    close = kernel.CloseHandle
    close.argtypes = (wintypes.HANDLE,)
    close.restype = wintypes.BOOL
    generic_read_write = 0xC0000000
    share_read_write = 3
    open_existing = 3
    handle = create(name, generic_read_write, share_read_write, None, open_existing, 0, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield ctypes.c_void_p(handle)
    finally:
        if not close(handle):
            raise ctypes.WinError(ctypes.get_last_error())


def _windows_console_text():
    import ctypes

    class Coord(ctypes.Structure):
        _fields_ = [("x", ctypes.c_short), ("y", ctypes.c_short)]

    class BufferInfo(ctypes.Structure):
        _fields_ = [
            ("size", Coord), ("cursor", Coord), ("attributes", ctypes.c_ushort),
            ("window", ctypes.c_short * 4), ("max_size", Coord),
        ]

    kernel = ctypes.windll.kernel32
    with _windows_console_handle("CONOUT$") as handle:
        info = BufferInfo()
        assert kernel.GetConsoleScreenBufferInfo(handle, ctypes.byref(info))
        start = max(0, info.cursor.y - 2)
        count = info.size.x * (info.cursor.y - start + 1)
        output = ctypes.create_unicode_buffer(count + 1)
        read = ctypes.c_uint()
        assert kernel.ReadConsoleOutputCharacterW(handle, output, count, Coord(0, start), ctypes.byref(read))
        return output[:read.value]


def _descendants(root):
    """Describe the live processes below `root` by PID, parent, state and command name."""
    if os.name == "nt":
        return ""
    listing = subprocess.run(
        ["/bin/ps", "-A", "-o", "pid=,ppid=,stat=,ucomm="], capture_output=True, text=True, check=False, timeout=5,
    )
    rows = [line.split(None, 3) for line in listing.stdout.splitlines()]
    family = {str(root)}
    while found := {row[0] for row in rows if row[1] in family} - family:
        family |= found
    return "\n".join(" ".join(row) for row in rows if row[0] in family)


def _terminal_test_worker(test, fd, background):
    import faulthandler
    import unittest

    # Say where a stuck worker waits before the parent's limit of 25 seconds.
    faulthandler.dump_traceback_later(20)
    foreground_job = None
    if os.name == "nt":
        import ctypes

        kernel = ctypes.windll.kernel32
        assert kernel.SetConsoleCtrlHandler(None, 1)

        def modes():
            result = []
            for name in ("CONIN$", "CONOUT$"):
                with _windows_console_handle(name) as handle:
                    mode = ctypes.c_uint()
                    assert kernel.GetConsoleMode(handle, ctypes.byref(mode))
                    result.append(mode.value)
            return result
    else:
        import fcntl
        import termios

        fcntl.ioctl(fd, termios.TIOCSCTTY, 0)
        os.environ["AGENT_SUBPROCESS_TEST_TERMINAL_FD"] = str(fd)
        try:
            terminal = os.open("/dev/tty", os.O_RDWR | os.O_NOCTTY)
        except PermissionError:
            print("test PTY access denied", file=sys.stderr)
            raise SystemExit(77)
        os.close(terminal)
        expected = os.getpgrp()
        if background:
            foreground_job = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"], process_group=0)
            expected = foreground_job.pid
        os.tcsetpgrp(fd, expected)

        def modes():
            return os.tcgetpgrp(fd), termios.tcgetattr(fd)

    try:
        before = modes()
        suite = unittest.defaultTestLoader.loadTestsFromName(test)
        result = unittest.TextTestRunner().run(suite)
        assert modes() == before, "terminal modes or foreground group changed"
        if foreground_job is not None:
            assert foreground_job.poll() is None, "foreground job was interrupted"
        raise SystemExit(not result.wasSuccessful())
    finally:
        if foreground_job is not None:
            foreground_job.terminate()
            foreground_job.wait()


async def _all_events(session):
    return [event async for event in session.events()]


async def _second_sdk_sign_out(executable, provider="codex"):
    """Run a separate Python host and its own core against the configured store."""
    process = await asyncio.create_subprocess_exec(
        sys.executable, "-c",
        "import asyncio, json, sys; from agent_subprocess import Client; "
        "result = asyncio.run(Client(executables={sys.argv[2]: sys.argv[1]}).sign_out(sys.argv[2])); "
        "print(json.dumps(result.error.code if result.error else result.outcome))",
        str(executable), provider, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    stdout, stderr = await asyncio.wait_for(process.communicate(), timeout=12)
    assert process.returncode == 0, stderr
    return json.loads(stdout)


class AuthTransportTest(IsolatedAsyncioTestCase):
    def test_a_failed_gui_result_shows_the_sentence_of_the_core(self):
        operation = AuthOperation("id", "claude", "sign_in", "gui", 10, None)
        decoder = operation.inbound()
        decoder.accept(_HELLO)
        result = decoder.accept(json.dumps({"type": "finished", "auth": {
            **operation.identity(), "outcome": "failed", "status": "unknown", "plan": None,
            "error": {"code": "auth_busy", "message": "A sentence of the core."}, "cancellation": None,
        }}).encode()).result
        self.assertEqual((result.error.code, result.error.message, result.status),
                         ("auth_busy", "A sentence of the core.", "unknown"))

    async def test_gui_old_core_refuses_before_sending_request(self):
        with workspace_directory() as directory:
            root = Path(directory).resolve()
            executable = root / fake_core().name
            install_sidecar(fake_core(), executable, {"stdin": "on_demand", "steps": [
                {"emit": {"type": "hello", "protocol": 1, "core_version": "0.9.0", "features": ["auth"]}},
                {"read_stdin": {}},
            ]}, "core.observations.jsonl")
            # Exercise negotiation with the production cleanup budget.
            # The watchdog cases below deliberately keep a core alive past a short budget.
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(executable)}):
                async with Client().start_sign_in("claude", method="gui") as sign_in:
                    result = await sign_in.wait()
                    await asyncio.wait_for(sign_in._transport.closed(), 10)
            self.assertEqual((result.error.code, result.status), ("core_error", "unknown"))
            self.assertEqual(result.error.message, OLDER_CORE)
            records = read_observations(root / "core.observations.jsonl")
            self.assertTrue(any(row["event"] == "write" for row in records))
            self.assertFalse(any(row["event"] == "read" for row in records))

    def test_the_new_members_are_taken_only_from_a_frame_that_may_carry_them(self):
        told = {"account_email": ADDRESS}
        end = {"sign_in_ends_at": "2027-01-18T17:00:54+00:00"}
        eligible = {"outcome": "succeeded", "status": "signed_in_eligible", "plan": "max", "error": None}
        failed = {"outcome": "failed", "status": "signed_in_eligible", "plan": "max",
                  "error": {"code": "auth_busy", "message": "A sentence."}}
        ineligible = {**eligible, "status": "signed_in_ineligible"}
        for action, include, result, extra in (
            ("status", False, eligible, told),
            ("sign_out", False, {**eligible, "status": "signed_out", "plan": None}, told),
            ("sign_out", False, {**eligible, "status": "signed_out", "plan": None}, end),
            ("status", True, failed, told),
            ("status", True, failed, end),
            ("status", True, ineligible, told),
            ("status", True, ineligible, end),
        ):
            with self.subTest(action=action, result=result["outcome"], extra=list(extra), include=include):
                operation = AuthOperation("id", "claude", action, None, 10, None, include)
                decoder = operation.inbound()
                decoder.accept(_HELLO)
                decoder.accept(json.dumps({"type": "auth_event", **operation.identity(), "kind": "started",
                                           "data": {}, "sequence": 1}).encode())
                with self.assertRaises(WireError):
                    decoder.accept(json.dumps({"type": "finished", "auth": {
                        **operation.identity(), **result, "cancellation": None, **extra}}).encode())

    async def test_an_old_core_refuses_an_asked_address_before_the_request(self):
        with workspace_directory() as directory:
            root = Path(directory).resolve()
            executable = root / fake_core().name
            features = [name for name in CURRENT if name != "account_identity"]
            install_sidecar(fake_core(), executable, {"stdin": "on_demand", "steps": [
                {"emit": {"type": "hello", "protocol": 1, "core_version": "0.22.0", "features": features}},
                {"read_stdin": {}},
            ]}, "core.observations.jsonl")
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(executable)}):
                result = await Client().auth_status("claude", include_identity=True)
            self.assertEqual((result.error.code, result.error.message, result.account_email),
                             ("core_error", OLDER_CORE, None))
            self.assertFalse(any(row["event"] == "read" for row in read_observations(root / "core.observations.jsonl")))

    async def test_gui_watchdog(self):
        from agent_subprocess._transport import core_transport as _core_transport

        transport = _core_transport.CoreTransport
        for mode, expected, fallback in (
            ("prelaunch_timeout", "timeout", False),
            ("launched_timeout", "timeout", True),
            ("launched_cancel", "cancelled", False),
            ("forged_challenge", "protocol_error", False),
        ):
            with self.subTest(mode=mode), workspace_directory() as directory:
                root = Path(directory).resolve()
                executable = root / fake_core().name
                auth_id = uuid.uuid4()
                operation = AuthOperation(auth_id.hex, "claude", "sign_in", "gui", 10, None)
                secret = uuid.uuid4().hex
                steps = [{"emit": {"type": "hello", "protocol": 1, "core_version": "0.9.0",
                                   "features": CURRENT}}]
                event = {"type": "auth_event", **operation.identity()}
                steps += [{"read_stdin": {"lines": 1}},
                          {"emit": {**event, "sequence": 1, "kind": "started", "data": {}}}]
                if mode.startswith("launched"):
                    steps.append({"emit": {**event, "sequence": 2, "kind": "gui_started", "data": {}}})
                if mode == "forged_challenge":
                    steps.append({"emit": {**event, "sequence": 2, "kind": "device_challenge",
                                           "data": {"url": "https://auth.openai.com/codex/device", "code": secret}}})
                # The core stays until the SDK has its answer, however slow the machine: one that
                # ended first would turn it into `core_error`. The SDK never kills an auth core.
                steps.append({"wait_for_file": "release", "timeout_ms": 60000})
                install_sidecar(fake_core(), executable, {"stdin": "on_demand", "steps": steps},
                                "core.observations.jsonl")
                with (
                    patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(executable)}),
                    patch("agent_subprocess._auth.uuid4", return_value=auth_id),
                    patch.object(_core_transport, "CoreTransport",
                                 side_effect=lambda *a, **kw: transport(*a, watchdog_seconds=0.15, **kw)),
                ):
                    async with Client().start_sign_in("claude", method="gui", deadline_seconds=10) as sign_in:
                        try:
                            if mode != "forged_challenge":
                                events = sign_in.events()
                                self.assertIsInstance(await anext(events), AuthStarted)
                                if mode.startswith("launched"):
                                    self.assertIsInstance(await anext(events), AuthGuiStarted)
                                if mode == "launched_cancel":
                                    await sign_in.cancel()
                                else:
                                    # The deadline passes only now: a core still starting when the
                                    # watchdog expires is a `core_error`, and a slow start is not
                                    # what these cases are about.
                                    # Still ahead, so that the timers run, and later than the hello
                                    # even within one clock tick: a deadline ordered before it ends
                                    # the core as a failed handshake.
                                    sign_in._transport._facts.deadline = asyncio.get_running_loop().time() + 0.1
                                    sign_in._transport._evaluate()
                            result = await sign_in.wait()
                            if mode.endswith("timeout"):
                                self.assertTrue(sign_in._transport._expired)
                                self.assertEqual(sign_in._transport._kills, set())
                        finally:
                            (root / "release").touch()
                            # Also after a failure: the folder must stay until the core has seen the file.
                            # `wait` does not raise, so it cannot replace the error that led here.
                            closing = asyncio.ensure_future(sign_in._transport.closed())
                            await asyncio.wait([closing], timeout=5)
                        closing.result()
                self.assertEqual((result.error.code, result.status), (expected, "unknown"))
                self.assertEqual(GUI_TERMINAL_HINT in result.error.message, fallback)
                self.assertNotIn(secret, repr(result))

    async def test_invalid_core_challenge_is_discarded_and_stdin_closes(self):
        secret = uuid.uuid4().hex
        auth_id = uuid.uuid4()
        operation = AuthOperation(auth_id.hex, "codex", "sign_in", "device", 10, None)
        with workspace_directory() as directory:
            root = Path(directory).resolve()
            executable = root / ("fake-core" + fake_core().suffix)
            fake_success = {
                "type": "finished", "auth": {
                    **operation.identity(), "outcome": "succeeded", "status": "signed_in_eligible",
                    "plan": "plus", "error": None, "cancellation": None,
                },
            }
            install_sidecar(fake_core(), executable, {"stdin": "on_demand", "steps": [
                {"emit": {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": CURRENT}},
                {"read_stdin": {"lines": 1}},
                {"emit": {"type": "auth_event", **operation.identity(), "sequence": 1,
                          "kind": "started", "data": {}}},
                {"emit": {"type": "auth_event", **operation.identity(), "sequence": 2,
                          "kind": "device_challenge", "data": {"url": secret, "code": secret}}},
                {"emit": fake_success},
                {"read_stdin": {}},
            ]}, "core.observations.jsonl")
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(executable)}):
                with patch("agent_subprocess._auth.uuid4", return_value=auth_id):
                    async with Client().start_sign_in("codex", method="device") as session:
                        events = [event async for event in session.events()]
                        result = await session.wait()
            self.assertEqual(list(map(type, events)), [AuthStarted, AuthFinished])
            self.assertEqual((result.outcome, result.error.code), ("failed", "core_error"))
            self.assertNotIn(secret, repr(result))
            entries = read_observations(root / "core.observations.jsonl")
            self.assertTrue(any(entry["event"] == "eof" for entry in entries))


def test_shared_auth_contradictions_violate_the_sdk_contract():
    frames = json.loads((REPOSITORY / "tests/conformance/auth-invalid-frames.json").read_text())
    for index, frame in enumerate(frames):
        identity = frame.get("auth", frame)
        operation = AuthOperation("id", "codex", identity["action"],
                                  "device" if identity["action"] == "sign_in" else None, 10, None)
        decoder = operation.inbound()
        decoder.accept(_HELLO)
        decoder.accept(json.dumps({"type": "auth_event", **operation.identity(), "sequence": 1,
                                   "kind": "started", "data": {}}).encode())
        if identity["action"] == "sign_in" and frame["type"] == "finished":
            decoder.accept(json.dumps({
                "type": "auth_event", **operation.identity(), "sequence": 2, "kind": "device_challenge",
                "data": {"url": "https://auth.openai.com/codex/device", "code": "CODE-1234"},
            }).encode())
        try:
            decoder.accept(json.dumps(frame).encode())
        except WireError:
            refused = True
        else:
            refused = False
        assert refused, (index, frame["type"])


def test_a_sign_in_error_message_beyond_the_shared_limit_is_a_bad_frame():
    for length, kept in ((256, True), (257, False), (0, False)):
        operation = AuthOperation("id", "codex", "status", None, 10, None)
        decoder = operation.inbound()
        decoder.accept(_HELLO)
        frame = {"type": "finished", "auth": {
            **operation.identity(), "outcome": "failed", "status": "unknown", "plan": None, "cancellation": None,
            "error": {"code": "auth_flow_failed", "message": "x" * length}}}
        try:
            result = decoder.accept(json.dumps(frame).encode()).result
        except WireError:
            assert not kept, length
        else:
            assert kept and result.error.message == "x" * length, length
