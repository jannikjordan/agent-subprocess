"""Plan the native half of a row without making login or store changes."""

import ast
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
import time
import tomllib
import uuid
import warnings
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from pathlib import Path

import live_boundary as boundary
from live_probe import (
    CODEX_MANAGED_CONFIG_NAMES,
    CODEX_TRACE_ENV as CODEX_TRACE_ENV,
    DENIAL_LOG_GRACE_SECONDS,
    KEYCHAIN_IPC as KEYCHAIN_IPC,
    LOG_QUERY_SECONDS,
    SandboxDenialStream,
    TRACE_AUTH_ACTIVITY as TRACE_AUTH_ACTIVITY,
    TRACE_ERRORS as TRACE_ERRORS,
    TRACE_NO_EOF,
    TRUST_IPC as TRUST_IPC,
    auth_issue as auth_issue,
    ipc_from_events,
    valid_denial_classes,
)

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
CODEX_STATE_FILES = ("session_index.jsonl", *boundary.CODEX_BOOT_FILES)
ROLLOUT_NAME = re.compile(r"rollout-\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})\.jsonl")
CODEX_CONTROLS = (
    "check_for_update_on_startup=false", "features.hooks=false", "features.apps=false", "features.plugins=false",
    "features.remote_control=false", "features.goals=false", "features.memories=false",
    "features.background_paginated_rollout_migration=false", "features.local_thread_store_compression=false",
    "web_search='disabled'", "notify=[]", "model_provider='openai'", "chatgpt_base_url='https://chatgpt.com/backend-api/'",
    "analytics.enabled=false", "feedback.enabled=false", "otel.exporter='none'", "otel.trace_exporter='none'",
    "otel.metrics_exporter='none'", "features.api_key_model_discovery=false",
)
CONFIG_LIMIT = 2 * 1024 * 1024
ACCOUNT_SECONDS = 6
CLI_VERSION = re.compile(rb"(?:codex-cli )?(\d+\.\d+\.\d+(?:[-+][\w.-]+)?)(?: \(Claude Code\))?")


def version_token(data):
    """Keep only the installed provider's version token."""
    match = CLI_VERSION.fullmatch(data.strip())
    return match[1].decode("ascii") if match else None


class Unestablished(boundary.BoundaryError):
    """The available native controls cannot establish a row."""

    def __init__(self, reason, *, stage=None):
        super().__init__(reason)
        self.stage = stage


class RuleGate(Unestablished):
    """A fixed diagnostic from the executable rule guard."""


def missing(path):
    """Distinguish a missing path from an entry the supervisor cannot inspect."""
    try:
        path.lstat()
    except FileNotFoundError:
        return True
    return False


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
    stream: SandboxDenialStream | None = None

    def emit(self, edge):
        subprocess.run(
            ["/usr/bin/logger", "-t", "agent-subprocess-live", f"{self.marker}:{edge}"],
            env={}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            check=True, timeout=2,
        )

    def close(self):
        """Release the live diagnostic reader when the probe settles."""
        if self.stream is not None:
            self.stream.close()


def begin_ipc(*, codex_name=None, authenticated=False):
    """Emit the first witness before the provider group may exec."""
    audit = IpcWindow(datetime.now().strftime("%Y-%m-%d %H:%M:%S"), f"l0-ipc-{uuid.uuid4()}")
    if codex_name is None:
        audit.emit("start")
        return audit
    audit = replace(audit, stream=SandboxDenialStream(audit.marker, codex_name, authenticated=authenticated))
    try:
        deadline = time.monotonic() + LOG_QUERY_SECONDS
        # A marker seen by the subscriber proves startup before Codex can exec.
        while time.monotonic() < deadline:
            audit.emit("start")
            if audit.stream.until("start", min(deadline, time.monotonic() + 0.1)):
                return audit
        raise Unestablished("The live Seatbelt log stream was not ready.")
    except BaseException:
        audit.close()
        raise


