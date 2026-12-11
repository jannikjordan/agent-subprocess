"""Credential-free checks for the row launcher and independent watchdog."""

import asyncio
import hashlib
import io
import json
import os
import select
import signal
import socket
import subprocess
import sys
import threading
import time
import unittest
from contextlib import contextmanager, redirect_stderr, redirect_stdout, suppress
from pathlib import Path
from unittest.mock import Mock, patch

import test_live_run as base

import live_boundary as boundary
import live_native as native_plan
from test_live_modes import require_seatbelt, require_socket

harness = base.live_run
PYTHON = Path(sys.executable).resolve()
HERE = Path(__file__).resolve()
THREAD = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"
PROVIDER = r"""
import json, os, signal, socket, sys
from urllib.parse import urlsplit

def emit(**frame):
    print(json.dumps(frame), flush=True)

args = sys.argv[2:]
cwd = os.getcwd()
thread = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"

def sentinel():
    try:
        open(os.path.join(os.path.dirname(__file__), "sentinel"), "w").close()
    except PermissionError:
        return
    raise RuntimeError("The provider could write outside scratch")

if args == ["--version"]:
    print("2.1.345 (Claude Code)")
elif args[-1:] == ["--help"]:
    if "app-server" in args:
        print("Usage: codex app-server [options]\nOptions:\n  -c <config>\n      --listen <URL>")
        sys.exit(0)
    print("Usage: claude [options]\nOptions:")
    for option in ("print", "input-format", "output-format", "verbose", "include-partial-messages",
                   "permission-prompts", "permission-mode", "model", "effort", "resume", "name"):
        print(f"  --{option}")
elif args[:1] == ["agents"]:
    print("[]")
elif args[:2] in (["auth", "status"], ["login", "status"], ["--no-daemon", "archive"]):
    assert not {"ANTHROPIC_API_KEY", "OPENAI_API_KEY", "NO_PROXY", "ALL_PROXY"} & os.environ.keys()
    print("fixture")
elif "app-server" in args:
    sentinel()
    with open(f"app-server-{os.getpgrp()}", "w") as marker:
        marker.write(str(os.getpgrp()))
    local = {"environmentId": "local", "cwd": cwd, "runtimeWorkspaceRoots": [cwd]}
    native = {"id": thread, "cwd": cwd, "environments": [local]}
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        method, params = request["method"], request.get("params", {})
        result = {
            "initialize": {"userAgent": "fixture", "codexHome": os.path.expanduser("~/.codex"),
                           "platformFamily": "unix", "platformOs": "macos"},
            "configRequirements/read": {"requirements": None},
            "config/read": {"config": {"projects": {cwd: {"trust_level": "trusted"}}}},
            "collaborationMode/list": {"data": []}, "thread/read": {"thread": native},
        }.get(method)
        if method in ("thread/start", "thread/resume"):
            sandbox = {"type": "dangerFullAccess"} if params["sandbox"] == "danger-full-access" else {
                "type": "workspaceWrite", "excludeTmpdirEnvVar": True}
            result = dict(thread=native, cwd=cwd, sandbox=sandbox, runtimeWorkspaceRoots=[cwd],
                          model="gpt-6-luna", reasoningEffort="low", activePermissionProfile=None,
                          approvalPolicy=params["approvalPolicy"], approvalsReviewer=params["approvalsReviewer"])
        if method == "turn/start":
            turn = {"id": "turn", "items": [], "status": "inProgress", "error": None}
            emit(id=request["id"], result={"turn": turn})
            emit(method="turn/completed", params={"threadId": thread, "turn": dict(turn, status="completed")})
        else:
            assert result is not None, method
            emit(id=request["id"], result=result)
else:
    sentinel()
    request = json.loads(sys.stdin.readline())
    mode = args[args.index("--permission-mode") + 1]
    with open(f"mode-{mode}-{os.getpgrp()}", "w") as marker:
        marker.write(str(os.getpgrp()))
    if sys.argv[1] == "hold":
        assert not {"ANTHROPIC_API_KEY", "OPENAI_API_KEY", "NO_PROXY", "ALL_PROXY",
                    "https_proxy", "all_proxy", "NODE_EXTRA_CA_CERTS"} & os.environ.keys()
        assert {os.environ[name] for name in ("TMPDIR", "TMP", "TEMP")} == {
            os.path.join(os.path.dirname(cwd), "tmp")
        }
        signal.alarm(25)
        child = os.fork()
        if not child:
            signal.alarm(25)
            signal.pause()
            os._exit(1)
        proxy = urlsplit(os.environ["HTTPS_PROXY"])
        with socket.create_connection((proxy.hostname, proxy.port), timeout=5) as conn:
            conn.sendall(b"CONNECT fixture.invalid:443 HTTP/1.1\r\n\r\n")
            with conn.makefile("rb") as wire:
                status = wire.readline()
                assert status.startswith(b"HTTP/1.1 200 ")
                assert wire.readline() == b"\r\n"
                conn.sendall(f"{os.getpid()} {child}\n".encode())
                conn.settimeout(None)
                wire.read(1)
        signal.pause()
    response = {"current_permission_mode": mode, "commands": []}
    emit(type="control_response", response={"subtype": "success",
         "request_id": request["request_id"], "response": response})
    def initialize():
        emit(type="system", subtype="init", cwd=os.getcwd(), session_id=thread, tools=[],
             model="haiku", permissionMode=mode, mcp_servers=[])
    initialize()
    for line in sys.stdin:
        if json.loads(line).get("type") == "user":
            initialize()
            emit(type="result", subtype="success", is_error=False, result="fixture",
                 session_id=thread, usage={"input_tokens": 1, "output_tokens": 1})
"""


