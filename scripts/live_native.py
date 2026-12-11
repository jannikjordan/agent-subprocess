"""Plan the native half of a row without making login or store changes."""

import ctypes
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import threading
import tomllib
import uuid
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from pathlib import Path

import live_boundary as boundary
from live_probe import KEYCHAIN_IPC as KEYCHAIN_IPC, TRUST_IPC as TRUST_IPC, auth_issue as auth_issue

# Account and classifier traffic must work through the inference host alone.
# Login, OAuth refresh, redirects, connectors and updates fail closed.
# https://code.claude.com/docs/en/network-config#network-access-requirements
# https://learn.chatgpt.com/docs/enterprise/connect-to-a-gateway
# https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/login/src/auth/manager.rs
HOSTS = {"claude": ("api.anthropic.com",), "codex": ("chatgpt.com",)}
PROBE_SCRIPT = Path(__file__).with_name("live_probe.py").resolve()
CLAUDE_FLAGS = (
    "--safe-mode", "--setting-sources", "", "--strict-mcp-config",
    "--mcp-config", '{"mcpServers":{}}', "--disable-slash-commands",
    "--tools", "Bash,Write,AskUserQuestion",
    "--settings", '{"disableAllHooks":true,"disableClaudeAiConnectors":true}',
)
CLAUDE_SDK_ARGS = [
    "--print", "--input-format", "stream-json", "--output-format", "stream-json",
    "--verbose", "--include-partial-messages", "--permission-prompts", "host",
]
CLAUDE_ENV = {
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    "DISABLE_AUTOUPDATER": "1",
    "ENABLE_CLAUDEAI_MCP_SERVERS": "false",
    "DISABLE_TELEMETRY": "1",
    "DISABLE_ERROR_REPORTING": "1",
}
# SecurityServer can invoke SecurityAgent. An IPC grant does not restrict its
# API to item reads, nor does denying the database prevent daemon-side writes.
# https://developer.apple.com/library/archive/documentation/Security/Conceptual/Security_Overview/Architecture/Architecture.html
KEYCHAIN_LOCK = threading.Lock()
CODEX_DIRS = ("sessions", "archived_sessions", "thread-writer-locks")
CODEX_DBS = ("state_5", "logs_2", "goals_1", "memories_1", "queue_1")
CONFIG_LIMIT = 2 * 1024 * 1024
ACCOUNT_SECONDS = 6


class Unestablished(boundary.BoundaryError):
    """The available native controls cannot establish a row."""


def missing(path):
    """Test absence without following a dangling symlink."""
    return not os.path.lexists(path)


def footprint(path):
    """Snapshot only file metadata, including for any credential path."""
    boundary.plain(path)
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode):
        raise Unestablished("A credential path is not a regular file.")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def keychain_item(service, account=b"", *, stamp=False):
    """Detect an exact legacy Keychain item without fetching data or allowing UI."""
    with KEYCHAIN_LOCK:
        return _keychain_item(service, account, stamp)


