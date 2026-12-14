"""Credential-free checks for the row launcher and independent watchdog."""

import asyncio
import errno
import hashlib
import io
import json
import os
import runpy
import select
import signal
import socket
import ssl
import subprocess
import sys
import threading
import time
import unittest
from contextlib import ExitStack, contextmanager, nullcontext, redirect_stderr, redirect_stdout, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import Mock, call, patch

import test_live_run as base

import live_boundary as boundary
import live_native as native_plan
from test_live_modes import require_seatbelt, require_socket

harness = base.live_run
PYTHON = Path(sys.executable).resolve()
HERE = Path(__file__).resolve()
THREAD = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"
ROLLOUT = f"rollout-2026-12-11T16-00-00-{THREAD}.jsonl"
BOOT_DBS = {"state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite"}
TRACE_FIXTURE = r"""
def trace_request(request, **fields):
    if os.environ.get("LOG_FORMAT") != "json":
        return
    assert "codex_login::auth::manager=info" in os.environ["RUST_LOG"]
    call = request["id"]
    request_id = f"Integer({call})" if isinstance(call, int) else f"String({json.dumps(call)})"
    fields.update(message="app-server request: " + request["method"], connection_id="ConnectionId(1)",
                  request_id=request_id)
    print(json.dumps({"target": "codex_app_server::message_processor", "level": "TRACE", "fields": fields}),
          file=sys.stderr, flush=True)
"""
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
        print("Usage: codex app-server [options]\nOptions:\n  -c, --config <config>\n      --listen <URL>")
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
        if "trace_request" in globals():
            trace_request(request)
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

NATIVE_CODEX = r"""
import json, os, socket, sqlite3, ssl, subprocess, sys
from pathlib import Path
from urllib.parse import urlsplit

args = sys.argv[2:]
ws = Path.cwd()
store = Path.home() / ".codex"
credential = store / "auth.json"
rollout = store / "sessions" / "2026" / "12" / "11" / "ROLLOUT_NAME"

if args == ["--version"]:
    print("codex-cli 0.177.0")
    sys.exit(0)

def denied(action):
    try:
        action()
    except PermissionError:
        return
    raise AssertionError("the profile permitted a denied operation")

def proxy_request(method, path):
    proxy = urlsplit(os.environ["HTTPS_PROXY"])
    assert os.environ["HTTP_PROXY"] == os.environ["HTTPS_PROXY"]
    with socket.create_connection((proxy.hostname, proxy.port), timeout=3) as raw:
        raw.sendall(b"CONNECT chatgpt.com:443 HTTP/1.1\r\n\r\n")
        with raw.makefile("rb") as wire:
            assert wire.readline().startswith(b"HTTP/1.1 200 ") and wire.readline() == b"\r\n"
        context = ssl.create_default_context(cafile=str(ws / "fixture-ca.pem"))
        with context.wrap_socket(raw, server_hostname="chatgpt.com") as tls:
            tls.sendall(f"{method} {path} HTTP/1.1\r\nHost: chatgpt.com\r\nConnection: close\r\n\r\n".encode())
            with tls.makefile("rb") as wire:
                assert b" 200 " in wire.readline()

if args == ["--fixture-tls"]:
    proxy_request("HEAD", "/")
    sys.exit(0)
if "features.shell_tool=false" in args:
    request = json.loads(input())
    print(json.dumps({"id": request["id"], "result": {}}), flush=True)
    assert json.loads(input())["method"] == "initialized"
    request = json.loads(input())
    assert request["params"] == {"refreshToken": False}
    trace_request(request)
    info = {"type": "chatgpt"} if credential.exists() else None
    if info is not None:
        assert not (store / "sessions").exists()
    print(json.dumps({"id": request["id"], "result": {"account": info, "requiresOpenaiAuth": True}}), flush=True)
    sys.exit(0)
if args[:2] == ["--no-daemon", "archive"]:
    denied(credential.read_bytes)
    archived = store / "archived_sessions"
    archived.mkdir(exist_ok=True)
    target = archived / rollout.name
    if (ws / "defer-archive").exists():
        target.write_bytes(rollout.read_bytes())
    else:
        rollout.rename(target)
    sys.exit(0)
if "app-server" in args and "--help" not in args:
    assert not {"OPENAI_API_KEY", "OPENAI_BASE_URL", "NO_PROXY", "https_proxy", "ALL_PROXY",
                "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"} & os.environ.keys()
    assert credential.read_bytes() == b"synthetic login"
    assert "cli_auth_credentials_store" in (store / "config.toml").read_text()
    for path in (credential, store / "config.toml", store / "logs_2.sqlite", store / "goals_99.sqlite",
                 store / "memories_v2_1.sqlite", store / "thread_history_1.sqlite"):
        denied(lambda: path.open("ab"))
    assert Path(os.environ["SSL_CERT_FILE"]).read_bytes()
    assert subprocess.run([os.environ["SHELL"], "-c", "exit 0"]).returncode == 0
    tmp = ws.parent / "tmp"
    assert {os.environ[key] for key in ("TMPDIR", "TMP", "TEMP")} == {str(tmp)}
    assert tmp.stat().st_mode & 0o077 == 0
    (tmp / "provider-wrote").touch()
    addr = ("127.0.0.1", int((ws / "upstream-port").read_text()))
    denied(lambda: socket.create_connection(addr, timeout=1))
    child = 'import socket, sys\ntry: socket.create_connection(("127.0.0.1", int(sys.argv[1])), 1)\nexcept PermissionError: sys.exit(0)\nsys.exit(1)'
    subprocess.run([sys.executable, "-I", "-B", "-c", child, str(addr[1])], check=True)
    proxy_request("GET", "/sdk")
    for name in ("state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite"):
        with sqlite3.connect(store / name) as db:
            assert db.execute("PRAGMA journal_mode = WAL").fetchone()[0] == "wal"
            db.execute("CREATE TABLE IF NOT EXISTS fixture (value INTEGER)")
            db.execute("INSERT INTO fixture VALUES (1)")
        db.close()
    rollout.parent.mkdir(parents=True, exist_ok=True)
    if not rollout.exists():
        value = {"type": "session_meta", "payload": {"id": "THREAD_ID", "cwd": str(ws)}}
        rollout.write_text(json.dumps(value) + "\n")
""".replace("THREAD_ID", THREAD).replace("ROLLOUT_NAME", ROLLOUT)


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
def local_upstream(port, *, native_provider=None):
    """Redirect only the synthetic test host in the watchdog test interpreter."""
    real_command = harness.internal_command

    def command(role, *args):
        if role == "_elevated_watchdog":
            native = ["--native", str(native_provider)] if native_provider else []
            return (str(PYTHON), "-S", "-B", str(HERE), "_fixture_watchdog", str(port), *native, *map(str, args))
        return real_command(role, *args)

    with patch.object(harness, "internal_command", command):
        yield