def fixture_for(provider, *, hold=False):
    """Use only the synthetic Python fixture inside the assembled profile."""
    hosts = ("fixture.invalid",) if hold else ()
    return boundary.ElevatedFixture(
        (str(PYTHON), "-I", "-B", str(provider), "hold" if hold else "normal"),
        hosts=hosts, reads=(provider,),
    )


def fixture_exec(source):
    return boundary.acknowledged_command([str(PYTHON), "-I", "-B", "-c", source])


@contextmanager
def local_upstream(port):
    """Redirect only the synthetic test host in the watchdog test interpreter."""
    real_command = harness.internal_command

    def command(role, *args):
        if role == "_elevated_watchdog":
            return (str(PYTHON), "-B", str(HERE), "_fixture_watchdog", str(port), *map(str, args))
        return real_command(role, *args)

    with patch.object(harness, "internal_command", command):
        yield


@unittest.skipIf(os.name == "nt", "The elevated harness requires POSIX locks and descriptors")
class CampaignTest(base.ScratchTest):
    def begin(self):
        self.harness("start", "--holder", "fixture")
        self.harness("finish", "--holder", "fixture")
        self.harness("start", "--elevated", "--holder", "fixture")
        self.in_harness_env()
        return harness.Run.current()

    def test_elevated_start_preserves_git_and_helpers_do_not_spawn_bare(self):
        self.harness("start", "--holder", "fixture")
        self.harness("finish", "--holder", "fixture")
        (self.codex_ws / "kept").write_text("fixture")
        before = base.repository_state(self.codex_ws)
        self.harness("start", "--elevated", "--holder", "fixture")
        self.assertIn("Elevated lease: idle", self.harness("status"))
        self.harness("finish", "--holder", "fixture")
        self.assertEqual(base.repository_state(self.codex_ws), before)
        self.harness("start", "--elevated", "--holder", "fixture")
        self.state_file.unlink()
        self.assertIn("control state missing", self.harness("status"))
        self.assertFalse(self.calls.exists())
        self.harness("finish", "--holder", "fixture", code=1)

    def test_campaign_requires_row_and_preflight_before_any_helper(self):
        run = self.begin()
        self.assertEqual(run.state()["max_minutes"], 15)
        with run.elevated_workspace("claude") as root:
            with self.assertRaisesRegex(harness.HarnessError, "row-bound"):
                with run.launch(root / "ws", self.env):
                    self.fail("An unwrapped launch was admitted")
            with (
                patch.object(boundary, "preflight", return_value="unavailable"),
                patch.object(subprocess, "Popen") as spawn,
                self.assertRaisesRegex(harness.HarnessError, "Seatbelt unavailable"),
            ):
                with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(PYTHON)) as launch:
                    launch.invoke(["auth", "status"])
            spawn.assert_not_called()
        self.assertEqual(run.state()["launches"], 0)

    def test_scratch_cleanup_and_finish_serialization(self):
        run = self.begin()
        for fail in (False, True):
            with suppress(ValueError), run.elevated_workspace("codex") as root:
                (root / "ws" / "fixture").touch()
                if fail:
                    raise ValueError("fixture")
            self.assertFalse(root.exists())
        mkdir = Path.mkdir

        def partial(path, *args, **kwargs):
            mkdir(path, *args, **kwargs)
            if harness.RUN_NAME.fullmatch(path.name):
                self.assertIn(str(path), run.state()["scratch"])
                self.assertIn("active", self.harness("finish", "--holder", "fixture", code=1))
                raise KeyboardInterrupt

        with patch.object(Path, "mkdir", partial), self.assertRaises(KeyboardInterrupt):
            with run.elevated_workspace("codex"):
                self.fail("Partially prepared workspace was admitted")
        self.assertEqual(run.state()["scratch"], [])
        self.assertEqual(list(self.codex_ws.glob("run-*")), [])

    def test_lease_status_distinguishes_active_stale_failed_and_keeps_scratch(self):
        run = self.begin()
        lease = self.control / harness.ELEVATED_LEASE
        with suppress(ValueError), run.elevated_workspace("codex") as root:
            harness.publish_lease("active", lease, root)
            with harness.file_lock(self.control / harness.ACTIVE_LOCK, harness.fcntl.LOCK_EX):
                self.assertIn("Elevated lease: active", self.harness("status"))
            self.assertIn("Elevated lease: stale", self.harness("status"))
            harness.publish_lease("failed", lease, root)
            raise ValueError("fixture")
        self.assertTrue(root.exists())
        with run.elevated_workspace("codex") as refused:
            with self.assertRaisesRegex(harness.HarnessError, "interlock"):
                with run.launch(refused / "ws", self.env, row="X-A", fixture=fixture_for(PYTHON)):
                    self.fail("An unsettled lease admitted a new row")
        self.assertFalse(refused.exists())
        self.assertIn("Elevated lease: failed", self.harness("status"))
        self.assertIn("interlock", self.harness("finish", "--holder", "fixture", code=1))
        self.assertTrue(lease.exists())
        self.assertFalse(self.calls.exists())

    def test_watchdog_exit_before_ready_publishes_failed_lease(self):
        run = self.begin()
        with (
            run.elevated_workspace("claude") as root,
            patch.object(boundary, "preflight", return_value=None),
            patch.object(harness, "internal_command", return_value=("/usr/bin/true",)),
            self.assertRaisesRegex(harness.HarnessError, "did not start"),
        ):
            with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(PYTHON)):
                self.fail("The watchdog never reported readiness")
        self.assertIn("Elevated lease: failed", self.harness("status"))

    def test_generation_records_and_capture_use_registered_group(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            g = self.watchdog(run, root)
            provider = "import json, os; print(json.dumps({'pgid': os.getpgrp(), 'flag': input()}))"
            commands = (["--permission-mode", "auto"], ["--resume", THREAD, "--permission-mode", "default"])
            for port, args in enumerate(commands, 12345):
                proxy = Mock(port=port)
                proxy.join.return_value = True
                with (
                    patch.object(boundary, "ConnectProxy", return_value=proxy),
                    patch.object(boundary, "wrapped_command", return_value=fixture_exec(provider)),
                ):
                    code, frame = self.forward(g, args, b'{"sent":"fixture"}\n')
                self.assertEqual(code, 0)
                record = run.state()["generations"][-1]
                self.assertTrue(record["exec_released"])
                self.assertEqual((record["status"], record["startup"], record["pgid"]), ("settled", "acknowledged", frame["pgid"]))
                sends, receives = g.observed[-2:]
                self.assertEqual(sends[:2], (record["generation"], "send"))
                self.assertEqual(receives, (record["generation"], "receive", frame))
            self.assertEqual(run.state()["launches"], 2)
            with patch.object(boundary, "ConnectProxy") as proxy:
                self.assertEqual(self.forward(g, [], b"", cwd=root / "outside"), (126, None))
            proxy.assert_not_called()

    def test_native_refresh_rejection_is_counted_and_blocks_the_next_generation(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("claude", root, self.home, PYTHON)
            watcher.hosts = native_plan.HOSTS["claude"]
            proxy = Mock(port=12345)
            proxy.counts.return_value = {"tunnels": 0, "rejected": 1}
            proxy.join.return_value = True
            command = [
                *native_plan.CLAUDE_SDK_ARGS, "--permission-mode", "auto", "--model", "haiku",
            ]
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy) as connect,
                patch.object(boundary, "wrapped_command", return_value=fixture_exec("pass")),
                patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False)),
            ):
                code, _ = self.forward(watcher, command, b"")
                self.assertEqual(code, 125)
                self.assertEqual(self.forward(watcher, command, b""), (126, None))
                connect.assert_called_once_with(native_plan.HOSTS["claude"])
            receipt, = run.state()["generations"]
            self.assertEqual((receipt["status"], receipt["rejected"], receipt["tunnels"]), ("settled", 1, 0))

    def test_fixture_auth_status_forwards_stdout_and_settles(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            proxy = Mock(port=12345)
            proxy.join.return_value = True
            command = fixture_exec('print(\'{"fixture": "auth"}\')')
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy),
                patch.object(boundary, "wrapped_command", return_value=command),
            ):
                self.assertEqual(self.forward(watcher, ["auth", "status"], b""), (0, {"fixture": "auth"}))
            receipt, = run.state()["generations"]
            self.assertEqual((receipt["kind"], receipt["status"]), ("auth", "settled"))
            self.assertFalse(watcher.stopped.is_set())

    def test_codex_preflight_keeps_api_key_bytes_out_of_supervisor_output(self):
        self.assert_codex_preflight_no_persistence(native=False)

    def test_native_codex_preflight_contains_account_artifacts(self):
        require_seatbelt(self)
        self.assert_codex_preflight_no_persistence(native=True)

    def assert_codex_preflight_no_persistence(self, *, native):
        run = self.begin()
        credential = hashlib.sha256(b"synthetic credential fixture").hexdigest().encode()
        fragments = (credential, credential[:12], credential[-12:])
        provider = self.root / "fake-account-provider"
        provider.write_text(r"""
import hashlib, json, os, pathlib, sqlite3, sys, time
key = hashlib.sha256(b"synthetic credential fixture").hexdigest()
if "--help" in sys.argv:
    print("--config --listen")
elif sys.argv[1:3] == ["login", "status"]:
    print(key[:12] + "..." + key[-12:], file=sys.stderr)
else:
    message = json.loads(input())
    assert message["method"] == "initialize"
    print(json.dumps({"id": message["id"], "result": {}}), flush=True)
    assert json.loads(input())["method"] == "initialized"
    message = json.loads(input())
    assert message["method"] == "account/read" and message["params"] == {"refreshToken": False}
    account = None
    store = pathlib.Path(os.environ["HOME"]) / ".codex"
    if (store / "auth.json").exists():
        installation_id = store / "installation_id"
        with open(os.open(installation_id, os.O_CREAT | os.O_RDWR, 0o644), "r+b") as file:
            value = file.read()
            assert value == b"12345678-1234-1234-1234-123456789abc"
            file.seek(0)
            file.write(value)
        settings = {arg.split("=", 1)[0]: json.loads(arg.split("=", 1)[1])
                    for arg in sys.argv if arg.startswith(("log_dir=", "sqlite_home="))}
        diagnostics = pathlib.Path(settings["log_dir"])
        state = pathlib.Path(settings["sqlite_home"])
        with sqlite3.connect(state / "logs_2.sqlite") as db:
            db.execute("create table logs (value text)")
            db.execute("insert into logs values (?)", (key,))
        (diagnostics / "diagnostic.log").write_text(key)
        (diagnostics / "provider.pid").write_text(str(os.getpid()))
        if pathlib.Path("check-seatbelt").exists():
            try:
                installation_id.unlink()
            except PermissionError:
                pass
            else:
                raise AssertionError("the account probe could unlink the installation ID")
            for path in (pathlib.Path("unconfined.log"), diagnostics.parent / "unconfined.sqlite"):
                try:
                    path.write_text(key)
                except PermissionError:
                    pass
                else:
                    raise AssertionError("diagnostics escaped the account probe directory")
        assert {os.environ[name] for name in ("TMPDIR", "TMP", "TEMP")} == {str(diagnostics)}
        print(key, file=sys.stderr)
        case = pathlib.Path("account-case").read_text()
        if case == "malformed":
            print('{"broken":' + key, flush=True)
            sys.exit(0)
        kind = "apiKey" if case == "api-key" else "chatgpt"
        account = {"type": kind, "extra": key}
    print(json.dumps({"id": message["id"], "result": {
        "requiresOpenaiAuth": True, "account": account,
    }}), flush=True)
    if account is not None and case == "timeout":
        time.sleep(15)
""")
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, provider)
            watcher.row = "X-F"
            watcher.native.credential.parent.mkdir(exist_ok=True)
            watcher.native.credential.write_bytes(b"synthetic fixture")
            watcher.native.credential.chmod(0o600)
            installation_id = watcher.native.store / "installation_id"
            installation_id.write_bytes(b"12345678-1234-1234-1234-123456789abc")
            watcher.guard.paths = watcher.native.guarded_paths()
            watcher.guard.__enter__()
            proxy = Mock(port=12345)
            proxy.counts.return_value = {"tunnels": 0, "rejected": 0}
            proxy.join.return_value = True
            captured = []
            seen_accounts = []
            console = io.StringIO()
            probe = watcher._probe_call
            render_profile = boundary.wrapped_command
            if native:
                (root / "ws" / "check-seatbelt").touch()

            def observe(*args):
                if args[1] == "tls_probe":
                    return 0, b""
                result = probe(*args)
                captured.append(bytes(result[1]))
                return result

            def wrapped(profile, argv, inventory, **settings):
                # The real CLI is a Mach-O executable. This fixture needs an explicit
                # interpreter so the assembled profile grants its Python runtime.
                target = argv.index(str(provider))
                argv = [*argv[:target], str(PYTHON), "-I", "-B", *argv[target:]]
                settings["reads"] = tuple(dict.fromkeys((*settings["reads"], provider)))
                command = render_profile(profile, argv, inventory, **settings)
                if inventory.probe_scratch is not None:
                    self.assertFalse(any((inventory.state, inventory.state_roots,
                                          inventory.state_files, inventory.shared_state)))
                    self.assertTrue(inventory.probe_scratch.is_relative_to(root / "tmp"))
                    self.assertEqual(inventory.installation_id, installation_id)
                return command if native else boundary.acknowledged_command(argv)

            def audit(_window, pid, *, auth):
                if auth:
                    scratch, = (root / "tmp").glob("account-*")
                    self.assertEqual(pid, int((scratch / "provider.pid").read_text()))
                    self.assertEqual((scratch / "diagnostic.log").read_bytes(), credential)
                    self.assertTrue((scratch / "logs_2.sqlite").is_file())
                    seen_accounts.append(pid)
                return frozenset(), False

            with (
                patch.object(native_plan.NativePlan, "backend", return_value="file"),
                patch.object(native_plan, "ACCOUNT_SECONDS", 1.5),
                patch.object(watcher, "_native_sentinel"),
                patch.object(watcher, "_probe_call", side_effect=observe),
                patch.object(boundary, "ConnectProxy", side_effect=lambda hosts: Mock(
                    port=12345 + run.state()["launches"], counts=proxy.counts, join=proxy.join,
                )),
                patch.object(boundary, "wrapped_command", side_effect=wrapped),
                patch.object(native_plan, "observe_ipc", side_effect=audit),
                redirect_stdout(console), redirect_stderr(console),
            ):
                for case in ("api-key", "healthy", "malformed", "timeout"):
                    with self.subTest(case=case):
                        (root / "ws" / "account-case").write_text(case)
                        if case == "healthy":
                            watcher._native_gate()
                        else:
                            with self.assertRaises(native_plan.Unestablished):
                                watcher._native_gate()
                        self.assertEqual(list((root / "tmp").glob("account-*")), [])
                        for file in self.root.rglob("*"):
                            if file.is_file():
                                contents = file.read_bytes()
                                self.assertFalse(any(fragment in contents for fragment in fragments),
                                                 "credential reached a persistent file")
            self.assertEqual(len(seen_accounts), 4)
            for output in (*captured, console.getvalue().encode(), json.dumps(watcher.observed).encode()):
                self.assertFalse(any(fragment in output for fragment in fragments), "credential reached the supervisor")

    def test_native_archive_accepts_only_the_thread_created_by_the_row(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.row = "X-F"
            request = {"method": "thread/start", "id": 8}
            response = {"id": 8, "result": {"thread": {"id": THREAD}}}
            watcher._observe_thread(1, "send", request)
            watcher._observe_thread(2, "receive", response)
            command = ["--no-daemon", "archive", THREAD]
            with patch.object(boundary, "ConnectProxy") as proxy:
                self.assertEqual(self.forward(watcher, command, b""), (126, None))
                proxy.assert_not_called()
            watcher._observe_thread(1, "receive", response)
            proxy = Mock(port=12345)
            proxy.counts.return_value = {"tunnels": 0, "rejected": 0}
            proxy.join.return_value = True
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy) as connect,
                patch.object(boundary, "wrapped_command", return_value=fixture_exec("pass")),
                patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False)),
            ):
                self.assertEqual(self.forward(watcher, command, b""), (0, None))
                connect.assert_called_once_with(())
            self.assertTrue(run.state()["codex_threads"][0]["archived"])

    def test_native_generation_refuses_missing_ipc_evidence(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("claude", root, self.home, PYTHON)
            proxy = Mock(port=12345)
            proxy.counts.return_value = {"tunnels": 1, "rejected": 0}
            proxy.join.return_value = True
            command = [*native_plan.CLAUDE_SDK_ARGS, "--permission-mode", "auto", "--model", "haiku"]
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy),
                patch.object(boundary, "wrapped_command", return_value=fixture_exec("pass")),
                patch.object(native_plan, "observe_ipc", side_effect=native_plan.Unestablished("missing evidence")),
            ):
                code, _ = self.forward(watcher, command, b"")
                self.assertEqual(code, 125)
                self.assertTrue(watcher.row_blocked)

    def test_failed_registration_never_opens_exec_gate(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            g = self.watchdog(run, root)
            record = g._record

            def refuse(receipt, status, **fields):
                if status == "registered":
                    raise OSError("fixture")
                record(receipt, status, **fields)

            with (
                patch.object(g, "_record", side_effect=refuse),
                patch.object(boundary, "ConnectProxy", return_value=Mock(port=12345)),
                patch.object(boundary, "wrapped_command", return_value=fixture_exec("print('unexpected')")),
            ):
                code, frame = self.forward(g, [], b"")
            self.assertEqual((code, frame), (126, None))
            self.assertTrue(g.failed)
            self.assertFalse(run.state()["generations"][0]["exec_released"])

    def test_held_proxy_worker_cannot_delay_group_stop(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            g = self.watchdog(run, root)
            proxy = Mock(port=12345)
            release = threading.Event()
            worker = threading.Thread(target=release.wait, daemon=True)
            self.addCleanup(release.set)
            worker.start()
            server = Mock(_lock=threading.Lock(), _thread=worker, _workers=set(), _failed=False)
            stopped = []

            def confirm():
                try:
                    os.killpg(run.state()["generations"][0]["pgid"], 0)
                except ProcessLookupError:
                    stopped.append(True)
                return boundary.LocalServer.join(server, timeout=0.01)

            proxy.join.side_effect = confirm
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy) as connect,
                patch.object(boundary, "wrapped_command", return_value=fixture_exec("pass")),
            ):
                self.assertEqual(self.forward(g, [], b""), (126, None))
                self.assertEqual(self.forward(g, [], b""), (126, None))
                connect.assert_called_once()
            self.assertTrue(g.failed)
            self.assertEqual(stopped, [True])
            proxy.revoke.assert_called_once()

    def test_profile_rejection_blocks_next_spawn(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            g = self.watchdog(run, root)
            fail = "raise SystemExit(65)"
            with (
                patch.object(boundary, "ConnectProxy", side_effect=[Mock(port=12345), Mock(port=12346)]) as proxy,
                patch.object(boundary, "wrapped_command", side_effect=[fixture_exec(fail), [str(PYTHON), "-I", "-c", fail]]),
            ):
                self.assertEqual(self.forward(g, [], b""), (65, None))
                for _ in range(2):
                    self.assertEqual(self.forward(g, [], b""), (126, None))
                self.assertEqual(proxy.call_count, 2)
            self.assertEqual([e["status"] for e in run.state()["generations"]], ["settled", "boundary_failed"])
            self.assertTrue(g.failed)

    def test_shutdown_drains_queued_startup_status(self):
        waiting = [str(PYTHON), "-B", "-c", "import signal; signal.pause()"]
        for status, command in (("acknowledged", fixture_exec("pass")), ("interrupted", waiting)):
            with self.subTest(status=status), open(os.devnull, "rb+") as null:
                group = boundary.ProviderGroup(command, [null.fileno()] * 3, self.root, {})
                wrapper, watcher = socket.socketpair()
                with wrapper, watcher:
                    stopped = threading.Event()
                    try:
                        group.start()
                        if status == "acknowledged":
                            self.assertTrue(select.select([group.status], [], [], 5)[0])
                        stopped.set()
                        self.assertEqual(group.result(watcher, stopped), 126)
                    finally:
                        self.assertTrue(group.stop())
                self.assertEqual(group.startup, status)

    def watchdog(self, run, root):
        """Create a production invocation handler without binding a host socket."""
        read, write = os.pipe()
        self.addCleanup(os.close, read)
        self.addCleanup(os.close, write)
        watcher, driver = socket.socketpair()
        self.addCleanup(driver.close)
        inventory = boundary.PathInventory(root, ())
        spec = harness.ElevatedLaunch(run, "C-A", time.monotonic() + 10, inventory, fixture_for(PYTHON), True)
        spec.ticket.mkdir(mode=0o700)
        g = harness.ElevatedWatchdog(spec.ticket, read, spec._description(), watcher.detach())
        self.addCleanup(g.trace.close)
        g.guard.__enter__()
        self.addCleanup(g.guard.__exit__)
        g.observed = []
        self.enterContext(patch.object(g, "_observe", side_effect=lambda *frame: g.observed.append(frame)))
        self.enterContext(patch.object(native_plan, "begin_ipc", return_value=Mock()))
        return g

    def forward(self, watchdog, args, content, *, cwd=None):
        """Exercise the actual descriptor handoff and bounded relay over a socketpair."""
        wrapper, watcher = socket.socketpair()
        wrapper.settimeout(8)
        in_read, in_write = os.pipe()
        out_read, out_write = os.pipe()
        worker = threading.Thread(target=watchdog._serve, args=(watcher,))
        with wrapper, open(os.devnull, "rb+") as null, os.fdopen(out_read, "rb") as output:
            os.write(in_write, content)
            os.close(in_write)
            worker.start()
            try:
                code = boundary.request_provider(
                    wrapper, args, (in_read, out_write, null.fileno()), cwd=cwd or watchdog.inventory.run / "ws",
                )
            finally:
                os.close(in_read)
                os.close(out_write)
                worker.join(timeout=8)
                self.assertFalse(worker.is_alive())
            return code, json.loads(raw) if (raw := output.read()) else None

    def native(self):
        require_seatbelt(self)
        require_socket(self, ("127.0.0.1", 0))
        require_socket(self, str(self.root / "sock"), socket.AF_UNIX)
        provider = self.root / "provider.py"
        provider.write_text(PROVIDER)
        (self.root / "sentinel").write_bytes(b"protected")
        self.addCleanup(lambda: self.assertEqual((self.root / "sentinel").read_bytes(), b"protected"))
        return self.begin(), provider

    def core(self):
        core = os.environ.get("AGENT_SUBPROCESS_CORE_PATH")
        if not core or not Path(core).is_file():
            self.skipTest("set AGENT_SUBPROCESS_CORE_PATH to the debug candidate core")
        self.env["AGENT_SUBPROCESS_CORE_TEST_CONFINE"] = str(self.root)

    def test_native_sdk_open_narrow_resume_and_helpers_are_counted(self):
        run, provider = self.native()
        self.core()
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_PERMISSION_MODE_CANDIDATE": "claude:auto_review,codex:full_access",
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        with run.elevated_workspace("claude") as root:
            with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(provider), capture=True) as launch:
                self.assertEqual(launch.invoke(["auth", "status"], read_stdout=True).stdout, b"fixture\n")
                asyncio.run(asyncio.wait_for(sdk_session(launch.executable, root / "ws"), 25))
            receipts = launch.generations()
            by_generation = {entry["generation"]: entry for entry in receipts}
            modes = {}
            for record in launch.frames():
                frame = record["frame"]
                if record["direction"] == "receive" and frame.get("subtype") == "init":
                    mode = frame["permissionMode"]
                    receipt = by_generation[record["generation"]]
                    self.assertEqual(receipt["row"], record["row"])
                    marker = root / "ws" / f"mode-{mode}-{receipt['pgid']}"
                    self.assertEqual(int(marker.read_text()), receipt["pgid"])
                    modes.setdefault(mode, set()).add(record["generation"])
            self.assertEqual({mode: len(generations) for mode, generations in modes.items()}, {"auto": 1, "manual": 2})
            kinds = [entry["kind"] for entry in receipts]
            self.assertEqual(kinds.count("auth"), 1)
            self.assertEqual(kinds.count("resume"), 2)
            self.assertTrue(all(entry["status"] == "settled" for entry in receipts))
        with run.elevated_workspace("codex") as root:
            home = root / "home" / ".codex"
            home.mkdir()
            with (
                run.launch(root / "ws", self.env, row="X-F", fixture=fixture_for(provider), capture=True) as launch,
                patch.dict(os.environ, {"CODEX_HOME": str(home)}),  # SDK override after harness validation.
            ):
                self.assertEqual(launch.invoke(["login", "status"]).returncode, 0)
                asyncio.run(asyncio.wait_for(sdk_session(launch.executable, root / "ws", provider="codex"), 25))
                self.assertEqual(launch.invoke(["--no-daemon", "archive", THREAD]).returncode, 0)
            cleanup = launch.generations()
            frames = launch.frames()
            opens = [r for r in frames if r["frame"].get("method") in ("thread/start", "thread/resume")]
            self.assertEqual([r["frame"]["method"] for r in opens], ["thread/start", "thread/resume", "thread/resume"])
            self.assertEqual([r["generation"] for r in opens], [e["generation"] for e in cleanup if e["kind"] == "session"])
            for entry, request in zip((e for e in cleanup if e["kind"] == "session"), opens, strict=True):
                reply, = [r["frame"] for r in frames if r["direction"] == "receive"
                          and r["generation"] == request["generation"] and r["frame"].get("id") == request["frame"]["id"]]
                self.assertEqual(reply["result"]["thread"]["id"], THREAD)
                self.assertEqual(int((root / "ws" / f"app-server-{entry['pgid']}").read_text()), entry["pgid"])
        self.assertEqual(run.state()["launches"], len(receipts) + len(cleanup))

    def test_native_guard_change_stops_the_next_generation(self):
        run, provider = self.native()
        with run.elevated_workspace("claude") as root:
            with self.assertRaisesRegex(harness.HarnessError, "confirm settlement"):
                with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(provider)) as launch:
                    self.assertEqual(launch.invoke(["auth", "status"]).returncode, 0)
                    (root / "home" / ".claude.json").write_text("{}")
                    self.assertNotEqual(launch.invoke(["auth", "status"]).returncode, 0)
            self.assertEqual(run.state()["launches"], 1)
        self.assertTrue(root.exists())
        self.assertIn("Elevated lease: failed", self.harness("status"))

    def test_native_sdk_sigkill_revokes_tunnel_and_stops_registered_group(self):
        self.abandon_sdk(kill=True)

    def test_native_sdk_deadline_revokes_tunnel_and_stops_registered_group(self):
        self.abandon_sdk(kill=False)

    def abandon_sdk(self, *, kill):
        run, provider = self.native()
        self.core()
        if not kill:
            with run._update() as data:
                data["deadline"] = time.monotonic() + 8
        with socket.create_server(("127.0.0.1", 0)) as upstream:
            upstream.settimeout(12)
            driver = subprocess.Popen(  # The driver imports the SDK from the active venv.
                [sys.executable, "-B", str(HERE), "_fixture_driver", str(provider), str(upstream.getsockname()[1])],
                env=self.env | {"ANTHROPIC_API_KEY": "fixture", "OPENAI_API_KEY": "fixture",
                                "NO_PROXY": "*", "https_proxy": "http://127.0.0.1:1",
                                "NODE_EXTRA_CA_CERTS": "/fixture-missing"},
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
            )
            try:
                with upstream.accept()[0] as tunnel:
                    tunnel.settimeout(5)
                    with tunnel.makefile("rb") as wire:
                        pids = tuple(map(int, wire.readline(64).split()))
                    group = run.state()["generations"][-1]
                    self.assertEqual(group["status"], "registered")
                    self.assertEqual([os.getpgid(pid) for pid in pids], [group["pgid"]] * 2)
                    self.assertNotEqual(group["pgid"], driver.pid)
                    self.assertIn("Elevated lease: active", self.harness("status"))
                    self.assertIn("active", self.harness("finish", "--holder", "fixture", code=1))
                    if kill:
                        driver.kill()
                        self.assertEqual(driver.wait(timeout=5), -signal.SIGKILL)
                    else:
                        tunnel.settimeout(12)
                    self.assertEqual(tunnel.recv(1), b"")
                if not kill:
                    self.assertNotEqual(driver.wait(timeout=12), 0)
                lease = self.control / harness.ELEVATED_LEASE
                deadline = time.monotonic() + 10
                while lease.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertFalse(lease.exists())
                with self.assertRaises(ProcessLookupError):
                    os.killpg(group["pgid"], 0)
                for pid in pids:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(pid, 0)
                self.assertEqual((run.state()["generations"][-1]["status"], run.state()["scratch"]), ("settled", []))
                self.assertEqual(run.state()["config_changes"], 0)
                self.assertEqual(run.state()["timeouts"], int(not kill))
            finally:
                if driver.poll() is None:
                    driver.kill()
                    driver.wait(timeout=5)


