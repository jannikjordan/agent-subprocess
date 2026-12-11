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
from pathlib import Path
from unittest.mock import Mock, patch

import test_live_run as base

import _live_modes_fixture as fixture
import live_boundary as boundary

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
        workspace = self.run.codex_workspace
        workspace.mkdir(parents=True)
        (workspace / ".git").mkdir()
        with self.assertRaises(harness.HarnessError):
            with self.run.elevated_workspace("codex"):
                self.fail("An unmarked workspace was accepted")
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
        proxy = boundary.ConnectProxy.__new__(boundary.ConnectProxy)
        proxy._routes = {b"fixture.invalid:443": (socket.AF_INET, ("1.1.1.1", 443))}
        header = b"CONNECT fixture.invalid:443 HTTP/1.1\r\n\r\n"
        client = Mock(recv=Mock(side_effect=[bytes([byte]) for byte in header]))
        with (
            patch.object(boundary, "host_local", return_value=True),
            patch.object(socket, "socket") as upstream,
        ):
            proxy._tunnel(client, Mock())
        upstream.assert_not_called()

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
