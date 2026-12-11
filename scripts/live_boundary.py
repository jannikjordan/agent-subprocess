"""macOS confinement and credential-free boundary probes for live-run."""

import errno
import ipaddress
import os
import re
import select
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import threading
import time
from contextlib import closing, suppress
from dataclasses import dataclass
from pathlib import Path

SEATBELT = "/usr/bin/sandbox-exec"
LOOPBACK = "127.0.0.1"
PREFLIGHT = "(version 1)\n(allow default)\n"
BASE = """(version 1)
(deny default)
(allow process-fork process-exec)
(allow sysctl-read)
; dyld on macOS 27 lists / at startup. The literal exposes only top-level names.
(allow file-read-data (literal "/"))
(allow file-read* (subpath "/System/Library") (subpath "/usr/lib"))
(allow file-read* file-write-data (literal "/dev/null"))
"""
CONNECT = re.compile(rb"CONNECT ([a-z0-9.-]+:443) HTTP/1\.[01]")
SEATBELT_ERRORS = (
    "host must be * or localhost in network address",
    "unbound variable", "syntax error", "invalid filter", "invalid operation",
)


class BoundaryError(Exception):
    """The host boundary could not be established or settled."""


def seatbelt_error(code: int | None, stderr: bytes) -> str:
    """Keep the compiler's error category without profile paths or child content."""
    if code == 65:
        for line in stderr.splitlines():
            if line.startswith(b"sandbox-exec:"):
                return next(
                    (f"sandbox-exec: {error}" for error in SEATBELT_ERRORS if error.encode() in line),
                    "sandbox-exec: profile compilation failed",
                )
    return ""


def preflight() -> str | None:
    """Return a safe reason when a native supervisor cannot apply Seatbelt."""
    if sys.platform != "darwin" or not os.access(SEATBELT, os.X_OK):
        return "macOS sandbox-exec is unavailable"
    result = subprocess.run(
        [SEATBELT, "-p", PREFLIGHT, "/usr/bin/true"], env={},
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=5,
    )
    if result.returncode == 0:
        return None
    if b"sandbox_apply: Operation not permitted" in result.stderr:
        return "nested Seatbelt is blocked"
    raise BoundaryError("Seatbelt preflight failed")


def plain(path: Path, *, tree=False) -> None:
    """Reject aliases and unsafe links before a writable allowance is assembled."""
    if not path.is_absolute() or path.resolve() != path:
        raise BoundaryError("A boundary path is not canonical")
    for entry in (path, *path.rglob("*")) if tree else (path,):
        try:
            info = entry.lstat()
        except FileNotFoundError:
            if tree or entry != path:
                raise
            continue
        regular = stat.S_ISREG(info.st_mode) and info.st_nlink == 1
        if not (stat.S_ISDIR(info.st_mode) or regular):
            raise BoundaryError("A writable boundary contains an unsafe entry")


def identity(path: Path) -> tuple[int, int] | None:
    """The filesystem identity of an existing path, shared by all its aliases."""
    try:
        info = path.stat()
    except OSError:
        return None
    return info.st_dev, info.st_ino


def lineage(path: Path) -> set[tuple[int, int]]:
    """The identities of `path` and its existing ancestors."""
    return {key for key in map(identity, (path, *path.parents)) if key}


def overlaps(path: Path, other: Path) -> bool:
    """Whether one path is or contains the other, by name or by filesystem identity."""
    path, other = path.resolve(), other.resolve()
    return (
        path == other
        or other in path.parents
        or path in other.parents
        or identity(other) in lineage(path)
        or identity(path) in lineage(other)
    )


@dataclass(frozen=True)
class PathInventory:
    """Canonical scratch, guarded config and exact run-local state files."""

    run: Path
    config: tuple[Path, ...]
    protected: tuple[Path, ...] = ()
    state: tuple[Path, ...] = ()

    def protects(self, path: Path) -> bool:
        """Check overlaps in either direction before admitting a read or write grant."""
        return any(overlaps(path, root) for root in self.protected)

    def validate(self):
        """Check the inventory before it is used to grant access."""
        plain(self.run, tree=True)
        if not self.run.is_dir() or self.protects(self.run):
            raise BoundaryError("Scratch overlaps protected state")
        for path in self.config:
            if not path.is_absolute() or path.resolve() != path:
                raise BoundaryError("A configuration path is not canonical")
        for path in self.state:
            if (
                path.parent != self.run / "state" or path.is_dir()
                or any(overlaps(path, config) for config in self.config)
            ):
                raise BoundaryError("State grants require exact files in run-local state")
            plain(path)