async def sdk_session(executable, cwd, *, hold=False, provider="claude"):
    """Use the public SDK for the initial open, narrowing, and cold resume."""
    from agent_subprocess import Client, SessionRequest

    client = Client(executables={provider: executable})
    settings = {
        "provider": provider, "cwd": cwd, "workspace_trusted": True,
        **({"model": "haiku"} if provider == "claude" else {"model": "gpt-6-luna", "effort": "low"}),
    }
    elevated = "auto_review" if provider == "claude" else "full_access"

    async def until(events, predicate):
        async for event in events:
            if event.kind == "finished":
                raise RuntimeError("The fixture session ended before attestation")
            if predicate(event):
                return event
        raise RuntimeError("No matching public event")

    async with await client.open_session(SessionRequest(
        **settings, approval_mode=elevated, acknowledge_unrestricted=provider == "codex",
    )) as session:
        events = session.events()
        await until(events, lambda event: event.kind == "session" and event.approval_mode == elevated)
        if hold:
            raise RuntimeError("The held fixture unexpectedly completed initialization")
        await session.send("Fixture turn.")
        await until(events, lambda event: event.kind == "turn_finished" and event.outcome == "completed")
        if (await session.set_approval_mode("ask")).outcome != "accepted":
            raise RuntimeError("The fixture did not narrow to ask")
        await until(events, lambda event: event.kind == "session" and event.approval_mode == "ask")
    async with await client.open_session(SessionRequest(**settings, resume_session_id=THREAD)) as session:
        await until(session.events(), lambda event: event.kind == "session" and event.approval_mode == "ask")