def observe_ipc(window, pid, *, auth=False, provider_trace=False, wait_for_keychain=False, denial_context=()):
    """Return exact IPC names, the auth verdict, and optional redacted denials."""
    if window.stream is not None:
        # Give delayed kernel reports time to arrive before closing the live window.
        time.sleep(DENIAL_LOG_GRACE_SECONDS)
        window.emit("end")
        if not window.stream.until("end", time.monotonic() + LOG_QUERY_SECONDS):
            raise Unestablished("The live Seatbelt log stream did not include its end witness.")
        services, issue, denials = ipc_from_events(
            window.stream.events, window.marker, pid, auth, denial_context=denial_context, sandbox_stream=True,
        )
        return frozenset(services), issue, denials
    window.emit("end")
    end = (datetime.now() + timedelta(seconds=1)).strftime("%Y-%m-%d %H:%M:%S")
    mode = ("codex-denials" if denial_context else "trace" if provider_trace else "auth" if auth
            else "keychain" if wait_for_keychain else "fixture")
    result = subprocess.run(
        [sys.executable, "-I", "-B", str(PROBE_SCRIPT), "ipc",
         window.start, end, window.marker, str(pid), mode, *map(str, denial_context)],
        env={}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10,
    )
    try:
        services, issue, *details = json.loads(result.stdout) if result.returncode == 0 else (None, None)
        valid_details = (len(details) == 1 and valid_denial_classes(details[0])) if denial_context else not details
        if type(issue) is bool and valid_details and isinstance(services, list) and all(
            isinstance(name, str) and name in (KEYCHAIN_IPC | TRUST_IPC) for name in services
        ):
            return frozenset(services), issue, *details
    except (TypeError, ValueError):
        pass
    raise Unestablished("The Keychain or trust IPC diagnostics were incomplete.")


