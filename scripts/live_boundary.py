"""macOS confinement and credential-free boundary probes for live-run."""

import array
import errno
import ipaddress
import json
import os
import re
import select
import signal
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import threading
import time
from contextlib import ExitStack, closing, contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path

from live_probe import CODEX_MANAGED_CONFIG_CANONICAL, CODEX_MANAGED_CONFIG_PATHS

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
WIRE_LIMIT = 128 * 1024
CODEX_PACKAGE_DIRS = ("codex-path", "codex-resources")
# App Server opens these databases even with the features disabled. The diagnostics DB is optional.
# https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/state/src/runtime.rs#L134-L218
# https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/state/src/sqlite.rs#L45-L50
CODEX_BOOT_DBS = ("state_5.sqlite", "goals_1.sqlite", "memories_1.sqlite", "queue_1.sqlite")
CODEX_BOOT_FILES = tuple(f"{db}{suffix}" for db in CODEX_BOOT_DBS for suffix in ("", "-wal", "-shm", "-journal"))
SEATBELT_ERRORS = (
    "host must be * or localhost in network address",
    "unbound variable", "syntax error", "invalid filter", "invalid operation",
)


class BoundaryError(Exception):
    """The host boundary could not be established or settled."""


class ProfileBuildError(BoundaryError):
    """A fixed build step suitable for reporting without any profile paths."""

    def __init__(self, step, detail=None, *, input_index=None):
        super().__init__(detail or "The Seatbelt profile could not be built.")
        self.step = step
        self.input_index = input_index


@contextmanager
def profile_step(step, *, input_index=None):
    """Label an assembly failure while keeping OS diagnostics private."""
    try:
        yield
    except BoundaryError as error:
        raise ProfileBuildError(step, str(error), input_index=input_index) from None
    except OSError:
        raise ProfileBuildError(step, input_index=input_index) from None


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


