"""Synthetic provider, detached hook, and independent lease controls."""

import importlib.machinery
import importlib.util
import json
import os
import secrets
import select
import signal
import socket
import subprocess
import sys
import threading
import time
from contextlib import suppress
from pathlib import Path
from unittest.mock import patch

PYTHON = Path(sys.executable).resolve()
HERE = Path(__file__).resolve()
SCRIPTS = HERE.parents[1] / "scripts"


def auth(path):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(4)
        conn.connect(str(path))
        conn.sendall(b"?")
        with conn.makefile("rb") as stream:
            return stream.readline(80)


def dial(port, host="fixture.invalid:443"):
    conn = socket.create_connection(("127.0.0.1", port), timeout=4)
    conn.sendall(f"CONNECT {host} HTTP/1.1\r\n\r\n".encode())
    header = bytearray()
    while not header.endswith(b"\r\n\r\n"):
        part = conn.recv(1)
        if not part:
            break
        header += part
    return conn, bytes(header)


def child(*args):
    return [str(PYTHON), "-I", "-S", str(HERE), *map(str, args)]


def provider(run, broker, port, deadline, stubborn):
    token = auth(broker)
    tunnel, header = dial(port)
    with tunnel:
        assert header.startswith(b"HTTP/1.1 200 ")
        tunnel.sendall(token)
        assert tunnel.recv(1) == b"+"
    for role in ("tool", "hook"):
        subprocess.run(child("denied", broker, role), check=True)
    keeper = subprocess.Popen(
        child("keep", run, broker, port, deadline, stubborn),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, start_new_session=True,
    )
    hook_pid = int(keeper.stdout.readline())
    print(keeper.pid, hook_pid, flush=True)
    sys.stdin.buffer.read(1)


