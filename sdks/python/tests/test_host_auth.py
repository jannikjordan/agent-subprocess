"""Exercise the public auth API through the real core and a synthetic App Server."""

import asyncio
import json
import os
import pickle
import sys
import uuid
from pathlib import Path
from unittest import IsolatedAsyncioTestCase
from unittest.mock import patch

from _repository import REPOSITORY
from _binaries import fake_cli, fake_core, needs_debug_core, real_core
from _scenarios import install_sidecar, launches, observations, read_observations, wait_for_path, workspace_directory, write_scenario

from agent_subprocess import AuthDeviceChallenge, AuthFinished, AuthStarted, Client
from agent_subprocess._auth import AuthOperation
from agent_subprocess._wire import WireError

LOGIN_ID = "00000000-0000-4000-8000-00000000aabb"
STALE_ID = "00000000-0000-4000-8000-00000000bbbb"
OUT = {"account": None, "requiresOpenaiAuth": True}
ELIGIBLE = {"account": {"type": "chatgpt", "planType": "plus", "email": None}, "requiresOpenaiAuth": True}
HANDSHAKE = [
    {"expect": {"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent_subprocess"}}}},
    {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": {"$var": "codex_home"},
                                 "platformFamily": "synthetic", "platformOs": "synthetic"}}},
    {"expect": {"method": "initialized"}, "exact": True},
]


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
            *read_account(3, ELIGIBLE),
        ])
        with self.assertNoLogs("agent_subprocess", level="DEBUG"):
            async with client.start_sign_in("codex", method="device") as session:
                events = [event async for event in session.events()]
                result = await session.wait()
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthDeviceChallenge, AuthFinished])
        self.assertEqual(events[1].code, self.sentinel)
        with self.assertRaises(TypeError):
            pickle.dumps(events[1])
        with self.assertRaises(TypeError):
            events[1].__getstate__()
        self.assertEqual((result.outcome, result.status, result.plan), ("succeeded", "signed_in_eligible", "plus"))
        entries = observations(self.root)
        self.assertNotIn(self.sentinel, repr((events, result, entries)))
        started = [entry for entry in launches(self.root) if "app-server" in entry["argv"] and "--listen" in entry["argv"]]
        self.assertEqual([entry["env"]["CODEX_HOME"] for entry in started], [str(self.home)])

    async def test_status_checks_and_logout(self):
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
        for number, (reply, account, expected) in enumerate((
            ({}, OUT, "succeeded"),
            ({}, ELIGIBLE, "failed"),
            ({"unexpected": True}, OUT, "failed"),
        )):
            client = self.install([
                {"expect": {"id": 2, "method": "account/logout"}, "exact": True},
                {"send": {"id": 2, "result": reply}}, *read_account(3, account),
            ], name=f"codex-logout-{number}")
            self.assertEqual((await client.sign_out("codex")).outcome, expected)

    async def test_discovery_and_static_refusals(self):
        client = self.install(read_account(2, OUT))
        codex, claude = await client.list_providers(operation="auth")
        checks = {check.name: check for check in codex.feature_status(operation="auth")}
        self.assertTrue(checks["auth_status"].available)
        self.assertEqual(checks["device_sign_in"].message, "not live-verified")
        self.assertEqual(claude.feature_status(operation="auth"), ())
        before = launches(self.root)
        async with client.start_sign_in("codex", method="browser") as session:
            result = await session.wait()
        self.assertEqual(result.error.code, "unsupported_setting")
        self.assertIn("1455", result.error.message)
        self.assertEqual((await client.auth_status("claude")).error.code, "unsupported_setting")
        self.assertEqual(before, launches(self.root))

    async def test_cancel_reaps_acknowledging_server_and_holds_backend_lock(self):
        client = self.install([
            start(),
            challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel", "params": {"loginId": LOGIN_ID}}},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        competing = self.install([
            {"expect": {"id": 2, "method": "account/logout"}, "exact": True},
            {"send": {"id": 2, "result": {}}},
            *read_account(3, OUT),
        ], name="competing")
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

    async def test_watchdog_leaves_active_auth_lock_with_core(self):
        from agent_subprocess import _core

        client = self.install([
            start(),
            challenge(self.sentinel),
            {"expect": {"method": "account/login/cancel"}},
            {"send": {"id": 3, "result": {"status": "canceled"}}},
            {"sleep_ms": 15000},
        ])
        competing = self.install([
            {"expect": {"id": 2, "method": "account/logout"}, "exact": True},
            {"send": {"id": 2, "result": {}}},
            *read_account(3, OUT),
        ], name="watchdog-competing")
        transport_type = _core.CoreTransport

        def short_watchdog(*args, **kwargs):
            return transport_type(*args, watchdog_seconds=0.1, **kwargs)

        with patch.object(_core, "CoreTransport", short_watchdog), patch.object(_core, "_KILL_AT_EXPIRY", True):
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
                *HANDSHAKE, {"expect": {"method": "account/logout"}},
                {"send": {"id": 2, "result": {}}}, *read_account(3, OUT),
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
                    other = self.install([
                        {"expect": {"method": "account/logout"}},
                        {"send": {"id": 2, "result": {}}}, *read_account(3, OUT),
                    ], name="reacquire")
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
        self.assertEqual(json.loads(stdout.splitlines()[-1])["auth"]["outcome"], "timed_out")

    async def test_raw_provider_failures_are_fixed(self):
        for number, (step, code) in enumerate((
            ({"send": {"id": 2, "error": {"code": -32000, "message": self.sentinel}}}, "auth_flow_failed"),
            ({"send": {"id": 2, "error": {"code": -32600, "message":
                "device code login is not enabled for this Codex server. Use the browser login or verify the server URL."}}}, "auth_device_disabled"),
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
    decoder.accept(b'{"type":"hello","protocol":1,"core_version":"0.8.0","features":["auth"]}')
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


async def _all_events(session):
    return [event async for event in session.events()]


async def _second_sdk_sign_out(executable):
    """Run a separate Python host and its own core against the configured store."""
    process = await asyncio.create_subprocess_exec(
        sys.executable, "-c",
        "import asyncio, json, sys; from agent_subprocess import Client; "
        "result = asyncio.run(Client(executables={'codex': sys.argv[1]}).sign_out('codex')); "
        "print(json.dumps(result.error.code if result.error else result.outcome))",
        str(executable), stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    stdout, stderr = await asyncio.wait_for(process.communicate(), timeout=12)
    assert process.returncode == 0, stderr
    return json.loads(stdout)


class AuthTransportTest(IsolatedAsyncioTestCase):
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
                {"emit": {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": ["auth"]}},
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
    frames = json.loads((REPOSITORY / "protocol/conformance/auth-invalid-frames.json").read_text())
    for frame in frames:
        identity = frame.get("auth", frame)
        operation = AuthOperation("id", "codex", identity["action"],
                                  "device" if identity["action"] == "sign_in" else None, 10, None)
        decoder = operation.inbound()
        decoder.accept(b'{"type":"hello","protocol":1,"core_version":"0.8.0","features":["auth"]}')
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
            continue
        raise AssertionError(f"Accepted contradictory auth frame: {frame['type']}")