if __name__ == "__main__" and sys.argv[1:2] in (["_fixture_watchdog"], ["_fixture_driver"]):
    assert sys.flags.dont_write_bytecode

if __name__ == "__main__" and sys.argv[1:2] == ["_fixture_watchdog"]:
    port, liveness, ready, *trace = map(int, sys.argv[2:])
    with (
        patch.object(boundary, "public_route", return_value=(socket.AF_INET, ("127.0.0.1", port))),
        patch.object(boundary, "host_local", return_value=False),
    ):
        ticket = Path.cwd()
        sys.exit(harness.ElevatedWatchdog(ticket, liveness, harness.read_json(ticket / "fixture.json"), *trace).watch(ready))
elif __name__ == "__main__" and sys.argv[1:2] == ["_fixture_driver"]:
    run = harness.Run.current()
    os.environ["AGENT_SUBPROCESS_CORE_TEST_PERMISSION_MODE_CANDIDATE"] = "claude:auto_review"
    with local_upstream(int(sys.argv[3])), run.elevated_workspace("claude") as root:
        with run.launch(root / "ws", {}, row="C-A", fixture=fixture_for(Path(sys.argv[2]), hold=True)) as launch:
            asyncio.run(sdk_session(launch.executable, root / "ws", hold=True))
elif __name__ == "__main__":
    unittest.main()