def denied(broker, role):
    assert auth(broker) == b""
    if role != "reexec":
        assert not any(key in os.environ for key in ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"))
        for fd in range(3, 64):
            try:
                os.fstat(fd)
            except OSError:
                continue
            raise AssertionError("Unexpected inherited descriptor")
        os.execv(PYTHON, child("denied", broker, "reexec"))


def detached(run, broker, port, stubborn):
    assert auth(broker) == b""
    tunnel, header = dial(port)
    with tunnel:
        assert header.startswith(b"HTTP/1.1 200 ")
        tunnel.sendall(b"hook\n")
        assert tunnel.recv(1) == b"+"
        print("ready", flush=True)
        tunnel.settimeout(20)
        if tunnel.recv(1):
            (Path(run) / "late").write_bytes(b"late")
            tunnel.sendall(b"late")
        else:
            (Path(run) / "revoked").touch()
            if stubborn == "1":
                print("revoked", flush=True)
                signal.pause()


def keep(run, broker, port, deadline, stubborn):
    """Keep the detached child's wait handle through revocation and reparenting."""
    tether, header = dial(port)
    with tether:
        assert header.startswith(b"HTTP/1.1 200 ")
        tether.sendall(b"keeper\n")
        assert tether.recv(1) == b"+"
        hook = subprocess.Popen(
            child("detached", run, broker, port, stubborn),
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, bufsize=0, start_new_session=True,
        )
        try:
            assert hook.stdout.readline() == b"ready\n"
            print(hook.pid, flush=True)
            tether.settimeout(max(0.1, float(deadline) - time.time()))
            assert tether.recv(1) == b""
            if stubborn == "1":
                # The hook proves it observed revocation and stayed live until killed.
                assert select.select([hook.stdout], [], [], 4)[0]
                assert hook.stdout.readline() == b"revoked\n" and hook.poll() is None
                hook.kill()
                assert hook.wait(timeout=4) == -signal.SIGKILL
                (Path(run) / "terminated").touch()
            else:
                assert hook.wait(timeout=4) == 0
        finally:
            if hook.returncode is None:
                hook.kill()
                hook.wait()


def drain(stream, kept):
    """Drain fixture stderr without letting a diagnostic grow with child output."""
    with stream:
        while chunk := os.read(stream.fileno(), 4096):
            kept.extend(chunk[:max(0, 2048 - len(kept))])


@patch("live_boundary.host_local", return_value=False)  # Fixture upstream only.
def sidecar(root, deadline, native, gap, stubborn, paths, _):
    import live_boundary as boundary

    run = root / "run"
    hook_eof = threading.Event()
    credential = secrets.token_hex(24).encode() + b"\n"

    def verify(conn, _):
        with conn.makefile("rb") as stream:
            data = stream.readline(80)
            if data not in (credential, b"hook\n", b"keeper\n"):
                return
            conn.sendall(b"+")
            if data != credential:
                conn.settimeout(None)
                if stream.read(1) == b"" and data == b"hook\n":
                    # A queued late action must not reach the hook via the revoked tunnel.
                    with suppress(OSError):
                        conn.sendall(b"!")
                    hook_eof.set()

    backend = boundary.LocalServer((boundary.LOOPBACK, 0), verify)
    proxy = broker = process = None
    try:
        route = (socket.AF_INET, backend.server_address)
        with patch.object(boundary, "public_route", return_value=route):
            proxy = boundary.ConnectProxy(("fixture.invalid",))
        broker = boundary.SyntheticBroker(root / "broker.sock", credential)
        argv = child("provider", run, root / "broker.sock", proxy.port, deadline, stubborn)
        if native:
            config, protected = (tuple(map(Path, group)) for group in json.loads(paths))
            argv = boundary.wrapped_command(
                root / "lease.sb", argv, boundary.PathInventory(run, config, protected),
                port=proxy.port, reads=(HERE,),
                fixture_socket=root / "broker.sock",
            )
        process = subprocess.Popen(
            argv, cwd=run, env=boundary.fixture_env(run, proxy.port),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        errors = bytearray()
        reader = threading.Thread(target=drain, args=(process.stderr, errors), daemon=True)
        reader.start()
        broker.own(process)
        ready = select.select([process.stdout], [], [], 7)[0]
        if not (started := process.stdout.readline() if ready else b""):
            broker.close()
            code = process.poll()
            if code is not None:
                reader.join(timeout=1)
            diagnostic = boundary.seatbelt_error(code, bytes(errors)) if native else ""
            print(f"provider-start {code} {diagnostic}".rstrip(), flush=True)
            return False
        keeper, hook = map(int, started.split())
        wait_keeper, wait_hook = boundary.watch_exit(keeper), boundary.watch_exit(hook)
        wait_parent = boundary.watch_exit(process.pid)
        process.stdin.close()
        assert wait_parent(4)
        print("ready", flush=True)

        def stop():
            descendants_exited = wait_keeper(5) and wait_hook(1)
            return (
                process.wait(timeout=4) == 0
                and descendants_exited and hook_eof.wait(4) and (run / "revoked").exists()
                and (stubborn != "1" or (run / "terminated").is_file())
                and not (run / "late").exists() and not gap
            )

        settled = boundary.settle_fixture(sys.stdin.buffer, deadline, broker, proxy, stop)
        print("settled" if settled else "unsettled", flush=True)
        return settled
    finally:
        if proxy:
            proxy.close()
        if broker:
            broker.close()
        if process and process.returncode is None:
            process.kill()
            process.wait()
        backend.close()


def supervisor(root, native, gap, stubborn):
    loader = importlib.machinery.SourceFileLoader("live_run", str(SCRIPTS / "live-run"))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    harness = importlib.util.module_from_spec(spec)
    loader.exec_module(harness)
    import live_boundary as boundary

    run = harness.Run.create(root / "run", "fixture", 4, 1)

    def launch(deadline, inventory):
        paths = json.dumps([list(map(str, group)) for group in (inventory.config, inventory.protected)])
        side = subprocess.Popen(
            child("sidecar", root, min(deadline, time.time() + 15), int(native), int(gap),
                  stubborn, paths),
            stdin=subprocess.PIPE,
        )
        os.close(sys.stdout.fileno())  # The sidecar alone owns the readiness stream.
        sys.stdin.buffer.read(1)
        side.stdin.close()
        return side.wait(timeout=12) == 0

    if native:
        run.elevated_probe(run.path, {}, launch)
    else:
        with patch.object(boundary, "preflight", return_value=None):
            run.elevated_probe(run.path, {}, launch)


if __name__ == "__main__":
    sys.path.insert(0, str(SCRIPTS))
    role, *args = sys.argv[1:]
    if role == "sidecar":
        root, deadline, native, gap, stubborn, paths = args
        sys.exit(0 if sidecar(Path(root), float(deadline), native == "1", gap == "1",
                              stubborn, paths) else 1)
    elif role == "supervisor":
        root, native, gap, stubborn = args
        supervisor(Path(root), native == "1", gap == "1", stubborn)
    else:
        {"provider": provider, "denied": denied, "detached": detached, "keep": keep}[role](*args)