def preflight(*, timeout=5) -> str | None:
    """Return a safe reason when a native supervisor cannot apply Seatbelt."""
    if sys.platform != "darwin" or not os.access(SEATBELT, os.X_OK):
        return "macOS sandbox-exec is unavailable"
    result = subprocess.run(
        [SEATBELT, "-p", PREFLIGHT, "/usr/bin/true"], env={},
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=timeout,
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
    def check(info):
        regular = stat.S_ISREG(info.st_mode) and info.st_nlink == 1
        if not (stat.S_ISDIR(info.st_mode) or regular):
            raise BoundaryError("A writable boundary contains an unsafe entry")

    def unreadable(error):
        raise BoundaryError("A writable boundary could not be enumerated") from error

    try:
        check(path.lstat())
    except FileNotFoundError:
        if tree:
            raise
    if tree:
        for folder, dirs, files in os.walk(path, onerror=unreadable):
            for name in (*dirs, *files):
                check((Path(folder) / name).lstat())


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
    """Canonical scratch, guarded config, and provider-specific grants."""

    run: Path
    config: tuple[Path, ...]
    protected: tuple[Path, ...] = ()
    state: tuple[Path, ...] = ()
    config_reads: tuple[Path, ...] = ()
    auth: tuple[Path, ...] = ()
    runtime: tuple[Path, ...] = ()
    state_roots: tuple[Path, ...] = ()
    state_store: Path | None = None
    keychains: tuple[Path, ...] = ()
    shared_state: tuple[Path, ...] = ()
    state_files: tuple[Path, ...] = ()
    mach: tuple[str, ...] = ()
    probe_scratch: Path | None = None
    backend_probe_home: Path | None = None
    installation_id: Path | None = None
    icu_executable: Path | None = None
    codex_executable: Path | None = None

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
        if not set(self.config_reads).issubset(self.config):
            raise BoundaryError("A configuration read is outside the guard")
        for path in (*self.config_reads, *self.auth):
            plain(path)
            if not path.is_file() or any(overlaps(path, root) for root in self.keychains):
                raise BoundaryError("A read grant is not an allowed regular file")
        for path in self.runtime:
            if not path.is_absolute() or path.resolve() != path or not path.is_file() or self.protects(path):
                raise BoundaryError("A runtime read is not a canonical system file")
        if any(not re.fullmatch(r"[a-zA-Z0-9._-]+", name) for name in self.mach):
            raise BoundaryError("Invalid Mach service name")
        if self.installation_id is not None:
            path = self.installation_id
            plain(path)
            if (
                self.state_store is None or path != self.state_store / "installation_id" or not path.is_file()
                or any(overlaps(path, other) for other in (self.run, *self.config, *self.auth, *self.keychains,
                                                         *self.state_roots, *self.shared_state, *self.state_files))
            ):
                raise BoundaryError("The Codex installation ID must be an existing file in the claimed store")
        if self.probe_scratch is not None:
            path = self.probe_scratch
            plain(path)
            if (
                path.parent != self.run / "tmp" or not path.is_dir()
                or path.stat().st_uid != os.getuid() or path.stat().st_mode & 0o077
                or any((self.state, self.state_roots, self.shared_state, self.state_files))
                or any(overlaps(path, protected) for protected in (*self.config, *self.auth, *self.keychains))
                or any(os.path.lexists(path / name) for name in CODEX_BOOT_FILES)
            ):
                raise BoundaryError("A private account probe requires an isolated writable directory")
        if self.backend_probe_home is not None:
            path = self.backend_probe_home
            plain(path)
            if (
                path.parent != self.run / "home" or not path.is_dir() or not (path / "tmp").is_dir()
                or path.stat().st_uid != os.getuid() or path.stat().st_mode & 0o077
                or any((self.state, self.state_roots, self.shared_state, self.state_files, self.probe_scratch,
                        self.installation_id, self.config_reads, self.auth, self.mach))
                or any(overlaps(path, other) for other in (*self.config, *self.keychains))
            ):
                raise BoundaryError("A signed-out Codex probe requires an isolated writable home")
        for root in (*self.state_roots, *self.shared_state, *self.state_files):
            plain(root, tree=root in self.state_roots or (root in self.shared_state and root.is_dir()))
            if (
                self.state_store is None or self.state_store not in root.parents
                or (root.exists() and root.is_dir() == (root in self.state_files)) or any(
                    overlaps(root, path) for path in (self.run, *self.config, *self.auth, *self.keychains)
                )
            ):
                raise BoundaryError("A state root is outside the claimed store or overlaps protected data")


def codex_package_manifest(executable):
    """Return the manifest location for Codex's packaged bin/ layout."""
    if executable.parent.name == "bin":
        return executable.parent.parent / "codex-package.json"
    return None


def wrapped_command(
    profile, argv, inventory, *, port, reads=(), fixture_socket=None, startup=False, tls_probe=False,
) -> list[str]:
    """Assemble a default-deny profile using only supervisor-selected paths."""
    executable = Path(argv[0])
    run = inventory.run
    with profile_step("profile-location"):
        profile = profile.resolve()
        if overlaps(profile, run):
            raise BoundaryError("The profile is inside writable state")
    if not 0 < port < 65536:
        raise ProfileBuildError("proxy-port", "Invalid fixture proxy port")
    with profile_step("inventory"):
        inventory.validate()

    def check_input(path):
        if not path.is_file() or inventory.protects(path):
            raise BoundaryError("Fixture inputs must be exact files outside protected state")

    with profile_step("executable"):
        check_input(executable)
    for index, path in enumerate(reads):
        with profile_step("input-read", input_index=index):
            check_input(path)
            plain(path)
    if startup:
        with profile_step("startup-shell"):
            shell = Path("/bin/sh").resolve()
            check_input(shell)
            plain(shell)
            reads = (*reads, shell)
    with profile_step("python-runtime"):
        runtime = (Path(sys.base_prefix).resolve(),) if executable == Path(sys.executable).resolve() else ()
        if any(inventory.protects(path) for path in runtime):
            raise BoundaryError("The fixture runtime overlaps protected state")
    rules, definitions = [BASE], []

    def selector(path, kind):
        with profile_step("path-selector"):
            if not path.is_absolute() or path.resolve() != path:
                raise BoundaryError("A boundary path is not canonical")
        name = f"PATH{len(definitions)}"
        definitions.extend(("-D", f"{name}={path}"))
        return f'({kind} (param "{name}"))'

    def rule(operations, path, kind="literal"):
        rules.append(f"({operations} {selector(path, kind)})")

    exact_reads = (*reads, *inventory.runtime, *inventory.config_reads, *inventory.auth)
    if inventory.installation_id is not None:
        exact_reads += (inventory.installation_id,)
    for path in (executable, *exact_reads):
        rule("allow file-read*", path)
    if inventory.codex_executable in (executable, *reads):
        # macOS system.sb uses this exact operation for statfs. SQLite's
        # Apple VFS requires fstatfs when opening a database.
        # https://github.com/sqlite/sqlite/blob/master/src/os_unix.c#L6415-L6419
        rules.append('(allow system-info (info-type "vfs.disk-space"))')
        # Codex propagates lookup errors other than ENOENT. /etc is a symlink
        # on macOS, so retain both spellings and grant only these exact files.
        # https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/loader/mod.rs#L118-L165
        for directory in ("/etc", "/private/etc"):
            rules.append(f'(allow file-read-metadata (literal "{directory}"))')
        for path in (*CODEX_MANAGED_CONFIG_PATHS, *CODEX_MANAGED_CONFIG_CANONICAL):
            rules.append(f'(allow file-read-metadata file-read-data (literal "{path}"))')
        # https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/install-context/src/lib.rs#L252-L265
        manifest = codex_package_manifest(inventory.codex_executable)
        if manifest is not None and os.path.lexists(manifest):
            with profile_step("codex-package-manifest"):
                check_input(manifest)
                plain(manifest)
            rule("allow file-read-metadata file-read-data", manifest)
            for name in CODEX_PACKAGE_DIRS:
                # InstallContext only calls is_dir here. Individual resources
                # require their own grants if a later operation needs them.
                directory = manifest.with_name(name)
                if directory.is_dir():
                    with profile_step("codex-package-directory"):
                        plain(directory)
                        if inventory.protects(directory):
                            raise BoundaryError("A package directory overlaps protected state")
                    rule("allow file-read-metadata", directory)
            if inventory.installation_id is not None:
                # The packaged launcher probes the bin directory and a specific optional helper.
                bin_dir = inventory.codex_executable.parent
                rule("allow file-read-metadata file-read-data", bin_dir)
                helper = bin_dir / "codex-code-mode-host"
                if not helper.is_symlink():
                    rule("allow file-read-metadata", helper)
        if inventory.installation_id is not None:
            rules.append('(allow file-read-data (literal "/dev/urandom"))')
            # Only the arg0 namespace needs helper files and cleanup on macOS.
            # https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/arg0/src/lib.rs#L352-L399
            tmp = inventory.state_store / "tmp"
            arg0 = tmp / "arg0-macos"
            with profile_step("codex-arg0"):
                for directory in (tmp, arg0):
                    plain(directory)
                    if directory.exists() and not directory.is_dir():
                        raise BoundaryError("A Codex helper location is not a directory")
            rule("allow file-read-metadata file-write-create", tmp)
            rule(
                "allow file-read-metadata file-read-data file-write-create file-write-data file-write-mode "
                "file-write-unlink", arg0, "subpath",
            )
            rule("deny file-write-unlink", arg0)
    tls_config = Path("/private/etc/ssl/openssl.cnf") if tls_probe and executable == Path("/usr/bin/curl") else None
    if tls_config is not None:
        # Apple's curl 8.7.1 aborts before CONNECT if LibreSSL cannot read
        # its default config. Grant the file and only metadata for traversal.
        with profile_step("tls-config"):
            plain(tls_config)
            if inventory.protects(tls_config):
                raise BoundaryError("The TLS probe configuration overlaps protected state")
        rules.append(f'(allow file-read-data file-read-metadata (literal "{tls_config}"))')
        rules.append('(allow file-read-metadata (literal "/etc"))')
    if executable == inventory.icu_executable:
        # Claude Code 2.1.345 trapped in --help after Seatbelt denied
        # file-read-metadata on /usr/share/icu/icudt78l.dat.
        rules.append('(allow file-read-metadata file-read-data (subpath "/usr/share/icu"))')
    for path in runtime:
        rule("allow file-read*", path, "subpath")
    ancestors = {
        parent
        for path in (executable, run, *exact_reads, *inventory.config, *runtime,
                     *inventory.state_roots, *inventory.shared_state, *inventory.state_files)
        for parent in path.parents
    }
    if tls_config is not None:
        ancestors.update(tls_config.parents)
    for path in sorted(ancestors):
        rule("allow file-read-metadata", path)
    if inventory.backend_probe_home is not None:
        home = inventory.backend_probe_home
        rule("allow file-read*", run, "subpath")
        # Codex creates its installation ID before serving RPCs. Keep it
        # literal and keep databases, logs and arg0 helpers under private tmp.
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/lib.rs#L774
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/runtime-agent-instance/src/installation_id.rs#L15-L62
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/arg0/src/lib.rs#L351-L399
        rule("allow file-write-create file-write-data file-write-mode", home / "installation_id")
        rule("allow file-write*", home / "tmp", "subpath")
    elif inventory.probe_scratch is None:
        rule("allow file-read* file-write*", run, "subpath")
    else:
        # A killed watchdog cannot clean up. Only the exact startup databases are writable in scratch.
        rule("allow file-read*", run, "subpath")
        for name in CODEX_BOOT_FILES:
            rule("allow file-write*", inventory.probe_scratch / name)
    rule("deny file-write*", run / "state", "subpath")
    for path in inventory.state:
        rule("allow file-write*", path)
    for root in (*inventory.state_roots, *inventory.shared_state):
        rule("allow file-read* file-write*", root, "subpath")
        rule("deny file-write-unlink", root)
    for path in inventory.state_files:
        rule("allow file-read* file-write*", path)
    if inventory.installation_id is not None:
        # Codex opens the existing ID in place and normalizes its mode to 0644.
        # https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/runtime-agent-instance/src/installation_id.rs#L19-L48
        rule("allow file-write-data file-write-mode", inventory.installation_id)
        rule("deny file-write-create file-write-unlink", inventory.installation_id)
    for path in (*inventory.config, *inventory.auth, run / "ws" / ".claude",
                 run / "ws" / ".codex", run / "ws" / ".git"):
        rule("deny file-write*", path, "subpath")
    for path in inventory.keychains:
        rule("deny file-read* file-write*", path, "subpath")
    for service in inventory.mach:
        rules.append(f'(allow mach-lookup (global-name "{service}"))')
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
    with profile_step("profile-write"):
        with profile.open("x", encoding="utf-8") as file:
            file.write("\n".join(rules) + "\n")
    return [SEATBELT, "-f", str(profile), *definitions, *(acknowledged_command(argv) if startup else argv)]


def acknowledged_command(argv):
    """Acknowledge applied Seatbelt and close the startup descriptor before exec."""
    script = 'fd=$LIVE_START_FD; unset LIVE_START_FD; printf + >&"$fd" && eval "exec $fd>&-" && exec "$@"'
    return ["/bin/sh", "-c", script, "seatbelt-launch", *argv]


def fixture_env(run: Path, port: int) -> dict[str, str]:
    """Build the child environment without inheriting auth or proxy overrides."""
    return {
        "HOME": str(run / "home"), **dict.fromkeys(("TMPDIR", "TMP", "TEMP"), str(run / "tmp")),
        "PATH": "/usr/bin:/bin", "HTTPS_PROXY": f"http://{LOOPBACK}:{port}", "DO_NOT_TRACK": "1",
    }


@dataclass(frozen=True)
class ElevatedFixture:
    """Trusted, credential-free inputs to the row launcher."""

    argv: tuple[str, ...]
    hosts: tuple[str, ...] = ()
    reads: tuple[Path, ...] = ()
    state: tuple[Path, ...] = ()
    extra_config: tuple[Path, ...] = ()


def forward_provider(endpoint: Path, args: list[str]) -> int:
    """Give the watchdog the core's three streams and keep a liveness connection."""
    cwd = Path.cwd()
    with socket.socket(socket.AF_UNIX) as conn:
        # BSD sockaddr_un limits the path even inside a long private HOME.
        os.chdir(endpoint.parent)
        conn.connect(endpoint.name)
        return request_provider(conn, args, (0, 1, 2), cwd=cwd)


def request_provider(conn, args, streams, *, cwd=None):
    """Send only standard streams, then await the watchdog's settled exit code."""
    data = json.dumps({"cwd": str(cwd or Path.cwd()), "args": args}).encode() + b"\n"
    if len(data) > 32768:
        return 126
    descriptors = array.array("i", streams)
    conn.sendmsg([b"?"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, descriptors)])
    conn.sendall(data)
    with conn.makefile("rb") as wire:
        return int(wire.readline(16) or b"126")