class CodexTracePipe:
    """Pipe raw stderr directly to a private reducer in a separate process."""

    def __init__(self, deadline):
        read, write = os.pipe()
        self.writer = os.fdopen(write, "wb")
        try:
            with os.fdopen(read, "rb") as source:
                self.reader = subprocess.Popen(
                    [sys.executable, "-I", "-B", str(PROBE_SCRIPT), "trace", str(deadline)],
                    env={}, stdin=source, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
        except BaseException:
            self.writer.close()
            raise

    def finish(self):
        """Collect only the verdict after the provider group stops."""
        self.writer.close()
        try:
            return self.reader.wait(timeout=1)
        except subprocess.TimeoutExpired:
            self.reader.kill()
            self.reader.wait()
            return TRACE_NO_EOF


def native_binary(provider):
    """Find a canonical Mach-O, including the native target of the npm Codex shim."""
    binary = shutil.which(provider)
    if binary is None:
        raise Unestablished("The installed CLI is unavailable.")
    path = Path(binary).resolve()
    if provider == "codex" and path.name == "codex.js" and path.parent.name == "bin":
        if platform.machine() != "arm64":
            raise Unestablished("The installed Codex architecture is unsupported.")
        path = (path.parent.parent / "node_modules" / "@openai" / "codex-darwin-arm64"
                / "vendor" / "aarch64-apple-darwin" / "bin" / "codex").resolve()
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


def has_private_credential(path, checks=None):
    """Use only the footprint of a user-owned private credential file."""
    checks = {} if checks is None else checks
    checks["credential_metadata_accepted"] = False
    metadata = footprint(path)
    checks["credential_metadata_accepted"] = True
    checks["credential_exists"] = metadata is not None
    if metadata is None:
        return False
    info = path.lstat()
    checks["credential_owned"] = info.st_uid == os.getuid()
    checks["credential_mode_private"] = not bool(info.st_mode & 0o077)
    if not (checks["credential_owned"] and checks["credential_mode_private"]):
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
        # ancestor .codex overrides. The store already supplies the user layer.
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/loader/mod.rs#L1880-L1885
        home_id = boundary.identity(self.home)
        return (
            self.store / "config.toml", *(self.managed / name for name in CODEX_MANAGED_CONFIG_NAMES),
            ws / "config.toml",
            *(parent / ".codex" / "config.toml" for parent in (ws, *ws.parents)
              if parent != self.home and (home_id is None or boundary.identity(parent) != home_id)),
        )

    def installation_id(self):
        """Require the existing Codex ID before granting access to the default home."""
        path = self.store / "installation_id"
        boundary.plain(path)
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except OSError:
            raise Unestablished("The existing Codex installation ID is unavailable.") from None
        with os.fdopen(fd, "rb") as file:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > 64:
                raise Unestablished("The existing Codex installation ID is invalid.")
            try:
                value = file.read(65).strip().decode("ascii")
                parsed = uuid.UUID(value)
                if value.lower() not in {str(parsed), parsed.hex, parsed.urn, "{" + str(parsed) + "}"}:
                    raise ValueError
            except ValueError:
                raise Unestablished("The existing Codex installation ID is invalid.") from None
        return path

    def rule_dirs(self):
        """Include rules beside every possible file-backed config layer."""
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/state.rs#L210-L222
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/loader/mod.rs#L1850-L1875
        folders = (path.parent for path in self.config_paths() if path != self.run / "ws" / "config.toml")
        return tuple(path / "rules" for path in dict.fromkeys((*folders, self.run / "home" / ".codex")))

    def rule_snapshot(self):
        """Digest only independently readable, literal rules with no allow decisions."""
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/core/src/exec_policy.rs#L715-L771
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/core/src/exec_policy.rs#L1172-L1209
        # Managed requirements cannot supply allow decisions:
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/requirements_exec_policy.rs#L106-L115
        def read(path):
            boundary.plain(path)
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as file:
                info = os.fstat(fd)
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                    raise ValueError
                data = file.read(CONFIG_LIMIT + 1)
            if len(data) > CONFIG_LIMIT:
                raise ValueError
            return data

        def references_rules(value):
            if isinstance(value, dict):
                return any(references_rules(v) for v in value.values())
            if isinstance(value, list):
                return any(map(references_rules, value))
            return isinstance(value, str) and value.strip().endswith(".rules")

        try:
            for path in self.config_paths():
                # The pinned loader derives paths from config folders. Refuse an unverified explicit reference.
                if not missing(path) and references_rules(tomllib.loads(read(path).decode("utf-8"))):
                    raise RuleGate("A Codex executable rule reference is unverified.")
            digests = []
            for folder in self.rule_dirs():
                boundary.plain(folder)
                try:
                    paths = sorted(p for p in folder.iterdir() if p.suffix == ".rules")
                except FileNotFoundError:
                    continue
                digests.append(folder)
                for path in paths:
                    data = read(path)
                    with warnings.catch_warnings(action="error"):
                        statements = ast.parse(data.decode("utf-8")).body
                    for statement in statements:
                        call = statement.value if isinstance(statement, ast.Expr) else None
                        if not (isinstance(call, ast.Call) and isinstance(call.func, ast.Name)
                                and call.func.id == "prefix_rule" and not call.args):
                            raise ValueError
                        args = {kw.arg: ast.literal_eval(kw.value) for kw in call.keywords}
                        if len(args) != len(call.keywords) or None in args:
                            raise ValueError
                        decision = args.get("decision")
                        if decision == "allow":
                            raise RuleGate("A Codex executable allow rule is present.")
                        if decision not in ("prompt", "forbidden"):
                            raise ValueError
                    digests.append((path, hashlib.sha256(data).digest()))
            return tuple(digests)
        except RuleGate:
            raise
        except (OSError, ValueError, SyntaxError, RuntimeError, Warning, boundary.BoundaryError):
            raise RuleGate("Codex executable rule layers could not be inventoried.") from None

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

    def backend(self, checks=None):
        """Resolve the backend conservatively using config and metadata only."""
        checks = {} if checks is None else checks
        checks["no_managed_configuration"] = False
        self.reject_managed()
        checks["no_managed_configuration"] = True
        if self.provider == "claude":
            # The default config directory uses the unsuffixed item.
            # https://code.claude.com/docs/en/authentication#credential-management
            # https://github.com/anthropics/claude-code/issues/84275
            if keychain_item(b"Claude Code-credentials"):
                return "keychain"
            return "file" if has_private_credential(self.credential) else "missing"

        config = self.store / "config.toml"
        checks["user_config_readable"] = False
        parsed = self.codex_settings()
        checks["user_config_readable"] = True
        checks["no_selected_profile"] = "profile" not in parsed
        if not checks["no_selected_profile"]:
            return "unknown"
        checks["no_profile_files"] = False
        try:
            checks["no_profile_files"] = not any(path.match("*.config.toml") for path in self.store.iterdir())
        except FileNotFoundError:
            checks["no_profile_files"] = True
        if not checks["no_profile_files"]:
            return "unknown"
        checks["no_additional_config"] = False
        extra = next((path for path in self.config_paths() if path != config and not missing(path)), None)
        checks["no_additional_config"] = extra is None
        if extra is not None:
            if extra.parent == self.managed:
                checks["no_system_config"] = False
            elif extra == self.run / "ws" / "config.toml":
                checks["no_cwd_config"] = False
            elif extra.is_relative_to(self.run):
                checks["no_row_project_config"] = False
            elif extra.is_relative_to(self.run.parent):
                checks["no_workspace_project_config"] = False
            else:
                checks["no_outer_project_config"] = False
            return "unknown"
        # File is the default in the installed Codex source.
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/config/src/types.rs
        mode = parsed.get("cli_auth_credentials_store", "file")
        checks["recognized_store"] = mode in ("file", "auto", "keyring")
        if mode == "file":
            return "file" if has_private_credential(self.credential, checks) else "missing"
        if checks["recognized_store"]:
            checks["keychain_item_present"] = False
            checks["keychain_item_present"] = keychain_item(*self.keychain_key())
            if checks["keychain_item_present"]:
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

    def rollouts(self):
        """List candidate paths without opening any existing history."""
        return {path for pattern in ("sessions/*/*/*/rollout-*", "archived_sessions/rollout-*")
                for path in self.store.glob(pattern)}

    def row_rollout(self, path, paths):
        """Read just the first record of a new rollout to attest the owning workspace."""
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/rollout/src/recorder.rs
        name = ROLLOUT_NAME.fullmatch(path.name)
        if not name or path not in paths:
            raise Unestablished("A new Codex rollout is unavailable or uses an unverified format.")
        thread, cwd, identity = rollout_header(path)
        if cwd != self.run / "ws":
            return None
        if name[1] != thread or sum(candidate.name.endswith(f"-{thread}.jsonl") for candidate in paths) != 1:
            raise Unestablished("A run-owned Codex rollout has an ambiguous thread ID.")
        return {
            "id": thread, "codex_home": str(self.store), "root": str(self.run),
            "rollout": str(path.relative_to(self.store)), "identity": list(identity),
            "archived": path.parent == self.store / "archived_sessions",
        }

    def archive_status(self, entry):
        """Verify the source or the completed rename before trusting archive status."""
        source = self.store / entry["rollout"]
        target = self.store / "archived_sessions" / source.name
        pattern = ROLLOUT_NAME.fullmatch(source.name)
        if (
            entry["root"] != str(self.run) or entry["codex_home"] != str(self.store)
            or not source.is_relative_to(self.store / "sessions") or not pattern or pattern[1] != entry["id"]
            or not source.match("sessions/*/*/*/rollout-*.jsonl")
        ):
            raise Unestablished("The recorded Codex rollout is outside its claimed store.")
        for path in (source, target):
            boundary.plain(path)
        expected = (entry["id"], self.run / "ws", tuple(entry["identity"]))
        if missing(source) and not missing(target) and rollout_header(target) == expected:
            return "archived"
        if not missing(source) and missing(target) and rollout_header(source) == expected:
            matches = [path for path in self.rollouts() if path.name.endswith(f"-{entry['id']}.jsonl")]
            if matches == [source]:
                return "pending"
        raise Unestablished("The recorded Codex rollout could not be verified.")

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
        if self.provider == "codex":
            config += self.rule_dirs()
        login_config = self.home / ".claude.json" if self.provider == "claude" else self.store / "config.toml"
        reads = (login_config,) if signed_in and not missing(login_config) else ()
        dirs = files = ()
        installation_id = None
        if signed_in and self.provider == "codex":
            installation_id = self.installation_id()
            dirs = tuple(self.store / name for name in CODEX_DIRS)
            files = tuple(self.store / name for name in CODEX_STATE_FILES)
        if self.provider == "claude" and set(ipc) & KEYCHAIN_IPC:
            runtime += (Path("/usr/bin/security"),)
        return boundary.PathInventory(
            self.run, config, protected, config_reads=reads, auth=auth, runtime=runtime,
            state_roots=state, state_store=self.store, keychains=keychains,
            shared_state=dirs, state_files=files, mach=tuple(sorted(ipc)), installation_id=installation_id,
            icu_executable=self.executable if self.provider == "claude" else None,
            codex_executable=self.executable if self.provider == "codex" else None,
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
        if self.provider == "codex" and kind in {"session", "archive"}:
            settings = self.codex_controls(self.store, self.run / "ws" / ".codex" / "disabled-logs", configured=True)
            if kind == "archive":
                settings += ["-c", 'cli_auth_credentials_store="file"']
            return [str(self.executable), *invocation, *settings]
        if kind in {"version", "help", "agents"} or self.provider == "codex":
            return [str(self.executable), *invocation]
        if kind in {"auth", "ipc_probe"}:
            return [str(self.executable), *CLAUDE_FLAGS, "auth", "status", "--json"]
        args = [str(self.executable), *CLAUDE_FLAGS]
        if kind == "session":
            args += ["--session-id", self.session]
        return [*args, *invocation]

    def account_argv(self, backend, scratch=None, *, backend_tmp=None):
        """Build the private Codex reader with the selected credential backend."""
        sqlite_home = scratch or backend_tmp or self.run / "tmp"
        return [
            str(self.executable), "app-server", "--listen", "stdio://",
            "-c", f"cli_auth_credentials_store={json.dumps(backend)}",
            "-c", "features.shell_tool=false",
            *self.codex_controls(sqlite_home, sqlite_home / "disabled-logs", configured=scratch is not None),
        ]

    def codex_controls(self, sqlite_home, log_dir, *, configured):
        """Apply the same isolation settings to the App Server and archive helper."""
        # https://learn.chatgpt.com/docs/config-file/config-reference
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/lib.rs#L714-L734
        settings = [*CODEX_CONTROLS, f"sqlite_home={json.dumps(str(sqlite_home))}", f"log_dir={json.dumps(str(log_dir))}"]
        if configured:
            settings.extend(f"mcp_servers.{json.dumps(name)}.enabled=false"
                            for name in self.codex_settings().get("mcp_servers", {}))
        return [part for value in settings for part in ("-c", value)]

    def tls_argv(self, port, *, show_error=False):
        """Check TLS to the fixed inference host without a login or inference request."""
        command = [
            "/usr/bin/curl", "--disable", "--silent", "--head", "--max-time", "5",
            "--output", "/dev/null", "--noproxy", "",
            "--proxy", f"http://{boundary.LOOPBACK}:{port}",
        ]
        if show_error:
            command.extend((
                "--show-error", "--write-out",
                "%{stderr}\nlive-tls %{exitcode} %{http_connect} %{http_code} "
                "%{time_connect} %{time_appconnect} %{ssl_verify_result}\n",
            ))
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


@dataclass(frozen=True)
class CodexBackendProbe:
    """Share the signed-out reducer command and environment with manual replay."""

    plan: NativePlan
    home: Path

    @property
    def tmp(self):
        return self.home / "tmp"

    @property
    def context(self):
        return self.plan.run, self.home, self.plan.home

    @property
    def denial_context(self):
        manifest = boundary.codex_package_manifest(self.plan.executable)
        return (*self.context, manifest) if manifest is not None else self.context

    @property
    def reads(self):
        return PROBE_SCRIPT, self.plan.executable

    def inventory(self, inventory):
        """Grant writes only to the same disposable startup paths."""
        return replace(inventory, backend_probe_home=self.home)

    def argv(self, backend, deadline):
        """Invoke the campaign reducer with the selected synthetic backend."""
        return [
            str(Path(sys.executable).resolve()), "-I", "-B", str(PROBE_SCRIPT), "backend", str(deadline),
            *map(str, self.context),
            *self.plan.account_argv("keyring" if backend == "keychain" else "file", backend_tmp=self.tmp),
        ]

    def environment(self, port):
        """Keep Codex's home and startup state inside the probe's inventory."""
        return {
            **self.plan.environment(port), "HOME": str(self.home), "CODEX_HOME": str(self.home),
            **dict.fromkeys(("TMPDIR", "TMP", "TEMP"), str(self.tmp)), **CODEX_TRACE_ENV,
        }


@dataclass(frozen=True)
class CodexAuthProbe:
    """Share the signed-in auth profile with a credential-free replay."""

    plan: NativePlan
    scratch: Path

    @property
    def reads(self):
        return PROBE_SCRIPT, self.plan.executable

    @property
    def denial_context(self):
        manifest = boundary.codex_package_manifest(self.plan.executable)
        paths = (self.plan.run, self.scratch, self.plan.home)
        return (*paths, manifest) if manifest is not None else paths

    def inventory(self, inventory):
        """Retain the existing ID and isolate all required database writes."""
        return replace(inventory, probe_scratch=self.scratch, state=(), state_roots=(), shared_state=(), state_files=())

    def argv(self, backend, deadline, *, replay=False):
        """Run the same App Server protocol with the requested credential backend."""
        return [
            str(Path(sys.executable).resolve()), "-I", "-B", str(PROBE_SCRIPT),
            "auth-replay" if replay else "auth-probe", str(deadline),
            *map(str, (self.plan.run, self.plan.store, self.plan.home)),
            *self.plan.account_argv("keyring" if backend == "keychain" else "file", self.scratch),
        ]

    def environment(self, port):
        """Keep Codex's default HOME and relocate the transient files."""
        return {
            **self.plan.environment(port, native=True),
            **dict.fromkeys(("TMPDIR", "TMP", "TEMP"), str(self.scratch)), **CODEX_TRACE_ENV,
        }


def rollout_header(path):
    """Return the bounded session identity from the rollout's first JSONL record."""
    boundary.plain(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as file:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise Unestablished("A Codex rollout is not a regular file.")
        line = file.readline(CONFIG_LIMIT + 1)
    try:
        item = json.loads(line) if line.endswith(b"\n") and len(line) <= CONFIG_LIMIT else None
        meta = item["payload"] if item["type"] == "session_meta" else None
        return meta["id"], Path(meta["cwd"]), (info.st_dev, info.st_ino)
    except (TypeError, KeyError, ValueError, RecursionError):
        raise Unestablished("A Codex rollout has no verifiable workspace.") from None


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

scratch, unreadable, readable = map(Path, sys.argv[1:4])
port, unrelated = map(int, sys.argv[4:6])
source = sys.argv[6]
label = "hook" if len(sys.argv) > 7 else "provider"

def denied(operation):
    try:
        operation()
    except PermissionError:
        return
    raise RuntimeError("The confinement probe allowed an operation")

marker = scratch / label
marker.write_bytes(b"fixture")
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