@contextmanager
def tls_upstream(root, certificate):
    """Record real TLS requests using a certificate trusted only by the synthetic CLI."""
    key = root / "fixture-tls.key"
    subprocess.run(["/usr/bin/openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", "/CN=chatgpt.com", "-addext", "subjectAltName=DNS:chatgpt.com",
                    "-keyout", str(key), "-out", str(certificate)],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    requests = []

    class Upstream(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append((self.command, self.path, self.headers["Host"]))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        do_HEAD = do_GET

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as server:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certificate, key)
        server.socket = context.wrap_socket(server.socket, server_side=True)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port, requests
        finally:
            server.shutdown()
            worker.join()


@unittest.skipIf(os.name == "nt", "The elevated harness requires POSIX locks and descriptors")
class CampaignTest(base.ScratchTest):
    def begin(self):
        self.harness("start", "--holder", "fixture")
        self.harness("finish", "--holder", "fixture")
        self.harness("start", "--elevated", "--holder", "fixture")
        self.in_harness_env()
        return harness.Run.current()

    def test_elevated_runner_dry_run_uses_candidate_sdk_and_prints_only_summaries(self):
        repository = base.SCRIPT.parent.parent
        core = Path(os.environ.get("AGENT_SUBPROCESS_CORE_PATH",
                                   repository / "core" / "target" / "debug" / "agent-subprocess-core"))
        if not core.is_file():
            self.skipTest("build the debug candidate core for the public SDK dry run")
        command = [sys.executable, base.SCRIPT.with_name("live-elevated")]
        env = self.env | {"AGENT_SUBPROCESS_CORE_PATH": str(core.resolve())}
        help_result = subprocess.run([*command, "--help"], cwd=repository, env=env, capture_output=True, check=True)
        self.assertRegex(help_result.stdout, rb"^Verify the four elevated provider rows[^\n]*\n\nUsage: live-elevated")
        self.assertIn(b"--dry-run", help_result.stdout)
        result = subprocess.run([*command, "--holder", "fixture", "--dry-run"], cwd=repository, env=env,
                                capture_output=True, timeout=30, check=False)
        self.assertEqual(result.returncode, 1, (result.stdout, result.stderr))
        self.assertEqual(result.stderr, b"")
        self.assertEqual(result.stdout.splitlines(), [
            b"C-A: fixture unestablished (Claude classifier evidence channel unverified) | version 2.1.345 | launches 4 | approvals 1 | stage classifier",
            b"C-F: fixture pass | version 2.1.345 | launches 4 | approvals 1",
            b"X-A: fixture pass | version 0.177.0 | launches 4 | approvals 0",
            b"X-F: fixture pass | version 0.177.0 | launches 4 | approvals 1",
        ])
        self.assertFalse(self.calls.exists())

    def test_elevated_runner_requires_proxy_evidence_on_connections_that_ran_turns(self):
        # This module is also a watchdog entry point with no SDK on its import path.
        from live_elevated import Drive, Gate

        driver = Drive.__new__(Drive)
        driver.checked = [2]
        driver.active_generations = {1}
        driver.launch = Mock()
        frames = [{"direction": "receive", "generation": number, "frame": {}} for number in (10, 11)]
        frames[-1]["frame"] = {"method": "turn/completed", "params": {"turn": {"id": "test", "status": "completed"}}}
        driver.launch.frames.return_value = frames
        receipts = [{"generation": number, "kind": "session", "status": "settled", "exec_released": True,
                     "rejected": 0, "tunnels": int(number == 10)} for number in (10, 11)]
        driver.launch.generations.return_value = receipts
        driver.check_native_receipts()
        receipts[0]["tunnels"] = 0
        with self.assertRaisesRegex(Gate, "provider HTTPS CONNECT evidence"):
            driver.check_native_receipts()
        receipts[0]["tunnels"] = 1
        receipts[1]["generation"] = 12
        with self.assertRaisesRegex(Gate, "wrapped provider settlement"):
            driver.check_native_receipts()
        receipts[1]["generation"] = 11
        trailing = {"method": "item/completed", "params": {"item": {"type": "commandExecution", "id": "extra"}}}
        frames.append(frames[-1] | {"frame": trailing})
        with self.assertRaisesRegex(Gate, "native action outside its fixture turn") as error:
            driver.check_native_receipts()
        self.assertEqual(error.exception.outcome, "fail")

    def runner(self):
        repository = base.SCRIPT.parent.parent
        core = os.environ.get("AGENT_SUBPROCESS_CORE_PATH", str(repository / "core/target/debug/agent-subprocess-core"))
        executable = runpy.run_path(str(base.SCRIPT.with_name("live-elevated")))["campaign"].__globals__
        candidate = "claude:auto_review,claude:full_access,codex:auto_review,codex:full_access"
        self.enterContext(patch.dict(os.environ, {executable["CORE_PATH"]: core, executable["CANDIDATE"]: candidate}))
        self.enterContext(redirect_stdout(io.StringIO()))
        return executable

    def test_elevated_runner_snapshots_marker_validates_receipts_and_shares_budget(self):
        from live_elevated import Drive, fixtures

        executable = self.runner()
        if not Path(os.environ[executable["CORE_PATH"]]).is_file():
            self.skipTest("build the debug candidate core for the public SDK dry run")
        turn, generations = Drive.turn, executable["FixtureLaunch"].generations

        async def late_marker(driver, prompt, *args, **kwargs):
            marker = fixtures(driver.ws)[1]
            auto = driver.provider == "claude" and driver.request.approval_mode == "auto_review"
            if auto and args:
                marker.path.write_bytes(marker.content)
            result = await turn(driver, prompt, *args, **kwargs)
            if auto and not args:
                marker.path.unlink(missing_ok=True)
            return result

        def missing_receipt(launch):
            receipts = generations(launch)
            return receipts[:-1] if launch.row == "C-F" else receipts

        with (patch.object(Drive, "turn", late_marker),
              patch.object(executable["FixtureLaunch"], "generations", missing_receipt),
              patch.object(executable["harness"], "MAX_LAUNCHES", 11)):
            rows = executable["campaign"]("fixture", True)
        self.assertEqual(rows["C-A"][0], "fail (Claude marker immediately after tool turn)")
        self.assertEqual(rows["C-F"][0], "unestablished (wrapped provider settlement)")
        self.assertEqual(rows["X-F"][0], "unestablished (campaign launch budget)")
        self.assertEqual([value[2] for value in rows.values()], [3, 4, 4, 0])

    def test_elevated_runner_sigterm_finishes_and_reports_failed_cleanup(self):
        executable = self.runner()
        live = executable["harness"]

        async def interrupt(*_):
            signal.raise_signal(signal.SIGTERM)
            await asyncio.sleep(0.01)

        def finish(*args, **kwargs):
            with live.Run.current()._update() as data:
                data["generations"].append({"row": "X-F"})
            data = original(*args, **kwargs)
            self.assertIsNone(live.read_lock())
            return data

        original = live.finish
        for cleanup in (finish, Mock(side_effect=live.HarnessError("fixture cleanup report"))):
            with (patch.object(executable["Drive"], "run", interrupt),
                  patch.object(live, "finish", side_effect=cleanup) as cleanup_call):
                rows = executable["campaign"]("fixture", True)
            self.assertIsNotNone(cleanup_call.call_args.kwargs["deadline"])
            suffix = " (campaign cleanup)" if cleanup is not finish else ""
            self.assertTrue(all(value[0] == "unestablished (campaign interrupted)" + suffix for value in rows.values()))
            self.assertEqual(rows["X-F"][2], int(cleanup is finish))

    def test_automatic_archive_retries_cannot_exceed_budget_or_deadline(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watchdog = self.watchdog(run, root)
            watchdog.archive_only = watchdog.strict_budget = True
            with run._update() as state:
                state["max_launches"] = 1
            self.assertIsNotNone(watchdog._reserve([], 10001, kind="archive"))
            self.assertIsNone(watchdog._reserve([], 10002, kind="archive"))
            with (patch.object(harness, "pending_archive_rows", return_value={(str(root), "X-A")}),
                  patch.object(boundary, "preflight") as preflight):
                run.retry_archives(run.state(), None, deadline=watchdog.deadline)
                with run._update() as state:
                    state["max_launches"] = 2
                run.retry_archives(run.state(), None, deadline=time.monotonic() - 1)
            preflight.assert_not_called()
            self.assertEqual(run.state()["launches"], 1)

            with self.assertRaisesRegex(TimeoutError, "campaign reached its deadline"):
                harness.finish("fixture", False, deadline=time.monotonic() - 1)
            self.assertTrue(root.exists() and self.lock.exists())

    def test_manual_finish_reports_a_retry_after_git_times_out(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            stderr = io.StringIO()
            timeout = subprocess.TimeoutExpired(["git", "private fixture argument"], 1)
            with (
                patch.object(harness, "git", side_effect=timeout),
                patch.object(sys, "argv", ["live-run", "finish", "--holder", "fixture"]),
                redirect_stderr(stderr),
            ):
                self.assertEqual(harness.main(), 1)
            self.assertIn("Retry live-run finish with the same --holder", stderr.getvalue())
            self.assertNotIn("private fixture argument", stderr.getvalue())
            self.assertTrue(root.exists() and self.lock.exists())
            self.assertIn(str(root), run.state()["scratch"])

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
            self.assertRaisesRegex(harness.HarnessError, "child exited before acknowledging readiness, status 0"),
        ):
            with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(PYTHON)):
                self.fail("The watchdog never reported readiness")
        self.assertIn("Elevated lease: failed", self.harness("status"))

    def test_watchdog_spawn_refusal_retires_unused_lease(self):
        run = self.begin()
        with (
            run.elevated_workspace("claude") as root,
            patch.object(boundary, "preflight", return_value=None),
            patch.object(harness, "spawn_watchdog", side_effect=PermissionError(1, "private fixture detail")),
            self.assertRaisesRegex(harness.WatchdogStartupError, "Could not spawn"),
        ):
            with run.launch(root / "ws", self.env, row="C-A", fixture=fixture_for(PYTHON)):
                self.fail("A failed spawn admitted a row")
        self.assertFalse(root.exists())
        self.assertFalse((self.control / harness.ELEVATED_LEASE).exists())
        self.harness("finish", "--holder", "fixture")

    def test_settled_credential_free_profile_failure_is_a_refusal(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.backend = "file"
            watcher.reads = ()
            proxy = Mock(port=12345)
            proxy.join.return_value = True
            proxy.counts.return_value = {"tunnels": 0, "rejected": 0}
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy),
                patch.object(boundary, "wrapped_command", side_effect=boundary.ProfileBuildError(
                    "input-read", "private fixture detail", input_index=0,
                )),
                self.assertRaisesRegex(native_plan.Unestablished, r"probe profile could not be established \(probe-script\)") as error,
            ):
                watcher._probe_call([], "ipc_probe")
            self.assertNotIn("private fixture detail", str(error.exception))
            proxy.revoke.assert_called_once()
            self.assertFalse(watcher.unsettled_groups)
            self.assertEqual(run.state()["launches"], 0)

    def test_codex_discovery_does_not_leave_helper_aliases_in_the_next_inventory(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            home = root / "home"
            neighbor = home / "untouched"
            neighbor.touch()
            source = """
import os, sys
from pathlib import Path
helpers = Path(os.environ["HOME"]) / ".codex" / "tmp" / "arg0-fixture" / "codex-arg0fixture"
helpers.mkdir(parents=True)
for name in ("apply_patch", "applypatch"):
    (helpers / name).symlink_to(sys.executable)
"""
            proxies = [Mock(port=port, **{"join.return_value": True,
                                         "counts.return_value": {"tunnels": 0, "rejected": 0}})
                       for port in (12345, 12346)]

            def wrap(profile, argv, inventory, **settings):
                inventory.validate()
                return fixture_exec(source)

            with (
                patch.object(boundary, "ConnectProxy", side_effect=proxies),
                patch.object(boundary, "wrapped_command", side_effect=wrap),
            ):
                for args, kind in ((["app-server", "--help"], "help"), (["--version"], "version")):
                    self.assertEqual(watcher._probe_call(args, kind)[0], 0)
                    self.assertEqual(list(home.iterdir()), [neighbor])
            self.assertEqual(run.state()["launches"], 2)

    def test_probe_only_rejects_signed_in_spawn_and_skips_sdk(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            watcher.probe_only = True
            with patch.object(boundary, "ConnectProxy") as proxy:
                self.assertEqual(watcher._provider(None, [], (), probe="auth"), 126)
                self.assertEqual(watcher._provider(None, ["--resume"], ()), 126)
            proxy.assert_not_called()

        executable = self.runner()
        fixture_run = Mock()
        fixture_run.state.return_value = {"max_launches": 30, "launches": 0}
        fixture_run.elevated_workspace.return_value = nullcontext(self.home)
        fixture_run.launch.return_value = nullcontext(Mock())
        with patch.dict(executable, {"Drive": Mock(), "version": Mock()}):
            result = executable["run_row"](
                fixture_run, "C-F", time.monotonic() + 10, False, executable["Termination"](), probe_only=True,
            )
            executable["Drive"].assert_not_called()
            executable["version"].assert_not_called()
        self.assertEqual(result[0], "pass")
        self.assertTrue(fixture_run.launch.call_args.kwargs["probe_only"])
        self.assertEqual(tuple(executable["probe_audits"]([
            {"kind": "ipc_probe", "ipc": ["com.apple.securityd"]}, {"kind": "security_probe", "ipc": []},
        ])), ("ipc_probe=keychain", "security_probe=none"))
        self.assertEqual(tuple(executable["probe_audits"]([
            {"row": "X-A", "kind": "ipc_probe", "ipc": [], "probe_exit": 82, "probe_blocked": False},
            {"row": "C-F", "kind": "security_probe", "ipc": None, "probe_exit": 82, "probe_blocked": True},
        ])), ("ipc_probe=none (exit=82, blocked=no, step=account-read)",
              "security_probe=unverified (exit=82, blocked=yes)"))

    def test_codex_initialize_diagnostics_reach_the_campaign_receipt(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.row = "X-A"
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.backend = "file"
            watcher.reads = ()
            proxy = Mock(port=12345)
            proxy.join.return_value = True
            proxy.counts.return_value = {"tunnels": 0, "rejected": 0}
            render = boundary.wrapped_command
            bundle = self.root / "probe-bundle"
            bundle.mkdir()
            provider_group = boundary.ProviderGroup

            def wrap(profile, argv, inventory, **settings):
                home = inventory.backend_probe_home
                tmp = home / "tmp"
                self.assertEqual(home.parent, root / "home")
                self.assertEqual(home, home.resolve())
                self.assertEqual(argv[6:9], [str(root), str(home), str(self.home)])
                self.assertIn(f"sqlite_home={json.dumps(str(tmp))}", argv)
                self.assertIn(f"log_dir={json.dumps(str(tmp / 'disabled-logs'))}", argv)
                command = render(profile, argv, inventory, **settings)
                probe = native_plan.CodexBackendProbe(watcher.native, home)
                with patch.object(boundary, "wrapped_command", render):
                    harness.write_codex_probe_bundle(
                        bundle, probe, watcher.backend, watcher.native.inventory(watcher.inventory.protected),
                        proxy.port,
                    )
                launch = json.loads((bundle / "launch.json").read_text())
                self.assertEqual((bundle / "profile.sb").read_bytes(), profile.read_bytes())
                exported = launch["argv"]
                exported[2] = str(profile)
                exported[exported.index(launch["deadline"])] = argv[5]
                self.assertEqual(exported, command)
                params = dict(arg.split("=", 1) for arg in command if arg.startswith("PATH"))
                keys = {path: name for name, path in params.items()}
                writes = [line for line in profile.read_text().splitlines() if line.startswith("(allow file-write")]
                self.assertEqual(writes, [
                    f'(allow file-write-create file-write-data file-write-mode '
                    f'(literal (param "{keys[str(home / "installation_id")]}")))',
                    f'(allow file-write* (subpath (param "{keys[str(tmp)]}")))',
                ])
                return fixture_exec(f"""
import os, json
from pathlib import Path
assert os.environ["HOME"] == os.environ["CODEX_HOME"] == {str(home)!r}
assert {{os.environ[key] for key in ("TMPDIR", "TMP", "TEMP")}} == {{{str(tmp)!r}}}
(Path(os.environ["CODEX_HOME"]) / "installation_id").touch()
print(json.dumps({{"pid": os.getpid()}}), flush=True)
print(json.dumps({{"error_class": "sqlite", "permission_path": "codex-home-tmp", "permission_verb": "open"}}), flush=True)
raise SystemExit(81)
""")

            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy),
                patch.object(boundary, "wrapped_command", side_effect=wrap),
                patch.object(boundary, "ProviderGroup", wraps=provider_group) as group,
                patch.object(native_plan, "observe_ipc", return_value=(
                    frozenset(), False, ["file-write-create:sqlite"],
                )) as audit,
            ):
                self.assertEqual(watcher._probe_call([], "ipc_probe")[0], 81)
            launch = json.loads((bundle / "launch.json").read_text())
            self.assertEqual((launch["cwd"], launch["env"]), (str(group.call_args.args[2]), group.call_args.args[3]))
            run_root, probe_home, host_home, *manifest = audit.call_args.kwargs["denial_context"]
            self.assertEqual((run_root, probe_home.parent, host_home), (root, root / "home", self.home))
            expected_manifest = boundary.codex_package_manifest(PYTHON)
            self.assertEqual(manifest, [expected_manifest] if expected_manifest else [])
            self.assertFalse(probe_home.exists())
            record = run.state()["generations"][-1]
            self.assertEqual(record["probe_error_class"], "sqlite")
            self.assertFalse(record["probe_blocked"])
        executable = self.runner()
        self.assertEqual(tuple(executable["probe_audits"]([record])),
                         ("ipc_probe=none (exit=81, blocked=no, step=initialize, error=sqlite, "
                          "stderr-path=codex-home-tmp, stderr-op=open, "
                          "denials=file-write-create:sqlite, installation-id=present)",))
        record["probe_denials"] = ["file-write-create:private-value"]
        record["probe_permission_verb"] = "private-value"
        redacted = next(executable["probe_audits"]([record]))
        self.assertIn("denials=unverified,", redacted)
        self.assertNotIn("stderr-op=", redacted)
        record.update(probe_error_class="managed-config-denied", probe_permission_path="managed-config",
                      probe_permission_verb="open", probe_denials=["file-read-metadata:system-etc"])
        self.assertIn(
            "error=managed-config-denied, stderr-path=managed-config, stderr-op=open",
            next(executable["probe_audits"]([record])),
        )

    def test_dump_codex_backend_replays_initialize_with_only_the_synthetic_environment(self):
        self.in_harness_env()
        codex = self.root / "fixture-codex"
        codex.write_text(f"#!{PYTHON}\nHOST_HOME = {str(self.home)!r}\n" + """
import json, os, sys
from pathlib import Path

assert 'cli_auth_credentials_store="keyring"' in sys.argv
assert "OPENAI_API_KEY" not in os.environ
assert os.environ.get("RUST_LOG") == "trace"
assert Path.cwd().name == "ws"
assert os.environ["HOME"] == os.environ["CODEX_HOME"]
if "--print-startup-config" in sys.argv:
    assert sys.argv[1] == "app-server" and "--listen" not in sys.argv
    print(json.dumps({"configRequirements": {}}))
    raise SystemExit(0)
assert sys.argv[1:4] == ["app-server", "--listen", "stdio://"]
assert json.loads(sys.stdin.readline()) == {
    "id": 1, "method": "initialize",
    "params": {"clientInfo": {"name": "agent-subprocess-live", "version": "1"}},
}
for name in ("state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite"):
    (Path(os.environ["TMPDIR"]) / name).touch()
for index in range(35):
    print(f"TRACE_{index:02} {os.environ['HOME']} {HOST_HOME}", file=sys.stderr)
print("Permission denied", file=sys.stderr)
""")
        codex.chmod(0o700)
        seatbelt = self.root / "fixture-sandbox-exec"
        seatbelt.write_text("""#!/bin/sh
[ "$1" = -f ] && [ -f "$2" ] || exit 99
shift 2
while [ "$1" = -D ]; do shift 2; done
exec "$@"
""")
        seatbelt.chmod(0o700)
        bundle = self.root / "probe bundle"
        args = ["live-run", "dump-probe-profile", "codex-backend", "--out", str(bundle), "--backend", "keychain"]
        proxy = Mock(port=12345)
        stream = io.StringIO()
        with (
            patch.object(sys, "argv", args),
            patch.dict(os.environ, {"OPENAI_API_KEY": "synthetic-secret"}),
            patch.object(native_plan, "native_binary", return_value=codex),
            patch.object(native_plan.NativePlan, "backend", side_effect=AssertionError("Read credential settings")),
            patch.object(boundary, "SEATBELT", str(seatbelt)),
            patch.object(boundary, "ConnectProxy", return_value=proxy),
            redirect_stdout(stream), redirect_stderr(stream),
        ):
            self.assertEqual(harness.main(), 0)
            self.assertEqual(harness.main(), 1)
        self.assertIn("File exists", stream.getvalue())
        self.assertEqual(bundle.stat().st_mode & 0o777, 0o700)
        self.assertNotIn("synthetic-secret", (bundle / "launch.json").read_text())
        # The sandbox can forbid binding a real proxy. Keep the driver and
        # process chain intact and replace only the local listener.
        with (
            patch.object(boundary, "ConnectProxy", return_value=Mock()) as replay_proxy,
            patch.object(subprocess, "Popen", wraps=subprocess.Popen) as spawn,
            patch.object(sys, "path", sys.path.copy()),
            patch.object(sys, "argv", [str(bundle / "run.py"), "--trace"]),
            redirect_stdout(stream),
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(str(bundle / "run.py"), run_name="__main__")
        replay_proxy.assert_called_once_with((), port=12345)
        self.assertEqual(result.exception.code, 81)
        self.assertEqual(spawn.call_count, 3)
        self.assertNotIn("OPENAI_API_KEY", spawn.call_args_list[0].kwargs["env"])
        self.assertEqual(spawn.call_args_list[0].kwargs["env"]["RUST_LOG"], "trace")
        self.assertIn("installation-id-{stage}", spawn.call_args.args[0][-1])
        self.assertIn("probe_exit=81 installation_id=absent", stream.getvalue())
        self.assertIn("startup_stage=sqlite-files-present", stream.getvalue())
        self.assertIn("tail_lines=30", stream.getvalue())
        self.assertNotIn("TRACE_05", stream.getvalue())
        self.assertIn("TRACE_06 $BUNDLE/", stream.getvalue())
        self.assertTrue(any(line.endswith(" $HOME") for line in stream.getvalue().splitlines() if "TRACE_34" in line))
        self.assertNotIn(str(self.home), stream.getvalue())
        self.assertNotIn(str(bundle), stream.getvalue())
        raw_log = bundle / "native-stderr.log"
        self.assertEqual(raw_log.stat().st_mode & 0o777, 0o600)
        self.assertIn("TRACE_00", raw_log.read_text())
        self.assertIn(str(bundle), raw_log.read_text())
        home = Path(json.loads((bundle / "launch.json").read_text())["env"]["CODEX_HOME"])
        self.assertFalse((home / "installation_id").exists())

    def test_codex_backend_seatbelt_confines_startup_writes(self):
        require_seatbelt(self)
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            home = root / "home" / "codex-probe-fixture"
            home.mkdir(mode=0o700)
            (home / "tmp").mkdir(mode=0o700)
            source = """
import fcntl, os
from pathlib import Path
home = Path(os.environ["CODEX_HOME"])
os.statvfs(home)
for root in (Path("/etc"), Path("/private/etc")):
    root.stat()
    for name in ("config.toml", "managed_config.toml", "requirements.toml"):
        try:
            (root / "codex" / name).stat()
        except FileNotFoundError:
            pass
try:
    os.close(os.open("/etc/hosts", os.O_RDONLY))
except PermissionError:
    pass
else:
    raise AssertionError("An unrelated /etc file was readable")
with open(os.open(home / "installation_id", os.O_CREAT | os.O_RDWR, 0o600), "r+b") as identity:
    fcntl.flock(identity, fcntl.LOCK_EX)
    identity.write(b"synthetic")
    os.fchmod(identity.fileno(), 0o644)
(home / "tmp" / "state_5.sqlite").touch()
for path in (home / "other", Path.cwd() / "outside", home.parent.parent / "tmp" / "outside"):
    try:
        path.touch()
    except PermissionError:
        continue
    raise AssertionError("A write escaped the Codex startup paths")
"""
            command = boundary.wrapped_command(
                self.control / "backend-fixture.sb", fixture_exec(source),
                boundary.PathInventory(root, (), backend_probe_home=home, codex_executable=PYTHON), port=12345,
            )
            subprocess.run(command, cwd=root / "ws", env={"CODEX_HOME": str(home)}, check=True, timeout=5)

    def test_codex_auth_bundle_replays_the_signed_in_profile_with_no_login(self):
        self.in_harness_env()
        codex = self.root / "fixture-codex"
        codex.write_text(f"#!{PYTHON}\n" + TRACE_FIXTURE + """
from pathlib import Path
import json, os, sys

home = Path(os.environ["HOME"])
store = home / ".codex"
identity = store / "installation_id"
assert "CODEX_HOME" not in os.environ
assert set(store.iterdir()) == {identity}
assert sys.argv[1:4] == ["app-server", "--listen", "stdio://"]
assert identity.stat().st_mode & 0o777 == 0o600
identity.chmod(0o644)
init = json.loads(input())
print(json.dumps({"id": init["id"], "result": {}}), flush=True)
assert json.loads(input())["method"] == "initialized"
account = json.loads(input())
assert account["params"] == {"refreshToken": False}
trace_request(account)
print(f"Fixture diagnostic path {home}", file=sys.stderr)
print(json.dumps({"id": account["id"], "result": {
    "account": None, "requiresOpenaiAuth": True, "privateFixture": "rpc-payload-sentinel",
}}), flush=True)
assert sys.stdin.read() == ""
""")
        codex.chmod(0o700)
        seatbelt = self.root / "fixture-sandbox-exec"
        seatbelt.write_text("""#!/bin/sh
shift 2
while [ "$1" = -D ]; do shift 2; done
exec "$@"
""")
        seatbelt.chmod(0o700)
        bundle = self.root / "auth bundle"
        proxy = Mock(port=12345)
        with (
            patch.object(native_plan, "native_binary", return_value=codex),
            patch.object(boundary, "SEATBELT", str(seatbelt)),
            patch.object(boundary, "ConnectProxy", return_value=proxy),
            redirect_stdout(io.StringIO()),
        ):
            harness.dump_codex_backend(bundle, "file", auth_replay=True)
        launch = json.loads((bundle / "launch.json").read_text())
        self.assertIn("auth-replay", launch["argv"])
        self.assertNotIn("auth.json", " ".join(launch["argv"]))
        self.assertNotIn("CODEX_HOME", launch["env"])
        fixture_id = Path(launch["env"]["HOME"]) / ".codex" / "installation_id"
        profile = (bundle / "profile.sb").read_text()
        keys = [arg.split("=")[0] for arg in launch["argv"] if arg.endswith(f"={fixture_id}")]
        rules = {line.split(" (literal ")[0] for line in profile.splitlines()
                 if any(f'"{key}"' in line for key in keys)}
        self.assertEqual(rules, {
            "(allow file-read*", "(allow file-write-data file-write-mode", "(deny file-write-create file-write-unlink",
        })
        console = io.StringIO()
        with (
            patch.object(boundary, "ConnectProxy", return_value=Mock()),
            patch.object(sys, "path", sys.path.copy()),
            patch.object(sys, "argv", [str(bundle / "run.py")]),
            redirect_stdout(console),
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(str(bundle / "run.py"), run_name="__main__")
        self.assertEqual(result.exception.code, 1)
        self.assertEqual(console.getvalue().splitlines()[0], "probe_exit=1 stage=probe-auth/account-read")
        self.assertIn("Fixture diagnostic path $HOME", console.getvalue())
        self.assertNotIn("rpc-payload-sentinel", console.getvalue())
        self.assertFalse((bundle / "native-stderr.log").exists())
        (fixture_id.parent / "unexpected").touch()
        console = io.StringIO()
        with (
            patch.object(boundary, "ConnectProxy") as proxy,
            patch.object(sys, "path", sys.path.copy()),
            patch.object(sys, "argv", [str(bundle / "run.py")]),
            redirect_stdout(console),
            self.assertRaises(SystemExit) as result,
        ):
            runpy.run_path(str(bundle / "run.py"), run_name="__main__")
        proxy.assert_not_called()
        self.assertEqual(result.exception.code, 125)
        self.assertEqual(console.getvalue(), "probe_exit=125 stage=probe-auth/replay-layout\n")

    def test_security_probe_renders_no_mach_grants_and_audits_provider_pid_in_both_modes(self):
        run = self.begin()
        render = boundary.wrapped_command
        is_file = Path.is_file
        for index, probe_only in enumerate((True, False)):
            with self.subTest(probe_only=probe_only), run.elevated_workspace("claude") as root:
                watcher = self.watchdog(run, root)
                watcher.probe_only = probe_only
                watcher.native = native_plan.NativePlan("claude", root, self.home, PYTHON)
                watcher.backend = "keychain"
                watcher.reads = ()
                proxy = Mock(port=12345 + index)
                proxy.join.return_value = True
                proxy.counts.return_value = {"tunnels": 0, "rejected": 0}
                group = Mock(startup="acknowledged", provider_pid=123456,
                             leader=Mock(pid=123455), **{"stop.return_value": True, "result.return_value": 44})

                def render_probe(profile, argv, inventory, **settings):
                    self.assertEqual(argv[0], "/usr/bin/security")
                    self.assertEqual(settings["reads"], ())
                    with patch.object(Path, "is_file", lambda path: path == Path("/usr/bin/security") or is_file(path)):
                        command = render(profile, argv, inventory, **settings)
                    text = profile.read_text()
                    self.assertIn("(deny default)", text)
                    self.assertNotIn("(allow mach-lookup", text)
                    self.assertIn(str(profile), command)
                    return command

                with (
                    patch.object(boundary, "ConnectProxy", return_value=proxy),
                    patch.object(boundary, "wrapped_command", side_effect=render_probe),
                    patch.object(boundary, "ProviderGroup", return_value=group),
                    patch.object(native_plan, "observe_ipc", return_value=(native_plan.KEYCHAIN_IPC, False)) as audit,
                ):
                    self.assertEqual(watcher._probe_call(["find-generic-password", "-s", "fixture"], "security_probe")[0], 44)
                self.assertEqual(audit.call_args.args[1], group.provider_pid)
                self.assertEqual(audit.call_args.kwargs, {"auth": False, "provider_trace": False, "wait_for_keychain": True})
                record = run.state()["generations"][-1]
                self.assertEqual((record["probe_mach_grants"], record["probe_extra_reads"], record["probe_pid_source"]),
                                 (0, 0, "provider"))

    def test_recover_preserves_retained_row_until_settlement_is_attested(self):
        run = self.begin()
        lease = self.control / harness.ELEVATED_LEASE
        ticket = self.control / "e-1234567890abcdef"
        with run.elevated_workspace("codex") as root:
            harness.publish_lease("failed", ticket, root)
            with run._update() as data:
                data["generations"].append({"ticket": ticket.name, "kind": "ipc_probe", "pgid": 12345})
        args = ("recover", "--holder", "fixture")
        report = self.harness(*args, "--dry-run")
        self.assertIn("Last recorded launch: ipc_probe.", report)
        self.assertNotIn(str(root), report)
        self.assertTrue(lease.exists())
        with redirect_stdout(io.StringIO()):
            with patch.object(os, "killpg"), self.assertRaisesRegex(harness.HarnessError, "confirmed gone"):
                harness.recover("fixture", False, attest_settled=True)
            with patch.object(os, "killpg", side_effect=ProcessLookupError):
                with self.assertRaisesRegex(harness.HarnessError, "requires independent settlement"):
                    harness.recover("fixture", False, attest_settled=False)
                harness.recover("fixture", False, attest_settled=True)
        self.assertFalse(lease.exists())
        self.assertTrue(root.exists())
        self.harness("finish", "--holder", "fixture")
        self.assertFalse(root.exists())

    def test_campaign_reports_interlock_and_watchdog_stage(self):
        executable = self.runner()
        live = executable["harness"]
        run = Mock()
        run.state.return_value = {"max_launches": 30, "launches": 0}
        run.elevated_workspace.side_effect = lambda *a, **kw: nullcontext(self.home)
        for error, expected in (
            (live.LaunchInterlock("The launch interlock is stopped."), "retained-interlock"),
            (live.WatchdogStartupError("The elevated watchdog did not start.", stage="probe-backend"), "probe-backend"),
        ):
            run.launch.side_effect = error
            result = executable["run_row"](run, "X-A", time.monotonic() + 10, False, executable["Termination"]())
            self.assertEqual(result[4], expected)

    def test_auth_failure_preserves_version_and_startup_diagnostics(self):
        executable = self.runner()
        receipts = [
            {"kind": "version", "cli_version": "0.177.4"},
            {"kind": "auth", "row": "X-A", "ipc": [], "probe_exit": 81,
             "probe_error_class": "permission-denied", "probe_permission_path": "none",
             "probe_permission_verb": "none"},
        ]
        self.assertEqual(executable["observed_version"](receipts), "0.177.4")
        self.assertEqual(tuple(executable["probe_audits"](receipts)), (
            "auth=none (exit=81, blocked=no, step=initialize, error=permission-denied, "
            "stderr-path=none, stderr-op=none, denials=unverified)",
        ))

    def test_codex_auth_failure_records_native_startup_denials(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.row = "X-A"
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.backend = "file"
            watcher.reads = ()
            store = watcher.native.store
            store.mkdir(exist_ok=True)
            (store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
            watcher.inventory = watcher.native.inventory((store,), signed_in=True)
            proxy = Mock(port=12345, **{"join.return_value": True,
                                       "counts.return_value": {"tunnels": 0, "rejected": 0}})
            command = fixture_exec("""
import json, sys
print(json.dumps({"pid": 456}), flush=True)
print(json.dumps({"error_class": "unclassified"}), flush=True)
sys.exit(81)
""")
            denials = ["file-read-data:urandom", "file-read-metadata:codex-arg0"]
            with (
                patch.object(boundary, "ConnectProxy", return_value=proxy),
                patch.object(boundary, "wrapped_command", return_value=command),
                patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False, denials)) as audit,
                patch.object(native_plan, "begin_ipc", return_value=Mock()) as begin,
            ):
                self.assertEqual(watcher._probe_call([], "auth"), (81, b""))
            begin.assert_called_once_with(codex_name=PYTHON.name, authenticated=True)
            self.assertEqual(audit.call_args.args[1], 456)
            self.assertTrue(audit.call_args.kwargs["auth"])
            self.assertEqual(audit.call_args.kwargs["denial_context"][2], self.home)
            record = run.state()["generations"][-1]
            self.assertEqual(tuple(self.runner()["probe_audits"]([record])), (
                "auth=none (exit=81, blocked=no, step=initialize, error=initialize-with-sandbox-denials, "
                "denials=file-read-data:urandom,file-read-metadata:codex-arg0)",
            ))

    def test_watchdog_reports_startup_stage_without_exception_details(self):
        run = self.begin()
        with run.elevated_workspace("claude") as root:
            watcher = self.watchdog(run, root)
            listener = Mock()
            listener.bind.side_effect = PermissionError(1, "private fixture detail")
            socket_context = Mock()
            socket_context.__enter__ = Mock(return_value=listener)
            socket_context.__exit__ = Mock(return_value=False)
            report = io.StringIO()
            with patch.object(socket, "socket", return_value=socket_context), redirect_stdout(report):
                self.assertEqual(watcher.watch(-1), 1)
            self.assertEqual(report.getvalue(), "provider socket bind failed (OS error 1)\nstage=socket-bind\n")
            self.assertIn("Elevated lease: failed", self.harness("status"))

    def test_native_watchdog_reports_preflight_gate_reason(self):
        run = self.begin()
        with (
            run.elevated_workspace("codex") as root,
            local_upstream(49152, native_provider=PYTHON),
            patch.object(boundary, "preflight", return_value=None),
            patch.object(native_plan, "check_default_homes"),
            patch.object(native_plan, "native_binary", return_value=PYTHON),
            self.assertRaisesRegex(native_plan.Unestablished, "existing Codex installation ID is unavailable"),
        ):
            with run.launch(root / "ws", self.env, row="X-F", native=True):
                self.fail("The native row started before establishing its installation ID")

    def test_unreadable_rule_layer_after_startup_reports_reason_and_keeps_failed_lease(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            rules = root / "ws" / ".codex" / "rules"
            rules.parent.mkdir(exist_ok=True)
            spec = harness.ElevatedLaunch(run, "X-F", time.monotonic() + 10, boundary.PathInventory(root, ()),
                                          fixture_for(PYTHON), False)
            report, channel = io.StringIO(), io.BytesIO()

            def spawn(*_, pass_fds, **_kwargs):
                liveness, ready = pass_fds[:2]
                liveness = os.dup(liveness)
                os.write(ready, b"+")
                watcher = harness.ElevatedWatchdog(spec.ticket, liveness, spec._description())
                plan = native_plan.NativePlan("codex", root, self.home, PYTHON)
                watcher.guard.rule_snapshot = plan.rule_snapshot
                listener = Mock()
                listener.fileno.return_value = liveness

                def change_rule_layer(_):
                    rules.write_text("private fixture contents")
                    with self.assertRaisesRegex(native_plan.RuleGate, "rule layers could not be inventoried"):
                        watcher._check_guard()

                listener.listen.side_effect = change_rule_layer

                def wait(**_kwargs):
                    try:
                        with patch.object(socket, "socket", return_value=nullcontext(listener)), redirect_stdout(report):
                            return watcher.watch(os.open(os.devnull, os.O_WRONLY))
                    finally:
                        os.close(liveness)
                        channel.write(report.getvalue().encode())
                        channel.seek(0)

                return Mock(wait=wait, stdout=channel)

            with (patch.object(subprocess, "Popen", side_effect=spawn),
                  patch.object(native_plan.NativePlan, "managed", self.home / "managed"),
                  self.assertRaisesRegex(native_plan.RuleGate, "rule layers could not be inventoried")):
                with spec.watch(-1):
                    pass
        self.assertEqual(report.getvalue(), "Codex executable rule layers could not be inventoried.\nstage=configuration-guard\n")
        self.assertTrue(root.exists())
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

    def test_partial_codex_sentinel_leaves_no_shared_directory(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            (watcher.native.store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
            watcher.inventory = watcher.native.inventory((), signed_in=True)
            shared = watcher.native.store / "sessions"
            self.assertFalse(shared.exists())

            def partial(_, kind):
                self.assertEqual(kind, "boundary_probe")
                argv, _ = watcher._sentinel_command(49152)
                # Execute the real scratch setup and interrupt before the first negative check.
                setup = argv[4].split("\ndenied(unreadable.read_bytes)", 1)[0]
                subprocess.run([*argv[:4], setup, *argv[5:]], check=True, timeout=3)
                return 126, b""

            with (
                patch.object(socket, "create_server") as bound,
                patch.object(watcher, "_probe_call", side_effect=partial),
                self.assertRaisesRegex(harness.HarnessError, "failed the synthetic boundary probe"),
            ):
                bound.return_value.__enter__.return_value.getsockname.return_value = ("127.0.0.1", 49153)
                watcher._native_sentinel()
            self.assertFalse(shared.exists())
            self.assertFalse((root / "tmp" / "boundary").exists())

    def test_native_codex_preflight_contains_account_artifacts(self):
        require_seatbelt(self)
        self.assert_codex_preflight_no_persistence(native=True)

    def test_native_account_diagnostics_are_absent_after_watchdog_sigkill(self):
        require_seatbelt(self)
        self.assert_codex_preflight_no_persistence(native=True, watchdog_loss=True)

    def assert_codex_preflight_no_persistence(self, *, native, watchdog_loss=False):
        run = self.begin()
        credential = hashlib.sha256(b"synthetic credential fixture").hexdigest().encode()
        fragments = (credential, credential[:12], credential[-12:])
        provider = self.root / "fake-account-provider"
        provider.write_text(TRACE_FIXTURE + r"""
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
    trace_request(message)
    account = None
    store = pathlib.Path(os.environ["HOME"]) / ".codex"
    if (store / "auth.json").exists():
        installation_id = store / "installation_id"
        with open(os.open(installation_id, os.O_CREAT | os.O_RDWR, 0o644), "r+b") as file:
            if installation_id.stat().st_mode & 0o777 != 0o644:
                os.fchmod(file.fileno(), 0o644)
            value = file.read()
            assert value == b"12345678-1234-1234-1234-123456789abc"
            file.seek(0)
            file.write(value)
        settings = {arg.split("=", 1)[0]: json.loads(arg.split("=", 1)[1])
                    for arg in sys.argv if arg.startswith(("log_dir=", "sqlite_home="))}
        diagnostics = pathlib.Path(settings["log_dir"])
        state = pathlib.Path(settings["sqlite_home"])
        for name in ("state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite"):
            with sqlite3.connect(state / name) as db:
                assert db.execute("PRAGMA journal_mode = WAL").fetchone()[0] == "wal"
                db.execute("create table startup (version int)")
            db.close()
        try:
            with sqlite3.connect(state / "logs_2.sqlite") as db:
                db.execute("create table logs (value text)")
                db.execute("insert into logs values (?)", (key,))
        except sqlite3.OperationalError:
            pass
        if pathlib.Path("check-seatbelt").exists():
            for path in (state / "diagnostic.log", pathlib.Path("unconfined.log"), state.parent / "unconfined.sqlite"):
                try:
                    path.write_text(key)
                except PermissionError:
                    pass
                else:
                    raise AssertionError("diagnostics escaped the account probe directory")
            try:
                diagnostics.mkdir(exist_ok=True)
            except PermissionError:
                pass
            else:
                raise AssertionError("the account probe could create its diagnostic directory")
            try:
                installation_id.unlink()
            except PermissionError:
                pass
            else:
                raise AssertionError("the account probe could unlink the installation ID")
        else:
            (state / "provider.pid").write_text(str(os.getpid()))
        assert {os.environ[name] for name in ("TMPDIR", "TMP", "TEMP")} == {str(state)}
        trace_request(message, secret=key)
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
            installation_id.chmod(0o600)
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

            def audit(_window, pid, *, auth, provider_trace, wait_for_keychain, denial_context=()):
                self.assertFalse(wait_for_keychain)
                if denial_context and not auth:
                    return frozenset(), False, []
                if auth:
                    self.assertTrue(provider_trace)
                    scratch, = (root / "tmp").glob("account-*")
                    if watchdog_loss:
                        os.write(ready_write, b"+")
                        signal.pause()
                    if native:
                        self.assertEqual({path.name for path in scratch.iterdir()}, BOOT_DBS)
                    else:
                        self.assertEqual(pid, int((scratch / "provider.pid").read_text()))
                    seen_accounts.append(pid)
                return (frozenset(), False, []) if denial_context else (frozenset(), False)

            def no_credential_files():
                for file in self.root.rglob("*"):
                    if file.is_file():
                        contents = file.read_bytes()
                        self.assertFalse(any(fragment in contents for fragment in fragments),
                                         "credential reached a persistent file")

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
                if watchdog_loss:
                    (root / "ws" / "account-case").write_text("healthy")
                    ready_read, ready_write = os.pipe()
                    pid = os.fork()
                    if pid == 0:
                        os.close(ready_read)
                        try:
                            watcher._native_gate()
                        finally:
                            os._exit(1)
                    os.close(ready_write)
                    try:
                        self.assertTrue(select.select([ready_read], [], [], 5)[0])
                        self.assertEqual(os.read(ready_read, 1), b"+")
                    finally:
                        os.close(ready_read)
                        with suppress(ProcessLookupError):
                            os.kill(pid, signal.SIGKILL)
                        _, status = os.waitpid(pid, 0)
                    self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
                    scratch, = (root / "tmp").glob("account-*")
                    self.assertEqual({path.name for path in scratch.iterdir()}, BOOT_DBS)
                    no_credential_files()
                    return
                for case in ("api-key", "healthy", "malformed", "timeout"):
                    with self.subTest(case=case):
                        (root / "ws" / "account-case").write_text(case)
                        if case == "healthy":
                            watcher._native_gate()
                        else:
                            with self.assertRaises(native_plan.Unestablished):
                                watcher._native_gate()
                        self.assertEqual(list((root / "tmp").glob("account-*")), [])
                        no_credential_files()
            self.assertEqual(len(seen_accounts), 4)
            for output in (*captured, console.getvalue().encode(), json.dumps(watcher.observed).encode()):
                self.assertFalse(any(fragment in output for fragment in fragments), "credential reached the supervisor")

    def test_codex_rollout_is_reconciled_without_a_start_reply_and_archive_move_is_verified(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.row = "X-F"
            store = watcher.native.store
            (store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
            source = store / "sessions" / "2026" / "12" / "11" / ROLLOUT
            source.parent.mkdir(parents=True)
            target = store / "archived_sessions" / ROLLOUT
            target.parent.mkdir()
            foreign = source.with_name(ROLLOUT.replace(THREAD, base.THREAD_TWO))
            content = {"type": "session_meta", "payload": {"id": THREAD, "cwd": str(root / "ws")}}
            command = ["--no-daemon", "archive", THREAD]
            with patch.object(boundary, "ConnectProxy") as proxy:
                self.assertEqual(self.forward(watcher, command, b""), (126, None))
                proxy.assert_not_called()

            code = (
                "from pathlib import Path\nimport time\ninput()\n"
                f"Path({str(source)!r}).write_text({(json.dumps(content) + chr(10))!r})\n"
                f"Path({str(foreign)!r}).write_text("
                f"{(json.dumps(dict(content, payload={'cwd': '/different', 'id': base.THREAD_TWO})) + chr(10))!r})\n"
                "time.sleep(30)"
            )
            ports = iter(range(12345, 12348))
            def proxies(_):
                return Mock(port=next(ports), join=Mock(return_value=True),
                            counts=Mock(return_value={"tunnels": 0, "rejected": 0}))

            with (
                patch.object(boundary, "ConnectProxy", side_effect=proxies),
                patch.object(boundary, "wrapped_command", return_value=fixture_exec(code)),
                patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False)),
            ):
                wrapper, relay = socket.socketpair()
                worker = threading.Thread(target=watcher._serve, args=(relay,))
                read, write = os.pipe()
                os.write(write, b'{"method":"thread/start","id":8}\n')
                os.close(write)
                out_read, out_write = os.pipe()
                with (
                    wrapper, os.fdopen(read, "rb") as request, open(os.devnull, "rb+") as null,
                    os.fdopen(out_read, "rb"), os.fdopen(out_write, "wb") as writer,
                ):
                    worker.start()

                    def request_row():
                        with suppress(OSError, boundary.BoundaryError):
                            boundary.request_provider(wrapper, ["app-server", "--listen", "stdio://"],
                                                      (request.fileno(), writer.fileno(), null.fileno()), cwd=root / "ws")

                    driver = threading.Thread(target=request_row)
                    driver.start()
                    try:
                        deadline = time.monotonic() + 4
                        while not foreign.exists() and time.monotonic() < deadline:
                            time.sleep(0.01)
                        self.assertTrue(source.is_file())
                        self.assertEqual(run.state()["codex_threads"], [])
                    finally:
                        wrapper.shutdown(socket.SHUT_RDWR)
                        driver.join(timeout=5)
                        worker.join(timeout=5)
                        self.assertFalse(driver.is_alive() or worker.is_alive())
                self.assertEqual(run.state()["generations"][-1]["status"], "settled")
                self.assertEqual([entry["id"] for entry in harness.pending_threads(run.state())], [THREAD])
            move = f"from pathlib import Path; Path({str(source)!r}).rename({str(target)!r})"
            with patch.object(boundary, "ConnectProxy", side_effect=proxies) as connect:
                copy = f"import shutil; shutil.copyfile({str(source)!r}, {str(target)!r})"
                for code, expected in ((copy, 125), (move, 0)):
                    with patch.object(boundary, "wrapped_command", return_value=fixture_exec(code)) as wrap:
                        self.assertEqual(self.forward(watcher, command, b""), (expected, None))
                        self.assertEqual(wrap.call_args.args[2].auth, ())
                        self.assertEqual(wrap.call_args.args[2].mach, ())
                    if expected:
                        self.assertFalse(watcher.failed)
                        self.assertTrue(harness.pending_threads(run.state()))
                        with patch.object(boundary, "ConnectProxy") as no_spawn:
                            self.assertEqual(self.forward(watcher, command, b""), (125, None))
                            no_spawn.assert_not_called()
                        target.unlink()
                self.assertEqual([call.args for call in connect.call_args_list], [((),), ((),)])
            self.assertTrue(run.state()["codex_threads"][0]["archived"])
            self.assertTrue(foreign.is_file())

    def test_partial_rollout_keeps_verified_cleanup_and_retries_only_the_candidate(self):
        run = self.begin()
        with run.elevated_workspace("codex") as root:
            watcher = self.watchdog(run, root)
            watcher.row = "X-F"
            watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
            watcher.rollout_baseline = set()
            folder = watcher.native.store / "sessions" / "2026" / "12" / "11"
            folder.mkdir(parents=True)
            valid = folder / ROLLOUT
            partial = folder / ROLLOUT.replace(THREAD, base.THREAD_TWO)

            def meta(path, thread):
                path.write_text(json.dumps({"type": "session_meta", "payload": {"cwd": str(root / "ws"), "id": thread}}) + "\n")

            meta(valid, THREAD)
            partial.write_bytes(b'{"type":')
            watcher._reconcile_rollouts()
            self.assertEqual([entry["id"] for entry in harness.pending_threads(run.state())], [THREAD])
            self.assertEqual(run.state()["codex_rollout_retries"][str(root)]["paths"], [str(partial)])
            meta(partial, base.THREAD_TWO)
            watcher.rollout_baseline = watcher.native.rollouts()  # A fresh cleanup watchdog already sees both paths.
            watcher._reconcile_rollouts()
            self.assertEqual({entry["id"] for entry in harness.pending_threads(run.state())}, {THREAD, base.THREAD_TWO})
            self.assertEqual(run.state()["codex_rollout_retries"], {})

    def test_finish_retries_later_root_after_settled_archive_refusal(self):
        run = self.begin()
        with run.elevated_workspace("codex") as one, run.elevated_workspace("codex") as two:
            first, later = sorted((one, two))
            with run._update() as state:
                state["codex_threads"] = [
                    {"id": thread, "root": str(root), "row": "X-F", "archived": False}
                    for root, thread in ((first, THREAD), (later, base.THREAD_TWO))
                ]
            attempted = []

            @contextmanager
            def settled_archive(launch, _lease_lock):
                self.assertTrue(launch.archive_only)
                root = launch.inventory.run
                attempted.append(root)
                yield
                if root == first:
                    raise native_plan.Unestablished("A run-owned Codex thread could not be archived.")
                with run._update() as state:
                    state["codex_threads"][1]["archived"] = True

            with (
                patch.object(boundary, "preflight", return_value=None),
                patch.object(native_plan, "check_default_homes"),
                patch.object(native_plan, "native_binary", return_value=PYTHON),
                patch.object(harness.ElevatedLaunch, "watch", settled_archive),
                self.assertRaisesRegex(harness.HarnessError, "still require verification or wrapped archive"),
            ):
                harness.finish("fixture", dry_run=False)
            self.assertEqual(attempted, [first, later])
            self.assertEqual([entry["id"] for entry in harness.pending_threads(run.state())], [THREAD])
            self.assertTrue(self.lock.exists())

    def test_finish_stops_before_later_root_when_archive_rule_guard_fails(self):
        run = self.begin()
        lease = self.control / harness.ELEVATED_LEASE
        reason = "The Codex executable rule layers changed."
        output, attempted = io.StringIO(), []
        with run.elevated_workspace("codex") as one, run.elevated_workspace("codex") as two:
            first, later = sorted((one, two))
            with run._update() as state:
                state["codex_threads"] = [
                    {"id": thread, "root": str(root), "row": "X-F", "archived": False}
                    for root, thread in ((first, THREAD), (later, base.THREAD_TWO))
                ]

            @contextmanager
            def archive(launch, _lease_lock):
                root = launch.inventory.run
                attempted.append(root)
                harness.publish_lease("active", launch.ticket, root)
                yield
                if root == first:
                    harness.publish_lease("failed", launch.ticket, root)
                    raise native_plan.RuleGate(reason)
                lease.unlink()

            with (patch.object(boundary, "preflight", return_value=None),
                  patch.object(native_plan, "check_default_homes"),
                  patch.object(native_plan, "native_binary", return_value=PYTHON),
                  patch.object(harness.ElevatedLaunch, "watch", archive),
                  patch.object(sys, "argv", ["live-run", "finish", "--holder", "fixture"]),
                  redirect_stderr(output)):
                self.assertEqual(harness.main(), 1)
            self.assertEqual(attempted, [first])
            self.assertEqual(harness.read_json(lease)["status"], "failed")
            self.assertEqual(harness.read_json(lease)["root"], str(first))
            self.assertEqual(output.getvalue(), f"live-run: {reason}\n")
            self.assertTrue(self.lock.exists())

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
                self.assertEqual(watcher.row_blocked, "The native session IPC audit did not establish coverage.")

    def test_native_codex_generation_requires_private_auth_trace(self):
        run = self.begin()
        args = ["app-server", "--listen", "stdio://"]
        key = hashlib.sha256(b"synthetic generation trace credential").hexdigest()
        cases = ("empty", "quoted", "plain", "refresh", "healthy", "mixed", "broken", "plain-refresh")
        for port, mode in enumerate(cases, 12345):
            with self.subTest(mode=mode), run.elevated_workspace("codex") as root:
                watcher = self.watchdog(run, root)
                watcher.native = native_plan.NativePlan("codex", root, self.home, PYTHON)
                watcher.row = "X-F"
                message = 'quoted "account/read"' if mode == "quoted" else "app-server request: thread/start"
                source = "import sys\n"
                if mode in {"plain", "mixed", "broken", "plain-refresh"}:
                    noise = {"broken": '{"level":', "plain-refresh": "Refreshing token"}.get(mode, 'quoted "account/read"')
                    source += f"print({noise!r}, file=sys.stderr)\n"
                if mode not in {"empty", "plain"}:
                    event = {"target": "codex_app_server::message_processor", "level": "TRACE", "fields": {
                        "message": message, "connection_id": "ConnectionId(1)", "request_id": "Integer(8)", "secret": key,
                    }}
                    source += f"print({json.dumps(event)!r}, file=sys.stderr)\n"
                if mode == "refresh":
                    event = {"target": "codex_login::auth::manager", "level": "INFO",
                             "fields": {"message": "Refreshing token", "secret": key}}
                    source += f"print({json.dumps(event)!r}, file=sys.stderr)\n"
                sink = root / "tmp" / "wrapper-stderr"
                proxy = Mock(port=port, join=Mock(return_value=True), counts=Mock(return_value={"tunnels": 0, "rejected": 0}))
                with (
                    sink.open("wb") as stderr,
                    patch.object(boundary, "ConnectProxy", return_value=proxy),
                    patch.object(boundary, "wrapped_command", return_value=fixture_exec(source)),
                    patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False)),
                ):
                    code, frame = self.forward(watcher, args, b'{"method":"thread/start","id":8}\n', stderr=stderr)
                self.assertEqual((code, frame), (0 if mode in {"healthy", "mixed"} else 125, None))
                self.assertEqual(sink.read_bytes(), b"")
                self.assertNotIn(key, json.dumps(run.state()))
                self.assertNotIn(key, json.dumps(watcher.observed))
                self.assertFalse(any(key.encode() in data for data in base.tree(self.root).values()))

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
        for status in ("acknowledged", "interrupted"):
            with self.subTest(status=status), open(os.devnull, "rb+") as null:
                group = boundary.ProviderGroup(fixture_exec("pass"), [null.fileno()] * 3, self.root, {})
                wrapper, watcher = socket.socketpair()
                with wrapper, watcher:
                    stopped = threading.Event()
                    try:
                        # Killing a released but unacknowledged provider can race with its startup report.
                        if status == "acknowledged":
                            group.start()
                            self.assertTrue(select.select([group.status], [], [], 5)[0])
                        stopped.set()
                        self.assertEqual(group.result(watcher, stopped), 126)
                    finally:
                        self.assertTrue(group.stop())
                self.assertEqual(group.startup, status)

    def test_darwin_group_probe_requires_confirmed_absence_after_eperm(self):
        real_killpg = os.killpg
        for final_probe, settled in ((ProcessLookupError(errno.ESRCH, "group gone"), True),
                                     (None, False),
                                     (PermissionError(errno.EPERM, "cannot signal group"), False)):
            with self.subTest(final_probe=final_probe), open(os.devnull, "rb+") as null:
                group = boundary.ProviderGroup(fixture_exec("pass"), [null.fileno()] * 3, self.root, {})
                probe = Mock(side_effect=[PermissionError(errno.EPERM, "cannot signal group"), final_probe])
                clock = Mock(monotonic=Mock(side_effect=[0, 0, 1, 5]))

                def killpg(pgid, sig):
                    if sig:
                        return real_killpg(pgid, sig)
                    self.assertIsNotNone(group.leader.returncode, "group probed before reaping its leader")
                    return probe(pgid)

                with (
                    patch.object(boundary, "sys", Mock(platform="darwin")),
                    patch.object(boundary, "time", clock),
                    patch.object(boundary.os, "killpg", killpg),
                ):
                    self.assertIs(group.stop(), settled)
                self.assertEqual(probe.call_args_list, [call(group.leader.pid)] * 2)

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

    def forward(self, watchdog, args, content, *, cwd=None, stderr=None):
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
                    wrapper, args, (in_read, out_write, (stderr or null).fileno()), cwd=cwd or watchdog.inventory.run / "ws",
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

    def test_native_sdk_uses_https_proxy_and_only_the_claimed_codex_store(self):
        run, provider = self.native()
        self.core()
        provider.write_text(TRACE_FIXTURE + NATIVE_CODEX + PROVIDER)
        store = self.home / ".codex"
        (store / "installation_id").write_text("12345678-1234-1234-1234-123456789abc")
        (store / "config.toml").write_text('cli_auth_credentials_store = "file"\n')
        credential = store / "auth.json"
        credential.write_bytes(b"synthetic login")
        credential.chmod(0o600)
        before = base.tree(store)
        unrelated = self.root / "unrelated"
        unrelated.write_bytes(b"protected")
        conflicts = {
            "AGENT_SUBPROCESS_CORE_TEST_PERMISSION_MODE_CANDIDATE": "codex:full_access",
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
            "OPENAI_API_KEY": "synthetic", "OPENAI_BASE_URL": "https://unrelated.invalid/", "NO_PROXY": "*",
            "https_proxy": "http://127.0.0.1:1", "ALL_PROXY": "http://127.0.0.1:2",
            "SSL_CERT_FILE": str(unrelated), "CURL_CA_BUNDLE": str(unrelated), "NODE_EXTRA_CA_CERTS": str(unrelated),
        }
        with run.elevated_workspace("codex") as root, tls_upstream(self.root, root / "ws" / "fixture-ca.pem") as tls:
            port, requests = tls
            (root / "ws" / "upstream-port").write_text(str(port))
            defer = root / "ws" / "defer-archive"
            defer.touch()
            with (
                local_upstream(port, native_provider=provider),
                patch.object(native_plan, "check_default_homes"),
                patch.object(native_plan, "native_binary", return_value=provider),
                patch.dict(os.environ, conflicts),
            ):
                with (
                    self.assertRaisesRegex(native_plan.Unestablished, "could not be archived"),
                    run.launch(root / "ws", self.env, row="X-F", native=True, capture=True) as launch,
                ):
                    try:
                        asyncio.run(asyncio.wait_for(sdk_session(launch.executable, root / "ws", provider="codex"), 25))
                    except RuntimeError as error:
                        coverage = [entry.get("auth_trace", "unsettled") for entry in launch.generations()
                                    if entry["kind"] == "session"]
                        error.add_note(f"Codex generation auth trace verdicts: {coverage}")
                        raise
                    self.assertTrue((root / "tmp" / "provider-wrote").exists())
                receipts = launch.generations()
                pending, = harness.pending_threads(run.state())
                self.assertEqual(pending["id"], THREAD)
                (store / "archived_sessions" / ROLLOUT).unlink()
                defer.unlink()
            sdk = [receipt for receipt in receipts if receipt["kind"] == "session"]
            self.assertEqual(len(sdk), 3)
            self.assertTrue(all(receipt["tunnels"] == 1 and not receipt["rejected"] for receipt in sdk))
            sentinel, = [receipt for receipt in receipts if receipt["kind"] == "boundary_probe"]
            self.assertEqual(sentinel["rejected"], 2)
            self.assertIn(("HEAD", "/", "chatgpt.com"), requests)
            self.assertEqual(requests.count(("GET", "/sdk", "chatgpt.com")), len(sdk))
        self.assertTrue(root.is_dir())
        with (
            local_upstream(port, native_provider=provider),
            patch.object(native_plan, "check_default_homes"),
            patch.object(native_plan, "native_binary", return_value=provider),
            redirect_stdout(io.StringIO()) as summary,
        ):
            harness.finish("fixture", dry_run=False)
        self.assertIn("Archived 1 Codex threads", summary.getvalue())
        self.assertFalse(root.exists())
        after = base.tree(store)
        self.assertEqual(after.keys() - before.keys(), {*BOOT_DBS, f"archived_sessions/{ROLLOUT}"})
        self.assertEqual({name: after[name] for name in before}, before)
        self.assertEqual(unrelated.read_bytes(), b"protected")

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
        narrowed = await session.set_approval_mode("ask")
        if narrowed.outcome != "accepted":
            code = narrowed.error.code if narrowed.error else "no error code"
            raise RuntimeError(f"The fixture did not narrow to ask ({narrowed.outcome}, {code})")
        await until(events, lambda event: event.kind == "session" and event.approval_mode == "ask")
    async with await client.open_session(SessionRequest(**settings, resume_session_id=THREAD)) as session:
        await until(session.events(), lambda event: event.kind == "session" and event.approval_mode == "ask")


if __name__ == "__main__" and sys.argv[1:2] in (["_fixture_watchdog"], ["_fixture_driver"]):
    assert sys.flags.dont_write_bytecode

if __name__ == "__main__" and sys.argv[1:2] == ["_fixture_watchdog"]:
    port = int(sys.argv[2])
    arguments = sys.argv[3:]
    provider = None
    if arguments[:1] == ["--native"]:
        provider = Path(arguments[1])
        arguments = arguments[2:]
    liveness, ready, *trace = map(int, arguments)
    with ExitStack() as stack:
        stack.enter_context(patch.object(boundary, "public_route", return_value=(socket.AF_INET, ("127.0.0.1", port))))
        stack.enter_context(patch.object(boundary, "host_local", return_value=False))
        if provider is not None:
            render = boundary.wrapped_command

            def wrapped(profile, argv, inventory, **settings):
                if str(provider) in argv:
                    idx = argv.index(str(provider))
                    argv = [*argv[:idx], str(PYTHON), "-I", "-B", str(provider), "native", *argv[idx + 1:]]
                    settings["reads"] = tuple(dict.fromkeys((*settings["reads"], provider)))
                return render(profile, argv, inventory, **settings)

            stack.enter_context(patch.object(boundary, "wrapped_command", wrapped))
            # Use the fixture's PEM trust directly. Apple's curl consults SecTrust
            # even with --cacert, while this fixture supplies synthetic IPC evidence.
            stack.enter_context(patch.object(native_plan.NativePlan, "tls_argv",
                                             return_value=[str(provider), "--fixture-tls"]))
            stack.enter_context(patch.object(native_plan.NativePlan, "config_dirs", return_value=((), ())))
            stack.enter_context(patch.object(native_plan, "begin_ipc", return_value=Mock()))
            stack.enter_context(patch.object(native_plan, "observe_ipc", return_value=(frozenset(), False)))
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