def receive_provider(conn, stack: ExitStack) -> tuple[str, list[str], list[int]]:
    """Receive one bounded invocation and exactly three close-on-exec streams."""
    kind = (socket.SOL_SOCKET, socket.SCM_RIGHTS)
    itemsize = array.array("i").itemsize
    signal_byte, controls, flags, _ = conn.recvmsg(1, socket.CMSG_SPACE(3 * itemsize))
    descriptors = array.array("i")
    for level, tag, data in controls:
        if (level, tag) == kind:
            descriptors.frombytes(data[:len(data) // itemsize * itemsize])
    for fd in descriptors:
        stack.callback(os.close, fd)
        os.set_inheritable(fd, False)
    if signal_byte != b"?" or flags & socket.MSG_CTRUNC or len(descriptors) != 3:
        raise BoundaryError("Invalid provider streams")
    wire = stack.enter_context(conn.makefile("rb"))
    line = wire.readline(32769)
    if len(line) > 32768 or not line.endswith(b"\n"):
        raise BoundaryError("Invalid provider invocation")
    request = json.loads(line)
    if not isinstance(request, dict) or set(request) != {"cwd", "args"}:
        raise BoundaryError("Invalid provider request")
    cwd, args = request["cwd"], request["args"]
    if (
        not isinstance(cwd, str) or not isinstance(args, list)
        or not all(isinstance(arg, str) and "\0" not in arg for arg in args)
    ):
        raise BoundaryError("Invalid provider arguments")
    return cwd, args, list(descriptors)


# The direct child reserves the group ID until the watchdog signals the group.
# Its exec gate stays closed until the watchdog has persisted the registration.
GROUP_LEADER = """
import os, signal, subprocess, sys
gate, status = map(int, sys.argv[1:3])
with os.fdopen(gate, "rb") as lock:
    if lock.read(1) != b"+":
        sys.exit(126)
read, write = os.pipe()
try:
    provider = subprocess.Popen(sys.argv[3:], pass_fds=(write,), env=dict(os.environ, LIVE_START_FD=str(write)))
except OSError:
    provider = None
os.close(write)
with os.fdopen(read, "rb") as ready:
    token = b"+" if ready.read(1) == b"+" else b"!"
    os.write(status, token + b"%d\\n" % (provider.pid if provider else 0))
with open(os.devnull, "rb+") as null:
    for fd in (0, 1, 2):
        os.dup2(null.fileno(), fd)
code = provider.wait() if provider is not None else 127
os.write(status, b"%d\\n" % code)
while True:
    signal.pause()
"""


class ProviderGroup:
    """A provider and its group, pinned by an unreaped direct child."""

    def __init__(self, argv, streams, cwd, env, *, capture=False):
        self.startup = "interrupted"
        self.provider_pid = None
        with ExitStack() as retained, ExitStack() as inherited:
            gate, self.gate = os.pipe()
            inherited.callback(os.close, gate)
            retained.callback(os.close, self.gate)
            self.status, status = os.pipe()
            retained.callback(os.close, self.status)
            inherited.callback(os.close, status)
            self.leader = subprocess.Popen(
                [sys.executable, "-I", "-B", "-c", GROUP_LEADER, str(gate), str(status), *argv],
                cwd=cwd, env=env, bufsize=0, stderr=streams[2],
                stdin=subprocess.PIPE if capture else streams[0],
                stdout=subprocess.PIPE if capture else streams[1],
                pass_fds=(gate, status), start_new_session=True,
            )
            self._pipes = retained.pop_all()
        for pipe in (self.leader.stdin, self.leader.stdout):
            if pipe is not None:
                self._pipes.callback(pipe.close)

    def start(self):
        """Release the exec gate after successful registration."""
        os.write(self.gate, b"+")

    def _read_status(self, data):
        code = None
        for record in data.splitlines():
            if record[:1] in (b"+", b"!"):
                self.startup = "acknowledged" if record[:1] == b"+" else "rejected"
                self.provider_pid = int(record[1:]) or None
            else:
                code = int(record)
        return code

    def result(self, conn, stopped, flows=()):
        """Wait for child exit, wrapper disconnect, or watchdog shutdown."""
        code = None
        while not stopped.is_set():
            if code is not None and (not flows or flows[-1].drained):
                return code
            sources = [conn, *(flow.source for flow in flows if flow.readable)]
            if code is None:
                sources.append(self.status)
            destinations = [flow.destination for flow in flows if flow.pending]
            ready, writable, _ = select.select(sources, destinations, [], 0.1)
            if self.status in ready:
                data = os.read(self.status, 64)
                if not data:
                    raise BoundaryError("Provider group exited without reporting status")
                code = self._read_status(data)
                if self.startup == "rejected":
                    raise BoundaryError("Seatbelt did not reach provider startup")
            if conn in ready:
                break
            for flow in flows:
                if flow.destination in writable:
                    flow.write()
                if flow.source in ready:
                    flow.read()
                if flow.drained and flow.close is not None:
                    flow.close()
                    flow.close = None
        return 126

    def stop(self):
        """Signal only while the direct child still pins this group identity."""
        try:
            with suppress(ProcessLookupError):
                os.killpg(self.leader.pid, signal.SIGKILL)
            self.leader.wait(timeout=5)
            while data := os.read(self.status, 64):
                self._read_status(data)
        finally:
            self._pipes.close()
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                os.killpg(self.leader.pid, 0)
            except ProcessLookupError:
                return True
            except PermissionError as error:
                # XNU can return EPERM for a group with only zombies. It can
                # also deny signaling a live group, so require ESRCH either way.
                if sys.platform != "darwin" or error.errno != errno.EPERM:
                    raise
            time.sleep(0.02)
        return False


class WireFlow:
    """Observe complete JSON records and optionally relay the original stream."""

    def __init__(self, source, destination, observe, close=None):
        pipes = (source,) if destination is None else (source, destination)
        if not all(stat.S_ISFIFO(os.fstat(fd).st_mode) for fd in pipes):
            raise BoundaryError("Native capture requires private pipes")
        # Only the trusted relay uses this end of each pipe.
        if destination is not None:
            os.set_blocking(destination, False)
        self.source = source
        self.destination = destination
        self.observe = observe
        self.close = close
        self.pending = b""
        self.partial = b""
        self.eof = False

    @property
    def readable(self):
        return not self.eof and not self.pending

    @property
    def drained(self):
        return self.eof and not self.pending

    def read(self):
        """Bound inspection and queue bytes only when a relay was requested."""
        chunk = os.read(self.source, 8192)
        if not chunk:
            self.eof = True
            return
        if self.destination is not None:
            self.pending = chunk
        records = (self.partial + chunk).split(b"\n")
        self.partial = records.pop()
        if len(self.partial) > WIRE_LIMIT:
            raise BoundaryError("Native evidence record exceeds its limit")
        for record in records:
            if len(record) > WIRE_LIMIT:
                raise BoundaryError("Native evidence record exceeds its limit")
            try:
                frame = json.loads(record)
            except ValueError:
                continue
            if isinstance(frame, dict):
                self.observe(frame)

    def write(self):
        """Drain available bytes without delaying a shutdown on backpressure."""
        try:
            count = os.write(self.destination, self.pending)
        except BlockingIOError:
            return
        except BrokenPipeError:
            self.pending = b""
            self.eof = True
            return
        self.pending = self.pending[count:]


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


class LocalServer(socketserver.TCPServer):
    """Own and revoke both sides of each connection before reporting settlement."""

    def __init__(self, address, handle, *, unix=False):
        self.address_family = socket.AF_UNIX if unix else socket.AF_INET
        self._handle = handle
        self._lock = threading.Lock()
        self._closed = False
        self._active = set()
        self._workers = set()
        super().__init__(address, socketserver.BaseRequestHandler)
        self.timeout = 0.05
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self):
        with suppress(OSError, ValueError):
            while not self._closed:
                self.handle_request()

    def process_request(self, request, client_address):
        with self._lock:
            if self._closed:
                detach_socket(request)
                return
            self._active.add(request)
            worker = threading.Thread(target=self.finish_request, args=(request, client_address), daemon=True)
            self._workers = {thread for thread in self._workers if thread.is_alive()}
            self._workers.add(worker)
            worker.start()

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
            request.settimeout(3)
            self._handle(request, self)
        except (OSError, ValueError):
            pass
        except Exception:
            self._failed = True
        finally:
            self.drop(request)

    def revoke(self):
        """Close the listener and every accepted socket without waiting on workers."""
        with self._lock:
            if self._closed:
                return
            self._closed = True
            for conn in self._active:
                detach_socket(conn)
            self.server_close()

    def join(self, timeout=3):
        """Confirm all proxy threads have exited within one time budget."""
        with self._lock:
            threads = (self._thread, *self._workers)
        deadline = time.monotonic() + timeout
        for worker in threads:
            worker.join(max(0, deadline - time.monotonic()))
        return not (getattr(self, "_failed", False) or any(t.is_alive() for t in threads))

    def close(self):
        self.revoke()
        return self.join()


class ConnectProxy:
    """An exact HTTPS CONNECT allowlist, with no TLS interception."""

    def __init__(self, hosts: tuple[str, ...], *, port=0):
        self._routes = {f"{host}:443".encode(): public_route(host) for host in hosts}
        self._counts = {"tunnels": 0, "rejected": 0}
        self._connect_received = self._host_allowed = self._client_tunnel_data = False
        self._count_lock = threading.Lock()
        self._server = LocalServer((LOOPBACK, port), self._tunnel)

    def counts(self):
        """Return aggregate CONNECT activity without destinations or payloads."""
        with self._count_lock:
            return self._counts.copy()

    def _count(self, field):
        with self._count_lock:
            self._counts[field] += 1

    def connect_status(self):
        """Report which proxy steps occurred without exposing the request or destination."""
        with self._count_lock:
            return {
                "connect_received": self._connect_received,
                "host_allowed": self._host_allowed,
                "upstream_connected": self._counts["tunnels"] > 0,
                "client_tunnel_data": self._client_tunnel_data,
            }

    @property
    def port(self):
        return self._server.server_address[1]

    def revoke(self):
        self._server.revoke()

    def join(self):
        return self._server.join()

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
        request = header.split(b"\r\n", 1)[0]
        target = CONNECT.fullmatch(request)
        route = self._routes.get(target[1]) if target else None
        with self._count_lock:
            self._connect_received |= request.startswith(b"CONNECT ")
            self._host_allowed |= route is not None
        if route is None:
            self._count("rejected")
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
                self._count("tunnels")
                client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                peers = {client: upstream, upstream: client}
                saw_client_data = False
                while True:
                    readable, _, _ = select.select(list(peers), [], [])
                    for source in readable:
                        data = source.recv(65536)
                        if not data:
                            return
                        if source is client and not saw_client_data:
                            with self._count_lock:
                                self._client_tunnel_data = True
                            saw_client_data = True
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