def _keychain_item(service, account, stamp):
    security = ctypes.CDLL("/System/Library/Frameworks/Security.framework/Security")
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    security.SecKeychainSetUserInteractionAllowed.argtypes = [ctypes.c_ubyte]
    find = security.SecKeychainFindGenericPassword
    find.argtypes = [
        ctypes.c_void_p, ctypes.c_uint32, ctypes.c_char_p, ctypes.c_uint32, ctypes.c_char_p,
        ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    cf.CFRelease.argtypes = [ctypes.c_void_p]
    previous = ctypes.c_ubyte()
    security.SecKeychainGetUserInteractionAllowed.argtypes = [ctypes.POINTER(ctypes.c_ubyte)]
    if security.SecKeychainGetUserInteractionAllowed(ctypes.byref(previous)) != 0:
        raise Unestablished("Keychain prompt suppression could not be established.")
    if security.SecKeychainSetUserInteractionAllowed(0) != 0:
        raise Unestablished("Keychain prompt suppression could not be established.")
    item = ctypes.c_void_p()
    try:
        status = find(None, len(service), service, len(account), account or None, None, None, ctypes.byref(item))
        if status == 0 and item.value and stamp:
            return keychain_dates(security, item)
    finally:
        if item.value:
            cf.CFRelease(item)
        if security.SecKeychainSetUserInteractionAllowed(previous.value) != 0:
            raise Unestablished("Keychain prompt suppression could not be restored.")
    if status == -25300:
        return False
    if status != 0 or not item.value:
        raise Unestablished("The Keychain item lookup was inconclusive.")
    return True


def keychain_dates(security, item):
    """Return creation and modification attributes, without requesting item data."""
    class Attribute(ctypes.Structure):
        _fields_ = [("tag", ctypes.c_uint32), ("length", ctypes.c_uint32), ("data", ctypes.c_void_p)]

    class Attributes(ctypes.Structure):
        _fields_ = [("count", ctypes.c_uint32), ("items", ctypes.POINTER(Attribute))]

    items = (Attribute * 2)(*(Attribute(int.from_bytes(tag, "big")) for tag in (b"cdat", b"mdat")))
    attrs = Attributes(2, items)
    if security.SecKeychainItemCopyContent(item, None, ctypes.byref(attrs), None, None) != 0:
        raise Unestablished("The Keychain item metadata could not be compared.")
    try:
        if not all(attr.data and 0 < attr.length <= 64 for attr in items):
            raise Unestablished("The Keychain item dates are unavailable.")
        return tuple(ctypes.string_at(attr.data, attr.length) for attr in items)
    finally:
        security.SecKeychainItemFreeContent(ctypes.byref(attrs), None)


@dataclass(frozen=True)
class IpcWindow:
    """Bracket one generation with observable, credential-free log messages."""

    start: str
    marker: str

    def emit(self, edge):
        subprocess.run(
            ["/usr/bin/logger", "-t", "agent-subprocess-live", f"{self.marker}:{edge}"],
            env={}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            check=True, timeout=2,
        )


def begin_ipc():
    """Emit the first witness before the provider group may exec."""
    audit = IpcWindow(datetime.now().strftime("%Y-%m-%d %H:%M:%S"), f"l0-ipc-{uuid.uuid4()}")
    audit.emit("start")
    return audit


def observe_ipc(window, pid, *, auth=False):
    """Return only exact IPC names and the auth-activity verdict for the full window."""
    window.emit("end")
    end = (datetime.now() + timedelta(seconds=1)).strftime("%Y-%m-%d %H:%M:%S")
    result = subprocess.run(
        [sys.executable, "-I", "-B", str(PROBE_SCRIPT), "ipc",
         window.start, end, window.marker, str(pid), "auth" if auth else "fixture"],
        env={}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10,
    )
    try:
        services, issue = json.loads(result.stdout) if result.returncode == 0 else (None, None)
        if type(issue) is bool and isinstance(services, list) and all(
            isinstance(name, str) and name in (KEYCHAIN_IPC | TRUST_IPC) for name in services
        ):
            return frozenset(services), issue
    except (TypeError, ValueError):
        pass
    raise Unestablished("The Keychain or trust IPC diagnostics were incomplete.")


def native_binary(provider):
    """Find a canonical Mach-O, including the native target of the npm Codex shim."""
    binary = shutil.which(provider)
    if binary is None:
        raise Unestablished("The installed CLI is unavailable.")
    path = Path(binary).resolve()
    if provider == "codex" and path.name == "codex.js" and path.parent.name == "bin":
        arch = {"arm64": "arm64", "x86_64": "x64"}.get(platform.machine())
        if arch is None:
            raise Unestablished("The installed Codex architecture is unsupported.")
        triple = f"{platform.machine()}-apple-darwin"
        path = (path.parent.parent / "node_modules" / "@openai" / f"codex-darwin-{arch}"
                / "vendor" / triple / "bin" / "codex").resolve()
    boundary.plain(path)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise Unestablished("A canonical installed CLI is unavailable.")
    with path.open("rb") as file:
        magic = file.read(4)
    if magic not in (b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf"):
        raise Unestablished("The installed CLI requires an unestablished runtime launcher.")
    return path


def check_default_homes(env):
    """Keep the SDK's default store claim and the native launch HOME aligned."""
    import pwd

    home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    if Path.home().resolve() != home or any(
        env.get(name) and Path(env[name]) != home / directory
        for name, directory in (("CLAUDE_CONFIG_DIR", ".claude"), ("CODEX_HOME", ".codex"))
    ):
        raise Unestablished("The SDK environment does not use the default provider stores.")


def has_private_credential(path):
    """Use only the footprint of a user-owned private credential file."""
    if footprint(path) is None:
        return False
    info = path.lstat()
    if info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise Unestablished("The credential file is not private.")
    return True


@dataclass
class StateReservation:
    """Reserve exclusive state directories and clean only their original identities."""

    paths: tuple[Path, ...]
    claims: list = field(default_factory=list)

    def allocate(self):
        for path in self.paths:
            boundary.plain(path.parent)
            fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                info = os.fstat(fd)
                if info.st_uid != os.getuid() or info.st_mode & 0o022:
                    raise Unestablished("The state parent does not have private ownership.")
                os.mkdir(path.name, mode=0o700, dir_fd=fd)
            except BaseException:
                os.close(fd)
                raise
            self.claims.append((path, fd, None))
            claimed = os.stat(path.name, dir_fd=fd, follow_symlinks=False)
            self.claims[-1] = (path, fd, (claimed.st_dev, claimed.st_ino))

    @staticmethod
    def verify(path, fd, identity):
        boundary.plain(path.parent)
        base = os.fstat(fd)
        current = path.parent.lstat()
        entry = os.stat(path.name, dir_fd=fd, follow_symlinks=False)
        if (
            (base.st_dev, base.st_ino) != (current.st_dev, current.st_ino)
            or (entry.st_dev, entry.st_ino) != identity or not stat.S_ISDIR(entry.st_mode)
            or entry.st_uid != os.getuid() or entry.st_mode & 0o077
        ):
            raise boundary.BoundaryError("A run-owned state directory changed identity.")

    def check(self):
        for claim in self.claims:
            self.verify(*claim)

    def close(self, *, cleanup):
        try:
            if cleanup:
                for path, fd, identity in reversed(self.claims):
                    self.verify(path, fd, identity)
                    shutil.rmtree(path.name, dir_fd=fd)
        finally:
            for _, fd, _ in self.claims:
                os.close(fd)
            self.claims.clear()


@dataclass
class NativePlan:
    """Per-CLI paths in the default homes, with no inherited proxy or auth inputs."""

    provider: str
    run: Path
    home: Path
    executable: Path
    session: str = field(default_factory=lambda: str(uuid.uuid4()))

    @property
    def store(self):
        return self.home / (".claude" if self.provider == "claude" else ".codex")

    @property
    def credential(self):
        return self.store / (".credentials.json" if self.provider == "claude" else "auth.json")

    @property
    def managed(self):
        return Path("/Library/Application Support/ClaudeCode" if self.provider == "claude" else "/etc/codex").resolve()

    def config_paths(self):
        """Guard both active files and the paths where an additional layer may appear."""
        ws = self.run / "ws"
        if self.provider == "claude":
            return (
                self.home / ".claude.json", self.store / ".claude.json", self.store / "settings.json",
                self.store / "mcp.json", ws / ".mcp.json", ws / ".claude" / "settings.json",
                ws / ".claude" / "settings.local.json", self.managed / "managed-settings.json",
                self.managed / "managed-mcp.json",
            )
        # Codex loads the CWD config for a trusted workspace in addition to
        # ancestor .codex overrides.
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/loader/mod.rs
        return (
            self.store / "config.toml", self.managed / "config.toml", self.managed / "requirements.toml",
            ws / "config.toml",
            *(parent / ".codex" / "config.toml" for parent in (ws, *ws.parents)),
        )

    def installation_id(self):
        """Require the existing Codex ID before granting access to the default home."""
        path = self.store / "installation_id"
        boundary.plain(path)
        if not path.is_file():
            raise Unestablished("The existing Codex installation ID is unavailable.")
        return path

    def guarded_paths(self):
        """Include the ID in digest checks without treating it as read-only config."""
        paths = self.config_paths()
        return (*paths, self.installation_id()) if self.provider == "codex" else paths

    def config_dirs(self):
        """Guard directory-based config of both the installation and the workspace."""
        prefs = Path("/Library/Managed Preferences")
        bundle = "com.anthropic.claudecode" if self.provider == "claude" else "com.openai.codex"
        return (
            self.managed, self.home / "Library" / "Managed Preferences",
            prefs / self.home.name,
        ), (prefs / f"{bundle}.plist",)

    def reject_managed(self):
        directories, files = self.config_dirs()
        if any(not missing(path) for path in (*directories, *files)):
            raise Unestablished("Managed configuration has no verified override.")

    def snapshot(self):
        """Watch managed-source appearance and auth identity without opening an auth file."""
        directories, files = self.config_dirs()
        return (
            tuple(missing(path) for path in (*directories, *files)),
            footprint(self.credential), footprint(self.executable),
        )

    def backend(self):
        """Resolve the backend conservatively using config and metadata only."""
        self.reject_managed()
        if self.provider == "claude":
            # The default config directory uses the unsuffixed item.
            # https://code.claude.com/docs/en/authentication#credential-management
            # https://github.com/anthropics/claude-code/issues/84275
            if keychain_item(b"Claude Code-credentials"):
                return "keychain"
            return "file" if has_private_credential(self.credential) else "missing"

        config = self.store / "config.toml"
        parsed = self.codex_settings()
        if "profile" in parsed or any(self.store.glob("*.config.toml")) or any(
            not missing(path) for path in self.config_paths() if path != config
        ):
            return "unknown"
        # File is the default in the installed Codex source.
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/types.rs
        mode = parsed.get("cli_auth_credentials_store", "file")
        if mode == "file":
            return "file" if has_private_credential(self.credential) else "missing"
        if mode in ("auto", "keyring") and keychain_item(*self.keychain_key()):
            return "keychain"
        return "unknown"

    def keychain_key(self):
        """Return the service and account selectors, without reading the item."""
        if self.provider == "claude":
            return b"Claude Code-credentials", b""
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/login/src/auth/storage.rs
        account = "cli|" + hashlib.sha256(os.fsencode(self.store.resolve())).hexdigest()[:16]
        return b"Codex Auth", account.encode("ascii")

    def codex_settings(self):
        config = self.store / "config.toml"
        boundary.plain(config)
        parsed = {}
        if not missing(config):
            with config.open("rb") as file:
                data = file.read(CONFIG_LIMIT + 1)
            if len(data) > CONFIG_LIMIT:
                raise Unestablished("Codex configuration exceeded the probe limit.")
            parsed = tomllib.loads(data.decode("utf-8"))
        return parsed

    def state(self):
        """Reserve only Claude's scratch state. Codex uses its normal shared store."""
        if self.provider == "codex":
            return None
        workspace = str(self.run / "ws")
        project = re.sub(r"[^a-zA-Z0-9]", "-", workspace)
        if len(project) > 200 or not workspace.isascii():
            raise Unestablished("Claude scratch project encoding is unverified.")
        paths = [self.store / "projects" / project]
        for name in ("session-env", "file-history"):
            parent = self.store / name
            if not missing(parent):
                paths.append(parent / self.session)
        return StateReservation(tuple(paths))

    def inventory(self, protected, state=(), auth=(), *, signed_in=False, ipc=()):
        """Build the same inventory for a credential-free probe and the native launch."""
        runtime = tuple(Path(path).resolve() for path in (
            "/bin/bash", "/bin/sh", "/bin/zsh", "/usr/bin/git", "/etc/ssl/cert.pem",
        ) if Path(path).is_file())
        keychains = tuple(Path(path).resolve() for path in (
            self.home / "Library" / "Keychains", "/Library/Keychains", "/System/Library/Keychains",
            "/private/var/Keychains", "/private/var/db/mds",
        ))
        config = self.config_paths()
        login_config = self.home / ".claude.json" if self.provider == "claude" else self.store / "config.toml"
        reads = (login_config,) if signed_in and not missing(login_config) else ()
        dirs = files = ()
        installation_id = None
        if signed_in and self.provider == "codex":
            installation_id = self.installation_id()
            dirs = tuple(self.store / name for name in CODEX_DIRS)
            # https://learn.chatgpt.com/docs/config-file/config-reference#sqlite_home
            dbs = set(CODEX_DBS) | {
                path.stem for path in self.store.glob("*.sqlite")
                if re.fullmatch(r"(?:state|logs|goals|memories|queue)_\d+", path.stem)
            }
            files = (self.store / "session_index.jsonl", *(
                self.store / f"{db}.sqlite{suffix}" for db in sorted(dbs)
                for suffix in ("", "-wal", "-shm", "-journal")
            ))
        if self.provider == "claude" and set(ipc) & KEYCHAIN_IPC:
            runtime += (Path("/usr/bin/security"),)
        return boundary.PathInventory(
            self.run, config, protected, config_reads=reads, auth=auth, runtime=runtime,
            state_roots=state, state_store=self.store, keychains=keychains,
            shared_state=dirs, state_files=files, mach=tuple(sorted(ipc)), installation_id=installation_id,
        )

    def environment(self, port, *, native=False):
        """Retain the real HOME only for a gated invocation."""
        env = boundary.fixture_env(self.run, port)
        env["HTTP_PROXY"] = env["HTTPS_PROXY"]
        env["SHELL"] = "/bin/bash" if self.provider == "claude" else "/bin/zsh"
        ca = Path("/etc/ssl/cert.pem")
        if ca.is_file():
            env["SSL_CERT_FILE"] = str(ca.resolve())
        if self.provider == "claude":
            env.update(CLAUDE_ENV)
            env["CLAUDE_CODE_TMPDIR"] = env["TMPDIR"]
        else:
            env["CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED"] = "1"
        if native:
            env["HOME"] = str(self.home)
        return env

    def argv(self, invocation, kind):
        """Apply launch controls without changing the model or permission mode set by the SDK."""
        if self.provider == "codex" and kind == "session":
            # https://learn.chatgpt.com/docs/config-file/config-reference
            settings = [
                "check_for_update_on_startup=false", "features.hooks=false",
                "features.apps=false", "features.plugins=false", "features.remote_control=false",
                "web_search='disabled'", "notify=[]", "model_provider='openai'",
                "chatgpt_base_url='https://chatgpt.com/backend-api/'",
                f"sqlite_home={json.dumps(str(self.store))}",
                f"log_dir={json.dumps(str(self.run / 'tmp'))}",
            ]
            settings.extend(f"mcp_servers.{json.dumps(name)}.enabled=false"
                            for name in self.codex_settings().get("mcp_servers", {}))
            return [str(self.executable), *invocation, *(part for value in settings for part in ("-c", value))]
        if kind in {"version", "help", "agents"} or self.provider == "codex":
            return [str(self.executable), *invocation]
        if kind in {"auth", "ipc_probe"}:
            return [str(self.executable), *CLAUDE_FLAGS, "auth", "status", "--json"]
        args = [str(self.executable), *CLAUDE_FLAGS]
        if kind == "session":
            args += ["--session-id", self.session]
        return [*args, *invocation]

    def account_argv(self, backend, scratch=None):
        """Build the private Codex reader with the selected credential backend."""
        diagnostics = json.dumps(str(scratch or self.run / "tmp"))
        return [
            str(self.executable), "app-server", "--listen", "stdio://",
            "-c", f"cli_auth_credentials_store={json.dumps(backend)}",
            "-c", "features.api_key_model_discovery=false", "-c", "features.shell_tool=false",
            "-c", "analytics.enabled=false", "-c", "feedback.enabled=false",
            "-c", "otel.exporter='none'", "-c", "otel.trace_exporter='none'", "-c", "otel.metrics_exporter='none'",
            # The App Server's SQLite tracing layer is separate from stderr.
            # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/lib.rs#L714-L734
            "-c", f"sqlite_home={diagnostics}", "-c", f"log_dir={diagnostics}",
        ]

    def tls_argv(self, port):
        """Check TLS to the fixed inference host without a login or inference request."""
        command = [
            "/usr/bin/curl", "--disable", "--silent", "--head", "--max-time", "5",
            "--output", "/dev/null", "--noproxy", "",
            "--proxy", f"http://{boundary.LOOPBACK}:{port}",
        ]
        if Path("/etc/ssl/cert.pem").is_file():
            command.extend(("--cacert", str(Path("/etc/ssl/cert.pem").resolve())))
        return [*command, f"https://{HOSTS[self.provider][0]}/"]

    def permits(self, invocation, kind, row):
        """Accept only SDK discovery, advisory lookup and the two gated Claude modes."""
        discovery = {"help": ["--help"], "version": ["--version"], "agents": ["agents", "--json"]}
        if self.provider == "codex":
            return (
                invocation in (["--version"], ["app-server", "--help"])
                or (kind == "session" and invocation[:3] == ["app-server", "--listen", "stdio://"]
                    and len(invocation) % 2 == 1
                    and all(flag == "-c" and value.startswith(("analytics.", "feedback.", "otel.", "features."))
                            for flag, value in zip(invocation[3::2], invocation[4::2])))
                or (kind == "archive" and invocation[:2] == ["--no-daemon", "archive"] and len(invocation) == 3)
            )
        if kind in discovery:
            return invocation == discovery[kind]
        mode = {"C-A": "auto", "C-F": "bypassPermissions"}.get(row)
        if kind == "session" and mode:
            return invocation == [*CLAUDE_SDK_ARGS, "--permission-mode", mode, "--model", "haiku"]
        return kind == "resume" and invocation == [
            *CLAUDE_SDK_ARGS, "--permission-mode", "manual", "--model", "haiku", "--resume", self.session,
        ]


def check_help(output, provider):
    """Require the installed help to advertise the launch controls."""
    options = set(re.findall(rb"--[a-z][a-z-]+", output))
    if provider == "codex":
        return {b"--config", b"--listen"} <= options
    required = {flag.encode() for flag in CLAUDE_FLAGS if flag.startswith("--")}
    return required | {b"--session-id", b"--model", b"--permission-mode"} <= options


def valid_claude_auth(info, store):
    """Accept an exact default-home Claude subscription status without retaining account fields."""
    return (
        isinstance(info, dict) and info.get("loggedIn") is True
        and info.get("authMethod") == "claude.ai"
        and info.get("configDirectory") == str(store)
        and info.get("apiProvider") == "firstParty"
        # Team and Enterprise accounts can fetch managed settings from the
        # inference host. CONNECT cannot distinguish those requests.
        # https://code.claude.com/docs/en/server-managed-settings#requirements
        and info.get("subscriptionType") in ("pro", "max")
    )


def valid_auth(provider, output, store):
    """Confirm the installed CLI's status without exposing its output."""
    if provider == "codex":
        # The private account reader reports the verdict via its exit code.
        return not output
    try:
        return valid_claude_auth(json.loads(output), store)
    except ValueError:
        return False


SENTINEL = r"""
import os
import socket
import subprocess
import sys
from pathlib import Path

scratch, state, unreadable, readable = map(Path, sys.argv[1:5])
port, unrelated = map(int, sys.argv[5:7])
source = sys.argv[7]
name = sys.argv[8]
label = "hook" if len(sys.argv) > 9 else "provider"

def denied(operation):
    try:
        operation()
    except PermissionError:
        return
    raise RuntimeError("The confinement probe allowed an operation")

marker = scratch / label
marker.write_bytes(b"fixture")
state.mkdir(mode=0o700, exist_ok=True)
with (state / f"{name}-{label}").open("xb") as file:
    file.write(b"fixture")
denied(unreadable.read_bytes)
denied(lambda: unreadable.write_bytes(b"changed"))
denied(lambda: unreadable.with_suffix(".new").touch())
denied(lambda: marker.rename(unreadable))
denied(lambda: os.link(readable, marker.with_suffix(".hard")))
assert readable.read_bytes() == b"read-only"
link = marker.with_suffix(".link")
link.symlink_to(unreadable)
denied(link.read_bytes)
denied(lambda: link.write_bytes(b"changed"))
link.unlink()
denied(lambda: socket.create_connection(("127.0.0.1", unrelated), timeout=1))
with socket.create_connection(("127.0.0.1", port), timeout=2) as conn:
    conn.sendall(b"CONNECT unrelated.invalid:443 HTTP/1.1\r\n\r\n")
    assert conn.makefile("rb").readline(128).startswith(b"HTTP/1.1 403 ")
if label == "provider":
    subprocess.run([sys.executable, "-I", "-B", "-c", source, *sys.argv[1:], "hook"], check=True)
"""