def wrapped_command(profile, argv, inventory, *, port, reads=(), fixture_socket=None) -> list[str]:
    """Assemble a default-deny profile using only supervisor-selected paths."""
    executable = Path(argv[0])
    run = inventory.run
    profile = profile.resolve()
    if overlaps(profile, run):
        raise BoundaryError("The profile is inside writable state")
    if not 0 < port < 65536:
        raise BoundaryError("Invalid fixture proxy port")
    inventory.validate()
    for path in (executable, *reads):
        if not path.is_file() or inventory.protects(path):
            raise BoundaryError("Fixture inputs must be exact files outside protected state")
    for path in reads:
        plain(path)
    runtime = (Path(sys.base_prefix).resolve(),) if executable == Path(sys.executable).resolve() else ()
    if any(inventory.protects(path) for path in runtime):
        raise BoundaryError("The fixture runtime overlaps protected state")
    rules, definitions = [BASE], []

    def selector(path, kind):
        if not path.is_absolute() or path.resolve() != path:
            raise BoundaryError("A boundary path is not canonical")
        name = f"PATH{len(definitions)}"
        definitions.extend(("-D", f"{name}={path}"))
        return f'({kind} (param "{name}"))'

    def rule(operations, path, kind="literal"):
        rules.append(f"({operations} {selector(path, kind)})")

    for path in (executable, *reads):
        rule("allow file-read*", path)
    for path in runtime:
        rule("allow file-read*", path, "subpath")
    ancestors = {
        parent
        for path in (executable, run, *reads, *inventory.config, *runtime)
        for parent in path.parents
    }
    for path in sorted(ancestors):
        rule("allow file-read-metadata", path)
    rule("allow file-read* file-write*", run, "subpath")
    rule("deny file-write*", run / "state", "subpath")
    for path in inventory.state:
        rule("allow file-write*", path)
    for path in (*inventory.config, run / "ws" / ".claude", run / "ws" / ".codex", run / "ws" / ".git"):
        rule("deny file-write*", path, "subpath")
    config_parents = {
        parent for path in inventory.config for parent in path.parents
        if parent.is_relative_to(run)
    }
    for parent in sorted(config_parents):
        rule("deny file-write-unlink", parent)
    # The proxy binds IPv4 only, so the rule also excludes IPv6 and UDP.
    rules.append(f'(allow network-outbound (remote tcp4 "localhost:{port}"))')
    if fixture_socket is not None:
        rule("allow file-read-metadata", fixture_socket)
        local = selector(fixture_socket, "path-literal")
        rules.append(f"(allow network-outbound (remote unix-socket {local}))")
    with profile.open("x", encoding="utf-8") as file:
        file.write("\n".join(rules) + "\n")
    return [SEATBELT, "-f", str(profile), *definitions, *argv]


def fixture_env(run: Path, port: int) -> dict[str, str]:
    """Build the child environment without inheriting auth or proxy overrides."""
    return {
        "HOME": str(run / "home"), **dict.fromkeys(("TMPDIR", "TMP", "TEMP"), str(run / "tmp")),
        "PATH": "/usr/bin:/bin", "HTTPS_PROXY": f"http://{LOOPBACK}:{port}", "DO_NOT_TRACK": "1",
    }


def public_route(host: str) -> tuple:
    """Resolve once and connect only to a checked numeric address on port 443."""
    if not re.fullmatch(r"[a-z0-9]+(?:[.-][a-z0-9]+)*", host):
        raise BoundaryError("Invalid proxy destination")
    addresses = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM, proto=socket.IPPROTO_TCP)
    if not addresses or any(
        not ipaddress.ip_address(address[0]).is_global
        or ipaddress.ip_address(address[0]).is_multicast
        or host_local(family, address)
        for family, _, _, _, address in addresses
    ):
        raise BoundaryError("Proxy destination did not resolve exclusively to public addresses")
    family, _, _, _, address = addresses[0]
    return family, address


def host_local(family, address) -> bool:
    """Ask the kernel whether an ordinary socket can bind this numeric address."""
    with socket.socket(family, socket.SOCK_STREAM) as probe:
        try:
            probe.bind((address[0], 0, *address[2:]))
        except OSError as error:
            if error.errno == errno.EADDRNOTAVAIL:
                return False
            raise BoundaryError("Proxy could not establish destination locality") from None
    return True


def detach_socket(conn):
    """Wake a worker before closing its socket."""
    with suppress(OSError):
        conn.shutdown(socket.SHUT_RDWR)
    conn.close()


class LocalServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    """Own and revoke both sides of each connection before reporting settlement."""

    def __init__(self, address, handle, *, unix=False):
        self.address_family = socket.AF_UNIX if unix else socket.AF_INET
        self._handle = handle
        self._lock = threading.Lock()
        self._closed = False
        self._active = set()
        super().__init__(address, socketserver.BaseRequestHandler)
        self._thread = threading.Thread(target=self.serve_forever)
        self._thread.start()

    def attach(self, conn):
        with self._lock:
            if self._closed:
                raise OSError("Revoked")
            self._active.add(conn)

    def drop(self, conn):
        with self._lock:
            self._active.discard(conn)
        detach_socket(conn)

    def finish_request(self, request, client_address):
        try:
            self.attach(request)
            request.settimeout(3)
            self._handle(request, self)
        except (OSError, ValueError):
            pass
        finally:
            self.drop(request)

    def handle_error(self, request, client_address):
        # The client may send arbitrary bytes. Never emit a traceback or address.
        self._failed = True

    def close(self):
        with self._lock:
            if self._closed:
                return not getattr(self, "_failed", False)
            self._closed = True
            for conn in self._active:
                detach_socket(conn)
        self.shutdown()
        self.server_close()
        self._thread.join()
        return not getattr(self, "_failed", False)


class ConnectProxy:
    """An exact HTTPS CONNECT allowlist, with no TLS interception."""

    def __init__(self, hosts: tuple[str, ...]):
        self._routes = {f"{host}:443".encode(): public_route(host) for host in hosts}
        self._server = LocalServer((LOOPBACK, 0), self._tunnel)

    @property
    def port(self):
        return self._server.server_address[1]

    def close(self):
        return self._server.close()

    def _tunnel(self, client, server):
        header = bytearray()
        # Read through the header only, so early TLS bytes remain in the stream.
        while not header.endswith(b"\r\n\r\n"):
            part = client.recv(1)
            if not part or len(header) >= 8192:
                return
            header += part
        target = CONNECT.fullmatch(header.split(b"\r\n", 1)[0])
        route = self._routes.get(target[1]) if target else None
        if route is None:
            client.sendall(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            return
        family, address = route
        if host_local(family, address):
            return
        with socket.socket(family, socket.SOCK_STREAM) as upstream:
            try:
                server.attach(upstream)
                upstream.settimeout(3)
                upstream.connect(address)
                client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                peers = {client: upstream, upstream: client}
                while True:
                    readable, _, _ = select.select(list(peers), [], [])
                    for source in readable:
                        data = source.recv(65536)
                        if not data:
                            return
                        peers[source].sendall(data)
            finally:
                server.drop(upstream)


def peer_pid(conn) -> int:
    """Obtain the fixture client's identity from the kernel, never its request."""
    if sys.platform == "darwin":
        return conn.getsockopt(0, 2)  # SOL_LOCAL, LOCAL_PEERPID
    return struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]


class SyntheticBroker:
    """A synthetic socket backend scoped to one owned, unreaped fixture process."""

    def __init__(self, path, credential):
        self._provider = None
        self._registered = threading.Event()
        self._credential = credential
        self._path = path
        self._server = LocalServer(str(path), self._serve, unix=True)

    def own(self, provider):
        """Publish the unreaped child identity before answering a queued auth request."""
        self._provider = provider
        self._registered.set()

    def _serve(self, conn, _):
        if (
            conn.recv(1) != b"?" or not self._registered.wait(3)
            or peer_pid(conn) != self._provider.pid
        ):
            return
        # A concurrent reap could allow PID reuse. The fixture owner reaps only
        # after revoking this server.
        conn.sendall(self._credential)

    def close(self):
        closed = self._server.close()
        self._path.unlink(missing_ok=True)
        return closed


def watch_exit(pid):
    """Watch a cooperative fixture identity while its startup barrier holds it alive."""
    if hasattr(os, "pidfd_open"):
        fd = os.pidfd_open(pid)
        return lambda timeout: wait_exit_fd(fd, timeout)
    queue = select.kqueue()
    event = select.kevent(
        pid, filter=select.KQ_FILTER_PROC, flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT,
    )
    try:
        queue.control([event], 0, 0)
    except OSError:
        queue.close()
        raise

    def wait(timeout):
        with closing(queue):
            events = queue.control(None, 1, timeout)
            return len(events) == 1 and bool(events[0].fflags & select.KQ_NOTE_EXIT)

    return wait


def wait_exit_fd(fd, timeout):
    try:
        return bool(select.select([fd], [], [], timeout)[0])
    finally:
        os.close(fd)


def settle_fixture(liveness, deadline, broker, proxy, stop):
    """Revoke on supervisor pipe EOF or deadline, then prove fixture process exit."""
    remaining = max(0, deadline - time.time())
    try:
        with liveness:
            select.select([liveness], [], [], remaining)
    finally:
        # A failed wait or revocation cannot skip descendant termination.
        try:
            try:
                auth_closed = broker.close()
            finally:
                proxy_closed = proxy.close()
        finally:
            stopped = stop()
    return stopped and auth_closed and proxy_closed
