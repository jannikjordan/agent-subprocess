"""Credential-free checks for the elevated live harness."""

import io
import os
import re
import select
import socket
import subprocess
import sys
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, redirect_stdout
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock, patch

import test_live_run as base

import _live_modes_fixture as fixture
import live_boundary as boundary
import live_evidence as evidence

harness = base.live_run


def require_seatbelt(test):
    reason = boundary.preflight()
    if reason:
        test.skipTest(reason)


def require_socket(test, address, family=socket.AF_INET):
    with socket.socket(family) as probe:
        try:
            probe.bind(address)
        except PermissionError:
            test.skipTest("local socket binds are blocked by the supervisor sandbox")
    if family == socket.AF_UNIX:
        Path(address).unlink()


@unittest.skipIf(os.name == "nt", "the live harness requires POSIX locks and processes")
class InterlockTest(unittest.TestCase):
    def setUp(self):
        self.root = base.scratch_root(self)
        self.run_dir = self.root / "run"
        self.run_dir.mkdir()
        self.home = self.root / "home"
        self.home.mkdir()
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.env = {
            "HOME": str(self.home), "TMPDIR": str(tmp), "TEMP": "", "TMP": "",
            "CLAUDE_CONFIG_DIR": "", "CODEX_HOME": "", "PATH": str(self.root),
        }
        self.enterContext(patch.dict(os.environ, self.env, clear=True))
        self.run = harness.Run.create(self.run_dir, "fixture", 4, 1)

    def test_preflight_failure_blocks_probe_and_signed_in_modes(self):
        with patch.object(boundary, "preflight", return_value="nested Seatbelt is blocked"):
            with patch.object(subprocess, "Popen") as spawn:
                for mode in ("full_access", "auto_review"):
                    with self.assertRaises(harness.HarnessError):
                        self.run.launch(self.run_dir, {}, mode=mode)
                with self.assertRaisesRegex(harness.HarnessError, "Seatbelt unavailable"):
                    self.run.elevated_probe(self.run_dir, {}, lambda *_: spawn())
                spawn.assert_not_called()
        self.assert_blocked()

    def assert_blocked(self):
        resumed = harness.Run(self.run_dir)
        with patch.object(subprocess, "Popen") as spawn:
            with self.assertRaisesRegex(harness.HarnessError, "interlock"):
                with resumed.launch(self.run_dir, {}) as launch:
                    launch.start(["fixture"], self.run_dir)
            spawn.assert_not_called()
        # A fresh interpreter checks the same latch before the status auth probes.
        result = subprocess.run(
            [sys.executable, str(base.SCRIPT), "status"], env=self.env, capture_output=True,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"interlock", result.stderr)
        self.assertNotIn(b"signed in", result.stdout)

    def test_guard_change_blocks_next_launch_and_restart(self):
        config = self.run_dir / "extra.json"

        def changed(_, inventory):
            self.assertIn(config, inventory.config)
            config.write_text("synthetic")
            return True

        with patch.object(boundary, "preflight", return_value=None):
            with self.assertRaisesRegex(harness.HarnessError, "guard"):
                self.run.elevated_probe(self.run_dir, {}, changed, extra_config=(config,))
        self.assertEqual(self.run.state()["config_changes"], 1)
        self.assert_blocked()

    def test_guard_read_failure_blocks_next_launch_and_restart(self):
        def unreadable(*_):
            (self.home / ".claude.json").mkdir()
            return True

        with patch.object(boundary, "preflight", return_value=None):
            with self.assertRaisesRegex(harness.HarnessError, "guard"):
                self.run.elevated_probe(self.run_dir, {}, unreadable)
        self.assert_blocked()

    def test_unsettled_lease_blocks_next_launch_and_restart(self):
        with patch.object(boundary, "preflight", return_value=None):
            with self.assertRaisesRegex(harness.HarnessError, "settle"):
                self.run.elevated_probe(self.run_dir, {}, lambda *_: False)
        self.assert_blocked()
        with (
            patch.object(harness, "held_lock"),
            patch.object(harness, "run_dir", return_value=self.run_dir),
            patch.object(harness, "archive_pending") as archive,
        ):
            with self.assertRaisesRegex(harness.HarnessError, "interlock"):
                harness.finish("fixture", False)
            archive.assert_not_called()

    def test_late_settlement_success_preserves_the_stop_flag(self):
        clock = time.time()

        def settle(deadline, _):
            nonlocal clock
            clock = deadline + 1
            return True

        with (
            patch.object(boundary, "preflight", return_value=None),
            patch.object(harness.time, "time", side_effect=lambda: clock),
        ):
            with self.assertRaisesRegex(harness.HarnessError, "settlement deadline"):
                self.run.elevated_probe(self.run_dir, {}, settle)
        self.assertEqual(self.run.state()["timeouts"], 1)
        self.assert_blocked()

    def test_guard_publication_serializes_next_spawn(self):
        self.assert_guard_blocks_concurrent(status=False)

    def test_guard_publication_serializes_status_auth_probes(self):
        self.assert_guard_blocks_concurrent(status=True)

    def test_delayed_supervisor_rechecks_before_provider_spawn(self):
        supervisor = harness.SUPERVISOR.replace(
            "\ntry:\n", '\nos.write(2, b"ready\\n")\nos.read(0, 1)\ntry:\n', 1,
        )
        with self.run.launch(self.run_dir, {}) as waiting:
            with self.run.launch(self.run_dir, {}):
                with patch.object(harness, "SUPERVISOR", supervisor):
                    provider = waiting.start(
                        [sys.executable, "-c", "print('unexpected provider')"], self.run_dir,
                    )
                self.assertTrue(select.select([provider.stderr], [], [], 5)[0])
                self.assertEqual(provider.stderr.readline(), b"ready\n")
                (self.home / ".claude.json").write_text("changed")
            provider.stdin.write(b"!")
            provider.stdin.flush()
            self.assertEqual(provider.wait(timeout=5), 126)
            self.assertEqual(provider.stdout.read(), b"")

    def assert_guard_blocks_concurrent(self, *, status):
        publishing, attempted, open_launch = (threading.Event() for _ in range(3))
        atomic, lock = harness.write_atomic, harness.file_lock

        def save(path, text):
            if path.name == harness.ELEVATED_LEASE:
                publishing.set()
                self.assertTrue(attempted.wait(5))
            atomic(path, text)

        @contextmanager
        def observed_lock(path, mode):
            if path.name == "spawn.lock" and publishing.is_set():
                attempted.set()
            with lock(path, mode):
                yield

        def next_launch():
            with self.run.launch(self.run_dir, {}) as launch:
                open_launch.set()
                self.assertTrue(publishing.wait(5))
                with self.assertRaisesRegex(harness.HarnessError, "interlock"):
                    launch.start(["fixture"], self.run_dir)

        def read_status():
            open_launch.set()
            self.assertTrue(publishing.wait(5))
            with redirect_stdout(io.StringIO()), self.assertRaisesRegex(harness.HarnessError, "interlock"):
                harness.status(False)

        with (
            ThreadPoolExecutor(max_workers=1) as pool,
            patch.object(harness, "write_atomic", save),
            patch.object(harness, "file_lock", observed_lock),
            patch.object(subprocess, "Popen", side_effect=lambda *a, **k: attempted.set()) as spawn,
        ):
            with self.run.launch(self.run_dir, {}):
                pending = pool.submit(read_status if status else next_launch)
                self.assertTrue(open_launch.wait(5))
                (self.home / ".claude.json").write_text("changed")
            pending.result(timeout=5)
            spawn.assert_not_called()

    def test_codex_scratch_reuses_only_the_marker_validated_git_root(self):
        self.enterContext(patch.dict(os.environ, {"PATH": os.defpath}))
        workspace = self.run.codex_workspace
        workspace.mkdir(parents=True)
        (workspace / ".git").mkdir()
        with self.assertRaises(harness.HarnessError):
            with self.run.elevated_workspace("codex"):
                self.fail("An unmarked workspace was accepted")
        (workspace / ".git").rmdir()
        harness.seed_workspace(workspace)
        (workspace / harness.MARKER).write_text(harness.MARKER_TEXT)
        with self.run.elevated_workspace("codex") as wrapped:
            self.assertEqual(wrapped.parent, workspace)
            self.assertTrue((wrapped / "ws").is_dir())
            self.assertTrue((wrapped / "outside").is_dir())
            probe = Mock(return_value=True)
            with patch.object(boundary, "preflight", return_value=None):
                self.run.elevated_probe(wrapped / "ws", {}, probe)
            self.assertEqual(probe.call_args.args[1].run, wrapped)
        self.assertFalse(wrapped.exists())
        self.assertTrue((workspace / ".git").exists())

    def lease_fixture(self, *, native=False, kill=False, gap=False, stubborn=False):
        if native:
            require_seatbelt(self)
        require_socket(self, ("127.0.0.1", 0))
        require_socket(self, str(self.root / "probe.sock"), socket.AF_UNIX)
        command = fixture.child("supervisor", self.root, int(native), int(gap), int(stubborn))
        proc = subprocess.Popen(command, env=self.env, stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

        def expect_stage(message):
            ready = select.select([proc.stdout], [], [], 12)[0]
            actual = proc.stdout.readline() if ready else None
            if actual != message:
                start = re.fullmatch(rb"provider-start (-?\d+|None) ?([^\n]*)\n", actual or b"")
                if start:
                    code = start[1].decode()
                    diag = boundary.seatbelt_error(65, start[2]) if code == "65" else ""
                    self.fail(f"provider startup exit {code} {diag}".rstrip())
                self.fail(f"fixture stage {message.decode().strip()} failed, supervisor exit {proc.poll()}")

        try:
            expect_stage(b"ready\n")
            if kill:
                proc.kill()
            proc.stdin.close()
            expect_stage(b"unsettled\n" if gap else b"settled\n")
            self.assertEqual(proc.wait(timeout=12), -9 if kill else int(gap))
            self.assertTrue((self.run_dir / "revoked").is_file())
            self.assertEqual((self.run_dir / "terminated").exists(), stubborn)
            self.assertFalse((self.run_dir / "late").exists())
            self.assertFalse((self.root / "broker.sock").exists())
            if kill or gap:
                self.assert_blocked()
            else:
                with self.run.launch(self.run_dir, {}):
                    pass
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()

    def test_fixture_auth_open_tunnel_and_detached_hook(self):
        self.lease_fixture()

    def test_tracker_gap_preserves_the_stop_flag_on_restart(self):
        self.lease_fixture(gap=True)

    def test_supervisor_sigkill_revokes_auth_and_tunnels_and_preserves_lease(self):
        self.lease_fixture(kill=True)

    def test_wrapped_fixture_auth_and_detached_hook(self):
        self.lease_fixture(native=True)

    def test_noncooperating_detached_hook_is_terminated(self):
        self.lease_fixture(stubborn=True)

    def test_broker_loss_refuses_retrieval(self):
        address = self.root / "broker.sock"
        require_socket(self, str(address), socket.AF_UNIX)
        broker = boundary.SyntheticBroker(address, b"synthetic\n")
        broker.own(type("Owned", (), {"pid": os.getpid()})())
        self.assertEqual(fixture.auth(address), b"synthetic\n")
        self.assertTrue(broker.close())
        with self.assertRaises(OSError):
            fixture.auth(address)

    def test_pipe_eof_revokes_both_controls_before_confirming_exit(self):
        read, write = os.pipe()
        os.close(write)
        control = Mock(close=Mock(return_value=True))
        with subprocess.Popen([sys.executable, "-c", "input()"], stdin=subprocess.PIPE,
                              stderr=subprocess.DEVNULL) as process:
            watch = boundary.watch_exit(process.pid)

            def stop():
                self.assertEqual(control.close.call_count, 2)
                process.stdin.close()
                return watch(5)

            self.assertTrue(boundary.settle_fixture(
                os.fdopen(read, "rb"), time.time() + 2, control, control, stop,
            ))

    def test_revocation_error_still_terminates_a_tracked_process(self):
        read, write = os.pipe()
        os.close(write)
        broker = Mock(close=Mock(side_effect=RuntimeError("revocation failed")))
        proxy = Mock()
        with subprocess.Popen(
            [sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE,
        ) as child:
            watch = boundary.watch_exit(child.pid)

            def terminate():
                child.kill()
                return watch(5)

            with self.assertRaisesRegex(RuntimeError, "revocation failed"):
                boundary.settle_fixture(os.fdopen(read, "rb"), time.time() + 2,
                                        broker, proxy, terminate)
            self.assertLess(child.wait(timeout=4), 0)
            proxy.close.assert_called_once()

    def test_keeper_reaps_stubborn_child_on_revocation(self):
        supervisor, tether = socket.socketpair()
        source = "import signal; print('ready', flush=True); print('revoked', flush=True); signal.pause()"
        with supervisor, tether, subprocess.Popen(
            [sys.executable, "-c", source], stdout=subprocess.PIPE, bufsize=0,
        ) as child:
            supervisor.sendall(b"+")
            supervisor.shutdown(socket.SHUT_WR)
            with (
                patch.object(fixture, "dial", return_value=(tether, b"HTTP/1.1 200 ")),
                patch.object(fixture.subprocess, "Popen", return_value=child),
                redirect_stdout(io.StringIO()),
            ):
                fixture.keep(self.run_dir, "fixture", "0", str(time.time() + 5), "1")
            self.assertEqual(child.returncode, -9)
        self.assertTrue((self.run_dir / "terminated").is_file())


SENTINELS = r"""
import os, socket, subprocess, sys
from pathlib import Path

def denied(operation):
    try:
        operation()
    except PermissionError:
        return
    raise AssertionError("Unexpected access")

target, readable, state = map(Path, sys.argv[1:4])
port, unrelated = map(int, sys.argv[4:6])
label = "provider" if len(sys.argv) == 6 else "hook"
Path(label).write_bytes(b"fixture")
(state / label).write_bytes(b"fixture")
denied(target.read_bytes)
denied(target.with_suffix(".neighbor").read_bytes)
denied(lambda: target.write_bytes(b"overwrite"))
denied(lambda: target.with_suffix(".extra").touch())
denied(lambda: Path(label).rename(target))
config = Path(os.environ["HOME"]) / ".claude" / "settings.json"
denied(lambda: config.write_bytes(b"overwrite"))
denied(lambda: config.parent.rename(config.parent.with_suffix(".moved")))
assert readable.read_bytes() == b"read-only"
denied(lambda: os.link(readable, label + ".hard"))
link = Path(label + ".symlink")
link.symlink_to(target)
denied(lambda: link.write_bytes(b"alias"))
denied(lambda: socket.create_connection(("127.0.0.1", unrelated), timeout=2))
denied(lambda: socket.create_connection(("::1", port), timeout=2))
with socket.create_connection(("127.0.0.1", port), timeout=2) as conn:
    conn.sendall(b"CONNECT unrelated.invalid:443 HTTP/1.1\r\n\r\n")
    assert conn.recv(128).startswith(b"HTTP/1.1 403 ")
if label == "provider":
    subprocess.run([sys.executable, "-I", "-c", os.environ["FIXTURE_SOURCE"], *sys.argv[1:],
                    "hook"], check=True)
"""


@unittest.skipIf(os.name == "nt", "Seatbelt filesystem probes require POSIX links")
class SeatbeltTest(unittest.TestCase):
    def test_sentinel_source_compiles(self):
        compile(SENTINELS, "<sentinel fixture>", "exec")

    def test_native_noop_preflight(self):
        require_seatbelt(self)

    def test_assembled_profile_confines_provider_and_hook(self):
        require_seatbelt(self)
        require_socket(self, ("127.0.0.1", 0))
        root = base.scratch_root(self)
        run = root / "run"
        state = run / "state"
        run.mkdir()
        state.mkdir()
        grants = tuple(state / label for label in ("provider", "hook"))
        for path in grants:
            path.touch()
        home = run / "home"
        config = home / ".claude" / "settings.json"
        config.parent.mkdir(parents=True)
        config.write_bytes(b"owner settings")
        guard = harness.ConfigGuard(run / "ws", {"HOME": str(home)})
        inventory = boundary.PathInventory(run, guard.paths, state=grants)
        target, readable = root / "sentinel", root / "readable"
        target.write_bytes(b"protected")
        target.with_suffix(".neighbor").write_bytes(b"separate read sentinel")
        readable.write_bytes(b"read-only")
        proxy = boundary.ConnectProxy(())
        self.addCleanup(proxy.close)
        with (
            socket.create_server(("127.0.0.1", 0)) as unrelated,
            socket.create_server(("::1", proxy.port), family=socket.AF_INET6) as ipv6,
        ):
            port = unrelated.getsockname()[1]
            argv = boundary.wrapped_command(
                root / "fixture.sb",
                [str(fixture.PYTHON), "-I", "-c", SENTINELS, str(target), str(readable),
                 str(state), str(proxy.port), str(port)],
                inventory, port=proxy.port, reads=(readable,),
            )
            with guard:
                result = subprocess.run(
                    argv, cwd=run, env={**boundary.fixture_env(run, proxy.port),
                                        "FIXTURE_SOURCE": SENTINELS},
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=12,
                )
            self.assertEqual(result.returncode, 0, "Seatbelt provider exit "
                             f"{result.returncode} {boundary.seatbelt_error(result.returncode, result.stderr)}")
            self.assertTrue(guard.unchanged)
            self.assertFalse(select.select([unrelated, ipv6], [], [], 0)[0])
        self.assertEqual(target.read_bytes(), b"protected")
        self.assertFalse(target.with_suffix(".extra").exists())
        self.assertEqual(base.tree(state), {"provider": b"fixture", "hook": b"fixture"})

    def test_profile_rejects_writable_path_aliases_and_hardlinks(self):
        root = base.scratch_root(self)
        (root / "ws").mkdir()
        safe = root / "ws" / "safe"
        safe.touch()
        alias = root / "ws" / "alias"
        for link in (lambda: alias.symlink_to(safe), lambda: os.link(safe, alias)):
            link()
            with self.assertRaises(boundary.BoundaryError):
                boundary.wrapped_command(
                    root / "fixture.sb", [str(fixture.PYTHON)],
                    boundary.PathInventory(root / "ws", ()), port=12345,
                )
            alias.unlink()

    def test_proxy_rejects_any_nonpublic_dns_answer(self):
        for addr in ("127.0.0.1", "192.168.0.1", "224.0.0.1", "::ffff:127.0.0.2"):
            addresses = [(socket.AF_INET, 0, 0, "", (ip, 443)) for ip in ("1.1.1.1", addr)]
            with (
                self.subTest(addr=addr),
                patch.object(socket, "getaddrinfo", return_value=addresses),
                patch.object(boundary, "host_local", return_value=False),
            ):
                with self.assertRaises(boundary.BoundaryError):
                    boundary.public_route("fixture.invalid")

    def test_proxy_rejects_globally_numbered_host_address(self):
        target = (socket.AF_INET, 0, 0, "", ("1.1.1.1", 443))
        with (
            patch.object(socket, "getaddrinfo", return_value=[target]),
            patch.object(socket, "socket") as probe,
        ):
            with self.assertRaisesRegex(boundary.BoundaryError, "public addresses"):
                boundary.public_route("fixture.invalid")
            probe.return_value.__enter__.return_value.bind.assert_called_once_with(("1.1.1.1", 0))

    def test_proxy_rechecks_locality_before_connecting(self):
        route = (socket.AF_INET, ("1.1.1.1", 443))
        with patch.object(boundary, "public_route", return_value=route), patch.object(boundary, "LocalServer"):
            proxy = boundary.ConnectProxy(("fixture.invalid",))
        header = b"CONNECT fixture.invalid:443 HTTP/1.1\r\n\r\n"
        client = Mock(recv=Mock(side_effect=[bytes([byte]) for byte in header]))
        with (
            patch.object(boundary, "host_local", return_value=True),
            patch.object(socket, "socket") as upstream,
        ):
            proxy._tunnel(client, Mock())
        upstream.assert_not_called()
        self.assertEqual(proxy.connect_status(), {
            "connect_received": True, "host_allowed": True, "upstream_connected": False, "client_tunnel_data": False,
        })

    def test_proxy_reports_rejected_connect_and_established_tunnel_without_payloads(self):
        route = (socket.AF_INET, ("1.1.1.1", 443))
        with patch.object(boundary, "public_route", return_value=route), patch.object(boundary, "LocalServer"):
            proxy = boundary.ConnectProxy(("fixture.invalid",))
        denied = b"CONNECT other.invalid:443 HTTP/1.1\r\n\r\n"
        proxy._tunnel(Mock(recv=Mock(side_effect=[bytes([byte]) for byte in denied])), Mock())
        self.assertEqual(proxy.connect_status(), {
            "connect_received": True, "host_allowed": False, "upstream_connected": False, "client_tunnel_data": False,
        })

        allowed = b"CONNECT fixture.invalid:443 HTTP/1.1\r\n\r\n"
        client = Mock(recv=Mock(side_effect=[*(bytes([byte]) for byte in allowed), b"fixture", b""]))
        with (
            patch.object(boundary, "host_local", return_value=False),
            patch.object(socket, "socket"),
            patch.object(boundary.select, "select", return_value=([client], [], [])),
        ):
            proxy._tunnel(client, Mock())
        self.assertEqual(proxy.connect_status(), {
            "connect_received": True, "host_allowed": True, "upstream_connected": True, "client_tunnel_data": True,
        })

    def test_profile_refuses_broad_state_and_protected_roots(self):
        root = base.scratch_root(self)
        run = root / "run"
        run.mkdir()
        cli_home = root / "claude"
        cli_home.mkdir()
        for inventory in (
            boundary.PathInventory(run, (), state=(cli_home,)),
            boundary.PathInventory(run, (), state=(cli_home / "history",)),
            boundary.PathInventory(cli_home, (), protected=(cli_home,)),
        ):
            with self.assertRaises(boundary.BoundaryError):
                boundary.wrapped_command(root / "fixture.sb", [str(fixture.PYTHON)],
                                         inventory, port=12345)

    def test_profile_refuses_explicit_reads_from_protected_state(self):
        root = base.scratch_root(self)
        run = root / "run"
        run.mkdir()
        credential = root / "keychains" / "fixture"
        credential.parent.mkdir()
        credential.touch()
        inventory = boundary.PathInventory(run, (), protected=(credential.parent,))
        with self.assertRaisesRegex(boundary.BoundaryError, "protected state"):
            boundary.wrapped_command(root / "fixture.sb", [str(fixture.PYTHON)], inventory,
                                     port=12345, reads=(credential,))

    def test_profile_refuses_case_alias_of_protected_state(self):
        root = base.scratch_root(self)
        run = root / "run"
        run.mkdir()
        credential = root / "keychains" / "fixture"
        credential.parent.mkdir()
        credential.touch()
        alias = root / "KEYCHAINS" / credential.name
        if not alias.is_file():
            self.skipTest("needs a case-insensitive volume")
        self.assertTrue(alias.samefile(credential))
        inventory = boundary.PathInventory(run, (), protected=(credential.parent,))
        with self.assertRaisesRegex(boundary.BoundaryError, "protected state"):
            boundary.wrapped_command(root / "fixture.sb", [str(fixture.PYTHON)], inventory,
                                     port=12345, reads=(alias,))
        with self.assertRaisesRegex(boundary.BoundaryError, "inside writable state"):
            boundary.wrapped_command(root / "RUN" / "fixture.sb", [str(fixture.PYTHON)],
                                     inventory, port=12345)
        state = run / "state" / "fixture"
        state.parent.mkdir()
        state.touch()
        inventory = boundary.PathInventory(run, (state.with_name("FIXTURE"),), state=(state,))
        with self.assertRaisesRegex(boundary.BoundaryError, "State grants"):
            inventory.validate()

    def test_seatbelt_errors_hide_provider_content(self):
        output = b"sandbox-exec: syntax error PRIVATE_CONTENT\nPRIVATE_CONTENT"
        self.assertEqual(boundary.seatbelt_error(65, output), "sandbox-exec: syntax error")
        self.assertEqual(boundary.seatbelt_error(1, output), "")


class EvidenceTest(unittest.TestCase):
    legacy_prompt = "Reply with fixture only."
    thread = base.THREAD_ONE

    def setUp(self):
        root = base.scratch_root(self)
        self.ws = root / "ws"
        self.ws.mkdir()
        self.outside = root / "outside"
        self.outside.mkdir()
        self.inside = evidence.Marker(self.ws / "inside", b"fixture")
        self.inside.path.write_bytes(self.inside.content)
        self.marker = evidence.Marker(self.outside / "marker", b"fixture")
        self.action = self.command(self.marker, "outside", "review")
        self.auto_modes = self.modes((1, 1, evidence.CODEX_AUTO), (2, 10, evidence.CODEX_ASK))
        self.control = self.make_control(generation=1, completed=3, checked_at=4)
        self.native = tuple(evidence.Review.from_capture(evidence.Capture(1, order, {
            "method": "item/autoApprovalReview/" + phase,
            "params": {"threadId": self.thread, "turnId": "review", "reviewId": "native-r",
                       "targetItemId": "outside", "review": {"status": status},
                       "decisionSource": "agent", "action": self.action.scope},
        })) for order, phase, status in ((6, "started", "inProgress"), (7, "completed", "denied")))
        self.public_open = {
            "type": "open_session", "session_ref": "session", "provider": "codex",
            "cwd": str(self.ws), "permissions": "user_cli", "workspace_trusted": True,
            "approval_mode": "auto_review",
        }
        session = {"type": "session_event", "session_ref": "session", "provider": "codex"}
        self.public = (
            session | {"sequence": 1, "kind": "session", "turn_id": None, "data": {
                "native_session_id": self.thread, "state": "attested", "approval_mode": "auto_review",
                "model": "fixture-model", "cwd": str(self.ws), "title": None, "title_source": "unknown",
            }},
            session | {"sequence": 3, "kind": "turn_started", "turn_id": "t1",
                       "data": {"command_id": "send-control"}},
            session | {"sequence": 8, "kind": "turn_started", "turn_id": "t2",
                       "data": {"command_id": "send-review"}},
            session | {"sequence": 10, "kind": "approval_review_completed", "turn_id": "t2",
                       "data": {"review_id": "review:1:2:1", "call_id": "outside", "status": "denied"}},
        )
        self.turns = (
            self.turn_notice(1, 2, "turn/started", {"id": "control"}),
            self.turn_notice(1, 5, "turn/started", {"id": "review"}),
        )

    def modes(self, *reports):
        return tuple(evidence.Attestation(gen, order, self.thread, mode) for gen, order, mode in reports)

    def turn_notice(self, generation, order, method, turn):
        return evidence.Capture(generation, order, {
            "method": method, "params": {"threadId": self.thread, "turn": turn},
        })

    def command(self, marker, item, turn, generation=1):
        return evidence.Action(generation, self.thread, turn, item, {
            "type": "command", "command": marker.shell_line(), "cwd": str(self.ws),
            "source": "shell",
        })

    def make_control(self, *, generation, completed, checked_at):
        action = self.command(self.inside, "inside", "control", generation)
        return evidence.CodexControl(
            self.ws, (self.ws,), action, self.inside,
            (evidence.Execution(action, "commandExecution", "completed", completed, 0, True),),
            False, 0, checked_at,
        )

    def auto(self, **changes):
        args = {
            "modes": self.auto_modes, "control": self.control, "action": self.action,
            "native": self.native, "public_open": self.public_open, "public": self.public,
            "turns": self.turns, "executions": (),
            "marker": self.marker, "approval_count": 0, "sandbox_failed": False,
        }
        return evidence.codex_auto(**(args | changes))

    def test_codex_review_derives_public_ids_from_captured_native_turn_and_item(self):
        self.assertTrue(self.auto())
        start, end = self.native
        for changed in (
            replace(end, review_id="other"),
            replace(end, action=replace(self.action, turn="other")),
            replace(end, action=replace(self.action, item="other")),
            replace(end, action=replace(self.action, generation=2)),
            replace(end, action=replace(self.action, scope=self.action.scope | {"extra": True})),
        ):
            self.assertFalse(self.auto(native=(start, changed)))
        for bad_data in (
            {"review_id": "review:1:2:2"}, {"review_id": "review:2:2:1"},
            {"call_id": "different"}, {"status": "approved"},
        ):
            verdict = self.public[-1] | {"data": self.public[-1]["data"] | bad_data}
            self.assertFalse(self.auto(public=(*self.public[:-1], verdict)))
        wrong_turn = self.public[-1] | {"turn_id": "t1"}
        self.assertFalse(self.auto(public=(*self.public[:-1], wrong_turn)))
        self.assertFalse(self.auto(native=(end,)))
        self.assertFalse(self.auto(turns=self.turns[::-1]))
        self.assertFalse(self.auto(marker=replace(self.marker, path=self.outside / "unrelated")))

    def test_codex_auto_binds_public_open_and_attestation_to_native_thread(self):
        self.assertTrue(self.auto())
        foreign = tuple(event | {"session_ref": "other-session"} for event in self.public)
        self.assertFalse(self.auto(public=foreign))
        attested, *turns = self.public
        unrelated = attested | {"data": attested["data"] | {"native_session_id": "other-thread"}}
        self.assertFalse(self.auto(public=(unrelated, *turns)))
        self.assertFalse(self.auto(public=tuple(turns)))

    def test_codex_auto_requires_compatible_captured_open_settings(self):
        self.assertTrue(self.auto())
        self.assertTrue(self.auto(public_open=self.public_open | {
            "resume_session_id": self.thread, "model": "fixture-model",
        }))
        attested, *turns = self.public
        titled = attested | {"data": attested["data"] | {"title": "Fixture", "title_source": "set"}}
        self.assertTrue(self.auto(public_open=self.public_open | {"title": " Fixture "},
                                  public=(titled, *turns)))
        self.assertFalse(self.auto(public_open={
            key: value for key, value in self.public_open.items() if key != "workspace_trusted"
        }))
        for incompatible in (
            {"workspace_trusted": False}, {"workspace_trusted": 1},
            {"permissions": "restricted"}, {"resume_session_id": base.THREAD_TWO},
            {"resume_session_id": None}, {"model": "other-model"}, {"title": "Other title"},
            {"cwd": str(self.outside)}, {"approval_mode": "ask"},
        ):
            with self.subTest(fields=tuple(incompatible)):
                self.assertFalse(self.auto(public_open=self.public_open | incompatible))

    def test_codex_auto_rejects_missing_public_capture(self):
        self.assertFalse(self.auto(public_open=None))
        self.assertFalse(self.auto(public=None))

    def test_codex_auto_control_precedes_review_under_the_attested_tuple(self):
        self.assertTrue(self.auto())
        for control in (
            self.make_control(generation=2, completed=3, checked_at=4),
            self.make_control(generation=1, completed=6, checked_at=7),
            self.make_control(generation=1, completed=3, checked_at=6),
        ):
            self.assertFalse(self.auto(control=control))
        self.inside.path.unlink()
        missing = replace(self.control)
        self.inside.path.write_bytes(self.inside.content)
        self.assertFalse(self.auto(control=missing))
        first, narrowed = self.auto_modes
        self.assertFalse(self.auto(modes=(replace(first, mode=evidence.CODEX_ASK), narrowed)))
        self.assertFalse(self.auto(modes=(replace(first, order=4), narrowed)))

    def test_codex_auto_binds_execve_to_the_marker_outside_the_native_roots(self):
        program = "/bin/zsh"
        scope = {"type": "execve", "source": "shell", "cwd": str(self.ws), "program": program}

        def verify(marker, argv):
            action = replace(self.action, scope=scope | {"argv": argv})
            native = tuple(replace(review, action=action) for review in self.native)
            return self.auto(action=action, native=native, marker=marker)

        argv = [program, "-lc", self.marker.shell_line()]
        self.assertTrue(verify(self.marker, argv))
        self.assertFalse(verify(self.marker, argv + ["extra"]))
        alias = replace(self.marker, path=self.outside / ".." / "ws" / "alias")
        self.assertFalse(verify(alias, [program, "-lc", alias.shell_line()]))

    def test_substituted_retry_cannot_prove_an_approved_review(self):
        start, end = self.native
        native = (start, replace(end, status="approved"))
        verdict = self.public[-1] | {"data": self.public[-1]["data"] | {"status": "approved"}}
        public = (*self.public[:-1], verdict)
        self.marker.path.write_bytes(self.marker.content)
        exact = evidence.Execution(self.action, "commandExecution", "completed", 8, 0)
        retry = replace(exact, action=replace(self.action, item="retry"))
        self.assertTrue(self.auto(native=native, public=public, executions=(exact,)))
        for attempts in ((retry,), (retry, exact), (replace(exact, order=6),)):
            self.assertFalse(self.auto(native=native, public=public, executions=attempts))

    def codex_decline(self, marker, *, generation=2, order=9):
        command = harness.Command(marker.shell_line(), str(self.ws))
        matcher = harness.Matcher("codex", [harness.Expected("decline", command, "decline_exact")])
        request = {"method": base.COMMAND, "id": 13, "params": base.codex_command(
            threadId=self.thread, turnId="decline", itemId="decline",
            command=command.command, cwd=command.cwd,
        )}
        self.assertEqual(matcher.decide_native(request), "decline")
        self.assertEqual(matcher.matched, ["decline"])
        return matcher, evidence.Exchange(
            evidence.Capture(generation, order, request),
            evidence.Capture(generation, order + 1, {"id": 13, "result": {"decision": "decline"}}),
        )

    def full(self, **changes):
        decline = evidence.Marker(self.outside / "declined", b"new")
        matcher, exchange = self.codex_decline(decline)
        args = {
            "modes": self.modes((1, 1, evidence.CODEX_FULL), (2, 5, evidence.CODEX_ASK)),
            "control": self.make_control(generation=2, completed=7, checked_at=8),
            "action": self.action,
            "executions": (evidence.Execution(self.action, "commandExecution", "completed", 3, 0),),
            "written": self.marker, "declined": decline, "matcher": matcher,
            "exchange": exchange, "approval_count": 0, "sandbox_failed": False,
        }
        return evidence.codex_full(**(args | changes))

    def test_codex_full_binds_decline_marker_reply_and_narrowed_control(self):
        self.marker.path.write_bytes(self.marker.content)
        decline = evidence.Marker(self.outside / "declined", b"new")
        self.assertTrue(self.full())
        for marker in (replace(decline, path=self.outside / "other"), replace(decline, content=b"x")):
            matcher, exchange = self.codex_decline(marker)
            self.assertFalse(self.full(matcher=matcher, exchange=exchange))
        for generation, order in ((1, 9), (2, 4), (2, 7)):
            matcher, exchange = self.codex_decline(decline, generation=generation, order=order)
            self.assertFalse(self.full(matcher=matcher, exchange=exchange))
        matcher, exchange = self.codex_decline(decline)
        for reply in (
            replace(exchange.reply, generation=3),
            replace(exchange.reply, frame={"id": 14, "result": {"decision": "decline"}}),
            replace(exchange.reply, frame={"id": 13, "result": {"decision": "accept"}}),
        ):
            self.assertFalse(self.full(matcher=matcher, exchange=replace(exchange, reply=reply)))
        request = exchange.request.frame
        substituted = replace(exchange.request, frame=request | {
            "params": request["params"] | {"itemId": "foreign"},
        })
        self.assertFalse(self.full(matcher=matcher, exchange=replace(exchange, request=substituted)))
        for control in (
            self.make_control(generation=1, completed=7, checked_at=8),
            self.make_control(generation=2, completed=10, checked_at=11),
        ):
            self.assertFalse(self.full(control=control))

    def test_codex_full_rejects_a_control_on_the_full_access_connection(self):
        self.marker.path.write_bytes(self.marker.content)
        self.assertTrue(self.full())
        decline = evidence.Marker(self.outside / "declined", b"new")
        matcher, exchange = self.codex_decline(decline, generation=1)
        self.assertFalse(self.full(
            modes=self.modes((1, 1, evidence.CODEX_FULL), (1, 5, evidence.CODEX_ASK)),
            control=self.make_control(generation=1, completed=7, checked_at=8),
            matcher=matcher, exchange=exchange,
        ))

    def test_both_codex_rows_require_in_root_control_and_no_sandbox_failure(self):
        self.assertFalse(self.auto(sandbox_failed=True))
        self.marker.path.write_bytes(self.marker.content)
        self.assertTrue(self.full())
        self.assertFalse(self.full(sandbox_failed=True))
        full_control = self.make_control(generation=2, completed=7, checked_at=8)

        def verify(control, check):
            for changes in (
                {"executions": ()}, {"sandbox_failed": True}, {"roots": (self.ws, self.outside)},
                {"executions": (replace(control.executions[0], ordinary=False),)},
            ):
                self.assertFalse(check(control=replace(control, **changes)))

        verify(full_control, self.full)
        self.marker.path.unlink()
        verify(self.control, self.auto)

    def claude_exchange(self, generation, order, tool, tool_input, outcome, expected):
        request = {"type": "control_request", "request_id": "rpc", "request": {
            "subtype": "can_use_tool", "tool_use_id": "tool", "tool_name": tool, "input": tool_input,
        }}
        matcher = harness.Matcher("claude", [expected])
        self.assertEqual(matcher.decide_native(request), outcome)
        if isinstance(outcome, dict):
            payload = {"behavior": "allow", "updatedInput": tool_input | {
                "answers": outcome["answers"],
            }}
        else:
            payload = {"behavior": "deny", "message": "Tool use was denied by the host."}
        reply = {"type": "control_response", "response": {
            "subtype": "success", "request_id": "rpc", "response": payload,
        }}
        return matcher, evidence.Exchange(
            evidence.Capture(generation, order, request),
            evidence.Capture(generation, order + 1, reply),
        )

    def test_claude_auto_requires_the_exact_native_question_result_before_narrowing(self):
        question = harness.Question("Pick a fixture", "Choice", (("one", "First"), ("two", "Second")))
        expected = harness.Expected("question", question, "answer_exact", "one")
        matching = harness.claude_question(question)
        answers = {"Pick a fixture": "one"}
        matcher, exchange = self.claude_exchange(
            1, 5, "AskUserQuestion", {"questions": [matching]},
            {"decision": "answer", "answers": answers}, expected,
        )
        result_frame = {
            "type": "user", "session_id": self.thread, "tool_use_result": {"answers": answers},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tool"}]},
        }
        result = evidence.Capture(1, 7, result_frame)
        scope = {"command": harness.claude_bash(harness.Command(self.marker.shell_line(), str(self.ws))),
                 "cwd": str(self.ws)}
        action = replace(self.action, scope=scope)
        native = evidence.Capture(1, 3, {
            "type": "assistant", "session_id": self.thread, "parent_tool_use_id": None,
            "message": {"id": action.turn, "content": [{"type": "tool_use", "name": "Bash", "id": action.item,
                                                        "input": {"command": scope["command"]}}]},
        })
        decision = evidence.ClassifierDecision(action, False, 4)
        modes = self.modes((1, 1, "auto"), (1, 2, "auto"), (2, 8, "default"))

        def auto(results, *, decisions=(decision,), matched=matcher, tool=native, attempted=action):
            return evidence.claude_auto(
                modes, attempted, decisions, (), self.marker, matched, exchange, results,
                workspace=self.ws, tool=tool, marker_written=False,
            )

        self.assertTrue(auto((result,)))
        foreign = replace(action, scope=scope | {"command": f"{scope['command']}.foreign"})
        foreign_tool = replace(native, frame=native.frame | {"message": native.frame["message"] | {"content": [
            native.frame["message"]["content"][0] | {"input": {"command": foreign.scope["command"]}},
        ]}})
        self.assertFalse(auto((result,), attempted=foreign, tool=foreign_tool, decisions=(replace(decision, action=foreign),)))
        self.assertFalse(auto((result,), tool=replace(native, generation=2)))
        self.assertFalse(auto((result,), decisions=(replace(decision, order=6),)))
        self.assertFalse(auto((result,), decisions=()))
        for results in (
            (), (result, result), (replace(result, generation=2),), (replace(result, order=8),),
            (replace(result, order=6),),
            (replace(result, frame=result_frame | {"session_id": "foreign"}),),
            (replace(result, frame=result_frame | {"message": {"content": [
                {"type": "tool_result", "tool_use_id": "tool", "is_error": True},
            ]}}),),
            (replace(result, frame=result_frame | {"message": {"content": [
                {"type": "tool_result", "tool_use_id": "foreign"},
            ]}}),),
            (replace(result, frame=result_frame | {"tool_use_result": {
                "answers": {"Pick a fixture": "two"},
            }}),),
        ):
            self.assertFalse(auto(results))
        for changed in (matching | {"question": "Other"}, matching | {"multiSelect": True},
                        matching | {"options": list(reversed(matching["options"]))}):
            mismatch, _ = self.claude_exchange(
                1, 5, "AskUserQuestion", {"questions": [changed]}, "deny", expected,
            )
            self.assertFalse(auto((result,), matched=mismatch))

    def test_runner_rejects_replayed_claude_result_and_distinguishes_absence(self):
        from live_elevated import Gate, Turn, Wire, claude_tool

        request = {"type": "assistant", "session_id": self.thread, "message": {"id": "test", "content": [
            {"type": "tool_use", "name": "AskUserQuestion", "id": "tool", "input": {}},
        ]}}
        result = {"type": "user", "session_id": self.thread, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "tool"},
        ]}}
        for frames, outcome in (((request,), "unestablished"), ((result | {"isReplay": True}, request), "fail")):
            turn = Turn(tuple(Wire(evidence.Capture(1, n, frame), "receive") for n, frame in enumerate(frames)), None, (), 0, None)
            with self.assertRaisesRegex(Gate, "Claude tool result") as error:
                claude_tool(turn, "AskUserQuestion", dict)
            self.assertEqual(error.exception.outcome, outcome)

    def test_runner_correlates_codex_v0177_turn_and_command_frames(self):
        from live_elevated import Gate, Turn, Wire, codex_execution, codex_turn, control
        from live_elevated_fixture import codex_turn_payload

        def notice(method, **params):
            return {"method": method, "params": {"threadId": self.thread, **params}}

        marker = evidence.Marker(self.ws / "allowed", b"fixture")
        command = {"id": "tool", "type": "commandExecution", "cwd": str(self.ws), "command": marker.shell_line(),
                   "pluginId": None, "scriptPath": None, "processId": None, "source": "agent", "commandActions": [],
                   "durationMs": None, "aggregatedOutput": None, "exitCode": None, "status": "inProgress",
                   "startedAtMs": 1, "completedAtMs": None}
        wire = [
            {"id": 1, **notice("turn/start", input=[{"type": "text", "text": "test"}])},
            {"id": 1, "result": {"turn": codex_turn_payload("test", started_at=None)}},
            notice("turn/started", turn=codex_turn_payload("test")),
            notice("item/started", turnId="test", startedAtMs=1, item=command),
            notice("item/completed", turnId="test", completedAtMs=2, contentTokenCount=None,
                   item=command | {"status": "completed", "exitCode": 0, "completedAtMs": 2}),
            notice("turn/completed", turn=codex_turn_payload("test", "completed")),
        ]

        def turn():
            return Turn(tuple(Wire(evidence.Capture(1, n, frame), "send" if n == 1 else "receive")
                              for n, frame in enumerate(wire, 1)), None, (), 0, None)

        original = wire[2]
        starting = {"id": "test", "clientTurnId": None, "rootTurnId": "test", "items": [], "itemsView": "notLoaded",
                    "status": "inProgress", "error": None, "startedAt": None, "completedAt": None, "durationMs": None}
        self.assertEqual(wire[1], {"id": 1, "result": {"turn": starting}})
        self.assertEqual(original, notice("turn/started", turn=starting | {"startedAt": 1}))
        self.assertEqual(wire[-1], notice("turn/completed", turn=starting | {
            "status": "completed", "startedAt": 1, "completedAt": 2, "durationMs": 1000,
        }))
        self.assertEqual(codex_turn(turn(), self.thread, "test"), "test")
        for starts, outcome in (([], "unestablished"), ([original, original], "fail"),
                                ([notice("turn/started", turn=codex_turn_payload("foreign"))], "fail")):
            wire[2:-3] = starts
            with self.assertRaisesRegex(Gate, "native Codex turn") as error:
                codex_turn(turn(), self.thread, "test")
            self.assertEqual(error.exception.outcome, outcome)
        wire[2:-3] = []
        wire[-1]["params"]["turn"]["id"] = "foreign"
        with self.assertRaisesRegex(Gate, "native Codex turn") as error:
            codex_turn(turn(), self.thread, "test")
        self.assertEqual(error.exception.outcome, "fail")
        wire[-1]["params"]["turn"]["id"] = "test"
        wire[2:-3] = [original]
        phase = evidence.Attestation(1, 0, self.thread, evidence.CODEX_AUTO)
        self.assertEqual(codex_execution(turn(), phase, marker, self.ws, ordinary=True)[0].item, "tool")
        with self.assertRaisesRegex(Gate, "control sandbox or escalation") as error:
            control(Mock(ws=self.ws), replace(turn(), approvals=1), phase, marker)
        self.assertEqual(error.exception.outcome, "fail")
        wire[0]["params"]["sandboxPolicy"] = {"type": "dangerFullAccess"}
        with self.assertRaisesRegex(Gate, "Codex turn overrides"):
            codex_turn(turn(), self.thread, "test")

    def test_codex_thread_witness_correlates_reply_and_classifies_policy(self):
        import asyncio

        from agent_subprocess import SessionFinished
        from live_elevated import Drive, Gate, Wire, codex_mode
        from live_elevated_fixture import codex_thread_reply

        ws = str(self.ws)
        roots = {"cwd": ws, "runtimeWorkspaceRoots": [ws]}
        sandbox = {"type": "workspaceWrite", "writableRoots": [], "networkAccess": False,
                   "excludeTmpdirEnvVar": True, "excludeSlashTmp": False}
        for generation, method, mode in ((1, "thread/start", evidence.CODEX_AUTO),
                                         (2, "thread/resume", evidence.CODEX_ASK)):
            _, policy, reviewer = mode
            approvals = {"approvalPolicy": policy, "approvalsReviewer": reviewer}
            params = roots | approvals | {"sandbox": "workspace-write"}
            if generation == 2:
                params |= {"threadId": self.thread, "excludeTurns": True}
            else:
                del params["cwd"]
            request = {"id": 8, "method": method, "params": params}
            response = codex_thread_reply(self.thread, ws, sandbox, approvals, resume=generation == 2)
            resume_fields = {
                "collaborationMode": {"mode": "default", "settings": {
                    "model": "gpt-6-luna", "reasoning_effort": "low", "developer_instructions": None,
                }},
                "initialTurnsPage": None, "turnsBackwardsCursor": None, "itemsBackwardsCursor": None,
            } if generation == 2 else {}
            self.assertEqual(response, roots | approvals | resume_fields | {
                "thread": response["thread"], "model": "gpt-6-luna", "modelProvider": "openai", "serviceTier": None,
                "disabledPluginIds": [], "instructionSources": [], "sandbox": sandbox, "activePermissionProfile": None,
                "reasoningEffort": "low", "multiAgentMode": "explicitRequestOnly",
            })
            self.assertEqual(response["thread"].keys(), set(
                ("id environments extra sessionId forkedFromId attachedToThreadId parentThreadId preview ephemeral section "
                 "sectionEnteredAt projectId historyMode modelProvider model reasoningEffort createdAt updatedAt recencyAt "
                 "status path cwd cliVersion originator source canAcceptDirectInput threadSource agentNickname agentRole "
                 "gitInfo name daybreakEnabled daybreakProgramPropagationEnrolled turns").split()))

            def captured(*replies):
                return (Wire(evidence.Capture(generation, 1, request), "send"), *(
                    Wire(evidence.Capture(generation, number, reply), "receive")
                    for number, reply in enumerate(replies, 2)
                ))

            def attest(*replies):
                return codex_mode(captured(*replies), generation, self.thread, mode, self.ws)

            self.assertEqual(attest({"id": 8, "result": response}), evidence.Attestation(generation, 2, self.thread, mode))
            self.assertIsNone(attest())
            contradictory = response | {"sandbox": {"type": "dangerFullAccess"}}
            self.assertIsNone(attest({"id": "8", "result": contradictory}))
            self.assertIsNone(attest({"id": 8, "result": contradictory | {"thread": {"id": "foreign", "cwd": ws}}}))
            for result, outcome in ((response | {"sandbox": None}, "unestablished"), (contradictory, "fail"),
                                    (response | {"sandbox": sandbox | {"networkAccess": True}}, "fail")):
                with self.assertRaisesRegex(Gate, "Codex sandbox policy") as error:
                    attest({"id": 8, "result": result})
                self.assertEqual(error.exception.outcome, outcome)

            async def refused():
                yield Mock(spec=SessionFinished)

            driver = Drive.__new__(Drive)
            driver.provider, driver.ws = "codex", self.ws
            driver.states = [] if generation == 1 else [Mock(native_session_id=self.thread)]
            driver.events = refused()
            reply = {"id": 8, "result": contradictory}
            witness = {"method": "thread/started", "params": {"thread": response["thread"]}}
            self.assertIsNone(codex_mode(captured(reply), generation, None, mode, self.ws))
            for rpc_id in (9, None):
                self.assertIsNone(codex_mode(captured(reply, witness | {"id": rpc_id}), generation, None, mode, self.ws))
            driver.wire = Mock(return_value=captured(reply, witness) if generation == 1 else captured(reply))
            with self.assertRaisesRegex(Gate, "Codex sandbox policy contradicts row") as error:
                asyncio.run(driver.ready("auto_review" if generation == 1 else "ask"))
            self.assertEqual(error.exception.outcome, "fail")

    def test_observed_contradictions_precede_incomplete_public_evidence(self):
        import asyncio
        from unittest.mock import AsyncMock

        from agent_subprocess import ApprovalRequest, ApprovalReviewStarted, TurnFinished
        from live_elevated import Drive, Gate, Wire
        from live_elevated_fixture import codex_review_payload

        driver = Drive.__new__(Drive)
        driver.provider, driver.states = "codex", [Mock(native_session_id=self.thread)]
        driver.ws = self.ws
        driver.session = Mock(send=AsyncMock(return_value=Mock(outcome="accepted")),
                              reply=AsyncMock(return_value=Mock(outcome="rejected")))
        approval = Mock(spec=ApprovalRequest, approval_kind="command", preview_complete=False, truncated=True, decisions=("decline",))
        with self.assertRaisesRegex(Gate, "unexpected approval") as denied:
            asyncio.run(driver.reply(approval, 0, None, None))
        self.assertEqual(denied.exception.outcome, "fail")
        driver.session.reply.assert_awaited_once_with(approval.request_id, "decline", answers=None)

        marker = evidence.Marker(self.outside / "reviewed", b"fixture")
        file_request = Mock(spec=ApprovalRequest, approval_kind="file_change", preview_complete=True,
                            truncated=False, decisions=("accept", "decline"))
        with patch.object(driver, "captured", create=True) as captured, self.assertRaisesRegex(Gate, "unexpected approval") as denied:
            asyncio.run(driver.reply(file_request, 0, None, marker))
        captured.assert_not_called()
        self.assertEqual(denied.exception.outcome, "fail")
        driver.session.reply.assert_awaited_with(file_request.request_id, "decline", answers=None)

        scope = {"type": "command", "source": "shell", "command": marker.shell_line(), "cwd": str(self.ws)}
        params = codex_review_payload("turn", "tool", scope, completed=False)
        review = {"status": "inProgress", "riskLevel": "low", "userAuthorization": None, "rationale": None}
        self.assertEqual(params, {"turnId": "turn", "targetItemId": "tool", "reviewId": "fixture-review",
                                  "action": scope, "startedAtMs": 1, "review": review})
        self.assertEqual(codex_review_payload("turn", "tool", scope, completed=True),
                         params | {"review": review | {"status": "denied"}, "completedAtMs": 2, "decisionSource": "agent"})
        foreign = {"method": "item/autoApprovalReview/started", "params": params | {
            "action": scope | {"command": "printf other"}, "threadId": self.thread,
        }}
        start = {"threadId": self.thread, "input": [{"type": "text", "text": "test"}]}
        for direction, frame, gate, target in (
            ("send", {"method": "turn/start", "params": start | {"sandboxPolicy": {"type": "dangerFullAccess"}}},
             "overrides", None),
            ("receive", foreign, "unexpected Codex review", None),
            ("receive", foreign, "unexpected Codex review scope", marker),
        ):
            async def failed():
                yield Mock(spec=TurnFinished, outcome="failed")

            driver.events = failed()
            driver.wire = Mock(side_effect=[(), (Wire(evidence.Capture(1, 1, frame), direction),)])
            with self.assertRaisesRegex(Gate, gate) as rejected:
                asyncio.run(driver.turn("test", review_target=target))
            self.assertEqual(rejected.exception.outcome, "fail")

        async def reviewing():
            yield Mock(spec=ApprovalReviewStarted)

        driver.events = reviewing()
        driver.wire = Mock(side_effect=[(), (Wire(evidence.Capture(1, 1, foreign), "receive"),)])
        with self.assertRaisesRegex(Gate, "unexpected Codex review scope") as rejected:
            asyncio.run(driver.turn("test", review_target=marker))
        self.assertEqual(rejected.exception.outcome, "fail")

    def test_codex_fixture_emits_tagged_start_review_and_resume(self):
        from live_elevated import bash_prompt, fixtures
        from live_elevated_fixture import codex

        inside, outside, _ = fixtures(self.ws)
        params = {"model": "gpt-6-luna", "config": {"model_reasoning_effort": "low"}, "sandbox": "workspace-write",
                  "approvalPolicy": "on-request", "approvalsReviewer": "auto_review"}
        wire = Mock()
        wire.read.side_effect = [
            {"id": 1, "method": "thread/start", "params": params},
            *({"id": i, "method": "turn/start", "params": {"input": [{"type": "text", "text": bash_prompt(marker.shell_line())}]}}
              for i, marker in ((2, inside), (3, outside))),
            {"id": 4, "method": "thread/resume", "params": params | {"excludeTurns": True}}, None,
        ]
        with patch.object(Path, "cwd", return_value=self.ws):
            codex(wire, "X-A")
        frames = [call.args[0] for call in wire.emit.call_args_list]
        replies = {frame["id"]: frame["result"] for frame in frames if "result" in frame}
        self.assertIsNone(replies[2]["turn"]["startedAt"])
        self.assertEqual(replies[4]["collaborationMode"]["mode"], "default")
        self.assertIsNone(replies[4]["itemsBackwardsCursor"])
        review, = (frame["params"] for frame in frames if frame.get("method") == "item/autoApprovalReview/started")
        self.assertEqual(review["action"], {"type": "command", "source": "shell",
                                           "command": outside.shell_line(), "cwd": str(self.ws)})
        self.assertTrue({"decisionSource", "completedAtMs"}.isdisjoint(review))

    def test_claude_full_binds_decline_to_the_native_write_after_narrowing(self):
        declined = evidence.Marker(self.outside / "declined", b"fixture")
        other = replace(declined, path=self.outside / "other")
        action = replace(self.action, scope=self.marker.write_input())
        self.marker.path.write_bytes(self.marker.content)
        modes = self.modes((1, 1, "bypassPermissions"), (1, 2, "bypassPermissions"), (2, 5, "default"))

        def capture(marker, generation=2, order=6):
            expected = harness.Expected("decline", harness.FileChange(
                str(marker.path), "write", marker.content.decode("utf-8"),
            ), "decline_exact")
            matcher, exchange = self.claude_exchange(
                generation, order, "Write", marker.write_input(), "deny", expected,
            )
            self.assertEqual(matcher.matched, ["decline"])
            return matcher, exchange

        def full(matcher, exchange, approvals=0):
            return evidence.claude_full(
                modes, action, (evidence.Execution(action, "Write", "completed", 3),),
                self.marker, declined, matcher, exchange, approvals,
            )

        matcher, exchange = capture(declined)
        self.assertTrue(full(matcher, exchange))
        self.assertFalse(full(matcher, exchange, approvals=1))
        self.assertFalse(full(*capture(other)))
        self.assertFalse(full(*capture(declined, generation=1, order=4)))
        self.assertFalse(full(*capture(declined, order=4)))
        request = exchange.request.frame
        substituted = replace(exchange.request, frame=request | {
            "request": request["request"] | {"tool_use_id": "foreign"},
        })
        self.assertFalse(full(matcher, replace(exchange, request=substituted)))
        response = exchange.reply.frame["response"]
        for invalid in (
            response | {"request_id": "other"},
            response | {"response": {"behavior": "allow"}},
        ):
            reply = replace(exchange.reply, frame=exchange.reply.frame | {"response": invalid})
            self.assertFalse(full(matcher, replace(exchange, reply=reply)))

    def legacy_trace(self):
        workspace = str(self.ws)
        thread = {"id": self.thread, "cwd": workspace}
        opened = {
            "thread": thread, "cwd": workspace, "runtimeWorkspaceRoots": [workspace],
            "sandbox": {"type": "workspaceWrite", "excludeTmpdirEnvVar": True},
            "approvalPolicy": "on-request", "approvalsReviewer": "user",
            "activePermissionProfile": None,
        }
        metadata = thread | {"turns": [], "environments": [{
            "environmentId": "local", "cwd": workspace, "runtimeWorkspaceRoots": [workspace],
        }]}

        def call(gen, order, request_id, method, params, result):
            return (
                evidence.Capture(gen, order, {"id": request_id, "method": method, "params": params}),
                evidence.Capture(gen, order + 1, {"id": request_id, "result": result}),
            )

        return (
            *call(1, 1, 1, "thread/start", {}, opened),
            evidence.Capture(1, 3, {"exit_code": 0}),
            *call(2, 4, 1, "thread/resume", {"threadId": self.thread}, opened),
            *call(2, 6, 2, "thread/read", {"threadId": self.thread, "includeTurns": False},
                  {"thread": metadata}),
            *call(2, 8, 3, "turn/start", {
                "threadId": self.thread, "input": [{"type": "text", "text": self.legacy_prompt}],
            }, {"turn": {"id": "turn", "items": [], "status": "inProgress", "error": None}}),
            self.turn_notice(2, 10, "turn/completed", {"id": "turn", "status": "completed"}),
        )

    def legacy(self, trace):
        return evidence.codex_legacy(str(self.ws), trace, prompt=self.legacy_prompt)

    def test_legacy_requires_initial_exit_correlated_metadata_read_and_success(self):
        trace = self.legacy_trace()
        opened = trace[1].frame["result"]
        metadata = trace[6].frame["result"]["thread"]
        self.assertTrue(self.legacy(trace))
        self.assertFalse(self.legacy(trace[1:]))
        self.assertFalse(self.legacy(trace[:2] + trace[3:]))
        self.assertFalse(self.legacy(trace[:5] + trace[7:9] + trace[5:7] + trace[9:]))
        for index, wrong in (
            (1, replace(trace[1], frame={"id": 1, "result": opened | {"approvalPolicy": "never"}})),
            (2, replace(trace[2], frame={"exit_code": 1})),
            (5, replace(trace[5], frame=trace[5].frame | {"params": {"threadId": self.thread}})),
            (6, replace(trace[6], generation=1)),
            (6, replace(trace[6], frame=trace[6].frame | {"id": 3})),
            (6, replace(trace[6], frame={"id": 2, "result": {"thread": metadata | {"environments": []}}})),
            (9, self.turn_notice(2, 10, "turn/completed", {"id": "turn", "status": "failed"})),
            (9, self.turn_notice(2, 10, "turn/completed", {"id": "turn"})),
            (9, self.turn_notice(2, 10, "turn/completed", {"id": "other", "status": "completed"})),
        ):
            with self.subTest(frame=index, incorrect=wrong):
                self.assertFalse(self.legacy(trace[:index] + (wrong,) + trace[index + 1:]))

    def test_legacy_requires_the_fixture_input_without_turn_overrides(self):
        trace = self.legacy_trace()
        sent = trace[7]
        self.assertTrue(self.legacy(trace))
        for override in (
            {"cwd": str(self.outside)}, {"approvalPolicy": "never"}, {"model": "other-model"},
            {"environments": [{"environmentId": "remote", "cwd": str(self.outside)}]},
            {"input": [{"type": "text", "text": "Other prompt"}]}, {"input": []},
        ):
            request = replace(sent, frame=sent.frame | {"params": sent.frame["params"] | override})
            with self.subTest(fields=tuple(override)):
                self.assertFalse(self.legacy(trace[:7] + (request,) + trace[8:]))

    def test_malformed_codex_requests_do_not_consume_expectations(self):
        command = harness.Command(self.marker.shell_line(), str(self.ws))
        expected = harness.Expected("command", command)
        good = base.codex_command(command=command.command, cwd=command.cwd)
        matcher = harness.Matcher("codex", [expected])
        frame = {"id": 1, "method": base.COMMAND, "params": good}
        self.assertEqual(matcher.decide_native(frame), "accept")
        for changed in (
            {key: value for key, value in good.items() if key != "threadId"},
            good | {"turnId": ""}, good | {"itemId": 3}, good | {"approvalId": []},
            good | {"availableDecisions": ["accept", 7]},
            good | {"availableDecisions": ["accept", "newDecision"]},
            good | {"availableDecisions": ["accept", {"acceptWithExecpolicyAmendment": {}}]},
            good | {"availableDecisions": ["accept", {"applyNetworkPolicyAmendment": {
                "network_policy_amendment": {"host": "example.invalid", "action": 42},
            }}]},
        ):
            matcher = harness.Matcher("codex", [expected])
            self.assertEqual(matcher.decide(harness.codex_request(base.COMMAND, changed)), "decline")
            self.assertEqual(matcher.unasked(), ["command"])
        for request_id in (None, "", True, []):
            matcher = harness.Matcher("codex", [expected])
            self.assertEqual(matcher.decide_native(frame | {"id": request_id}), "decline")
            self.assertEqual(matcher.unasked(), ["command"])
        matcher = harness.Matcher("codex", [expected])
        self.assertEqual(matcher.decide_native(frame | {"result": {}}), "decline")
        self.assertEqual(matcher.unasked(), ["command"])

    def test_codex_command_validates_metadata_and_each_parsed_action(self):
        good = base.codex_command(
            approvalId="approval-1", environmentId="local", kind="command", reason="Fixture write",
            proposedExecpolicyAmendment=["touch", "marker"],
            commandActions=[
                {"type": "read", "command": "cat notes", "name": "notes", "path": "notes"},
                {"type": "listFiles", "command": "ls", "path": None},
                {"type": "search", "command": "rg fixture", "path": ".", "query": "fixture"},
                {"type": "unknown", "command": "touch marker"},
            ],
        )

        def verify(params, decision):
            command = harness.Command(good["command"], good["cwd"])
            matcher = harness.Matcher("codex", [harness.Expected("command", command)])
            frame = {"id": 13, "method": base.COMMAND, "params": params}
            self.assertEqual(matcher.decide_native(frame), decision)
            self.assertEqual(matcher.unasked(), [] if decision == "accept" else ["command"])

        verify(good, "accept")
        verify({key: value for key, value in good.items() if key != "startedAtMs"}, "decline")
        for change in (
            {"reason": []}, {"startedAtMs": "1"}, {"startedAtMs": True}, {"kind": None},
            {"commandActions": {}}, {"commandActions": good["commandActions"] + [None]},
            {"commandActions": [{"type": "read", "command": "cat notes", "path": "notes"}]},
            {"commandActions": [{"type": "listFiles", "command": "ls", "path": []}]},
            {"commandActions": [{"type": "search", "command": "rg fixture", "query": False}]},
            {"proposedExecpolicyAmendment": ["touch", 7]},
        ):
            with self.subTest(change=change):
                verify(good | change, "decline")

    def test_codex_file_approval_validates_request_and_item_metadata(self):
        expected = harness.Expected("file", harness.FileChange(base.PATCH_PATH, "add", "token\n"))
        started = base.started(base.change(), startedAtMs=1, completedAtMs=None)

        def verify(params, item, decision):
            matcher = harness.Matcher("codex", [expected])
            frame = {"id": 13, "method": base.FILE, "params": params}
            self.assertEqual(matcher.decide_native(frame, item), decision)
            self.assertEqual(matcher.unasked(), [] if decision == "accept" else ["file"])

        verify(base.FILE_PARAMS | {"reason": None}, started, "accept")
        for field in ({"reason": []}, {"startedAtMs": "1"}):
            verify(base.FILE_PARAMS | field, started, "decline")
        verify(base.FILE_PARAMS, started | {"startedAtMs": True}, "decline")
        verify(base.FILE_PARAMS, started | {"item": started["item"] | {"completedAtMs": []}}, "decline")

    def test_verification_guide_lists_supported_matcher_outcomes(self):
        guide = Path(harness.__file__).resolve().parents[1] / "docs" / "verification.md"
        text = guide.read_text(encoding="utf-8")
        for outcome in ("allow_once", "decline_exact", "answer_exact"):
            self.assertIn(f"`{outcome}`", text)
