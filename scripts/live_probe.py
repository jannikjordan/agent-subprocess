"""Private provider-side probes. Only status codes cross the launch boundary."""

import errno
import json
import os
import re
import select
import subprocess
import sys
import threading
import time
from pathlib import Path, PurePosixPath

MAX_REPLY_BYTES = 64 * 1024
MAX_LOG_BYTES = 2 * 1024 * 1024
LOG_COMMAND = ("/usr/bin/log",)
LOG_QUERY_SECONDS = 2
IPC_LOG_SECONDS = 9
KEYCHAIN_LOG_GRACE_SECONDS = 1
DENIAL_LOG_GRACE_SECONDS = 0.25
CODEX_MANAGED_CONFIG_NAMES = ("config.toml", "requirements.toml", "managed_config.toml")
CODEX_MANAGED_CONFIG_PATHS = tuple(Path("/etc/codex") / name for name in CODEX_MANAGED_CONFIG_NAMES)
CODEX_MANAGED_CONFIG_CANONICAL = tuple(Path("/private") / path.relative_to("/") for path in CODEX_MANAGED_CONFIG_PATHS)
KEYCHAIN_IPC = frozenset({"com.apple.SecurityServer", "com.apple.securityd"})
TRUST_IPC = frozenset({
    "com.apple.trustd", "com.apple.trustd.agent", "com.apple.ocspd",
    "com.apple.securityd.systemkeychain",
})
AUTH_HELPERS = {"SecurityAgent", "security", "securityd", "securityd_system", "authd",
                "authorizationhost", "coreauthd"}
AUTH_SUBSYSTEMS = {"com.apple.securityd", "com.apple.authorization", "com.apple.LocalAuthentication"}
AUTH_CHANNEL = re.compile(r"\bauth(?:entication)? (?:status|state|check)\b", re.I)
APP_SERVER_TRACE = "codex_app_server::message_processor"
LOGIN_TRACE = "codex_login::auth::manager"
TRACE_MISSING, TRACE_AUTH_ACTIVITY = 75, 76
TRACE_UNFRAMED, TRACE_UNFRAMED_AFTER_WITNESS, TRACE_NO_EOF = 77, 78, 79
ACCOUNT_SPAWN_FAILED, ACCOUNT_INITIALIZE_FAILED, ACCOUNT_READ_FAILED, ACCOUNT_SHUTDOWN_FAILED, ACCOUNT_NOT_SIGNED_OUT = range(80, 85)
ACCOUNT_PROBE_STEPS = {
    ACCOUNT_SPAWN_FAILED: "app-server-spawn",
    ACCOUNT_INITIALIZE_FAILED: "initialize",
    ACCOUNT_READ_FAILED: "account-read",
    ACCOUNT_SHUTDOWN_FAILED: "shutdown",
    ACCOUNT_NOT_SIGNED_OUT: "account-state",
}
ACCOUNT_RPC_ERRORS = {
    -32700: "rpc-parse-error",
    -32600: "rpc-invalid-request",
    -32601: "rpc-method-unavailable",
    -32602: "rpc-invalid-params",
    -32603: "rpc-internal-error",
}
ACCOUNT_STARTUP_ERRORS = (
    ("installation-id", rb"installation[_ -]id"),
    ("sqlite", rb"sqlite|database"),
    ("log-directory", rb"log[_ -]dir|logging directory"),
    ("codex-home", rb"codex_home|codex home"),
    ("cli-option", rb"unexpected argument|unrecognized option|unknown option"),
    ("config", rb"config(?:uration)?"),
    ("runtime-loader", rb"dyld|library not loaded"),
    ("permission-denied", rb"permission denied|operation not permitted|read-only file system|\b(?:EPERM|EACCES)\b"),
)
ACCOUNT_INIT_ERROR_CLASSES = frozenset({
    "rpc-error", "unclassified", "managed-config-denied", "initialize-with-sandbox-denials", *ACCOUNT_RPC_ERRORS.values(),
    *(label for label, _ in ACCOUNT_STARTUP_ERRORS),
})
PERMISSION_PATHS = frozenset({
    "codex-home", "codex-home-tmp", "run-root", "run-tmp", "real-home", "system", "managed-config",
    "other", "none",
})
PERMISSION_VERBS = frozenset({"open", "create", "mkdir", "rename", "lock", "chmod", "none"})
STDERR_PATH = re.compile(
    r"""(?<![\w./])(?:"(/[^"\r\n]*)"|'(/[^'\r\n]*)'|`(/[^`\r\n]*)`|(/(?!/)[^\s"'`:<>),\]]*))"""
)
STDERR_VERB = re.compile(
    r"\b(?:(?P<open>open(?:ing|ed|at)?|fopen)|(?P<create>creat(?:e[ds]?|ing|ion))|(?P<mkdir>mkdir)"
    r"|(?P<rename>renam(?:e[ds]?|ing))|(?P<lock>f?lock(?:ing|ed|_shared)?)"
    r"|(?P<chmod>f?chmod|set(?:ting)?[_ ]permissions?))\b", re.I,
)
TRACE_ERRORS = {
    TRACE_MISSING: "no request witness",
    TRACE_UNFRAMED: "malformed or incomplete stderr records",
    TRACE_UNFRAMED_AFTER_WITNESS: "request witness accompanied by malformed or incomplete stderr records",
    TRACE_NO_EOF: "stderr did not close",
}
CODEX_TRACE_ENV = {"LOG_FORMAT": "json", "RUST_LOG": f"{APP_SERVER_TRACE}=trace,{LOGIN_TRACE}=info"}
LOG_LOSS = r"(?:log|trace) (?:messages|events|data) (?:were )?(?:dropped|lost)"
KERNEL_SANDBOX = 'processID == 0 AND sender == "Sandbox"'
SANDBOX_REPORT = r"(?:(?:[1-9][0-9]* )?duplicate reports? for )?Sandbox: "
DENIAL = r" (?:System Policy: )?deny\(\d+\) "
MACH_DENIAL = DENIAL + "mach-lookup "
HELPER_DENIAL = (
    SANDBOX_REPORT + r"(?:" + "|".join(sorted(AUTH_HELPERS)) + r")\(\d+\)" + MACH_DENIAL
)
DENIAL_OPS = frozenset({
    "file-read-data", "file-read-metadata", "file-read-xattr", "file-map-executable", "file-write-create",
    "file-write-data", "file-write-mode", "file-write-unlink", "file-write-xattr", "mach-lookup",
    "network-bind", "network-outbound", "process-exec", "process-fork", "sysctl-read", "system-info", "iokit-open",
    "ipc-posix-shm-read-data", "ipc-posix-shm-write-data", "other-op",
})
DENIAL_TARGETS = frozenset({
    "sqlite", "installation-id", "probe-home", "probe-log-dir", "workspace", "run-tmp", "run-root",
    "home", "private-var-folders", "system-ssl-config", "system-etc", "managed-config", "vfs.disk-space",
    "codex-package.json", "codex-path", "codex-resources", "codex-arg0", "codex-bin", "codex-code-mode-host",
    "urandom", "other",
})
DENIAL_LIMIT = 12
CODEX_AUTH_DENIAL_TARGETS = frozenset({"codex-arg0", "codex-bin", "codex-code-mode-host", "urandom"})


def reply_frames(stream, deadline):
    """Read the entire private response pipe within one byte and time budget."""
    fd = stream.fileno()
    pending = b""
    remaining = MAX_REPLY_BYTES
    while select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
        chunk = os.read(fd, min(8192, remaining + 1))
        if not chunk and not pending:
            return
        if not chunk or len(chunk) > remaining or time.monotonic() >= deadline:
            break
        remaining -= len(chunk)
        lines = (pending + chunk).split(b"\n")
        pending = lines.pop()
        for line in lines:
            frame = json.loads(line)
            if not isinstance(frame, dict):
                raise ValueError("Invalid account probe frame")
            yield frame
    raise ValueError("The account probe stream did not complete")


class AccountRpcError(ValueError):
    """Keep the known JSON-RPC error class without its payload."""

    def __init__(self, error):
        code = error.get("code") if isinstance(error, dict) else None
        self.error_class = ACCOUNT_RPC_ERRORS.get(code, "rpc-error") if type(code) is int else "rpc-error"
        super().__init__(self.error_class)


def rpc(process, frames, request, request_id):
    """Send a typed App Server request and read only its matching reply."""
    process.stdin.write(json.dumps(request).encode() + b"\n")
    process.stdin.flush()
    for frame in frames:
        if type(frame.get("id")) is int and frame["id"] == request_id:
            if "error" in frame:
                raise AccountRpcError(frame["error"])
            result = frame.get("result")
            if isinstance(result, dict):
                return result
            break
        if "id" not in frame and isinstance(frame.get("method"), str) and not auth_issue(frame):
            continue
        break
    raise ValueError("Invalid account probe reply")


def permission_details(line, run, probe_home, home):
    """Reduce the first named path and operation on one permission error line."""
    message = line.decode("utf-8", errors="replace")
    match = STDERR_PATH.search(message)
    path = diagnostic_path(next(value for value in match.groups() if value is not None)) if match else None
    category = "other" if match else "none"
    if path in CODEX_MANAGED_CONFIG_CANONICAL:
        category = "managed-config"
    elif path is not None:
        for root, label in ((probe_home / "tmp", "codex-home-tmp"), (probe_home, "codex-home"),
                            (run / "tmp", "run-tmp"), (run, "run-root"), (home, "real-home")):
            if path.is_relative_to(root):
                category = label
                break
        else:
            if any(path.is_relative_to(root) for root in (
                "/System", "/Library", "/usr", "/bin", "/sbin", "/dev", "/private/etc", "/private/var",
            )):
                category = "system"
    verb = STDERR_VERB.search(STDERR_PATH.sub(" ", message))
    return {"permission_path": category, "permission_verb": verb.lastgroup if verb else "none"}


def valid_permission_details(path, verb):
    """Accept only the two fixed diagnostic labels from the private reducer."""
    return isinstance(path, str) and path in PERMISSION_PATHS and isinstance(verb, str) and verb in PERMISSION_VERBS


def managed_config_open_denied():
    """Distinguish a missing admin file from an unreadable path under Seatbelt."""
    for path in CODEX_MANAGED_CONFIG_PATHS:
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        except OSError as error:
            if error.errno in (errno.EACCES, errno.EPERM):
                return True
        else:
            os.close(fd)
    return False


def read_auth_trace(fd, deadline, methods, *, startup_errors=None, permission_context=(), stderr_copy=None):
    """Consume private App Server stderr in memory and return a fixed verdict."""
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/lib.rs#L695-L734
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/message_processor.rs#L705-L717
    witnesses = {f"app-server request: {method}" for method in methods}
    covered = issue = invalid = dropping = False
    pending = b""

    def observe_startup_error(line):
        if startup_errors is not None and len(line) <= MAX_REPLY_BYTES and re.search(
            rb"error|fail(?:ed|ure)|denied|not permitted|read-only|panic|invalid|unable|unexpected|unrecognized|unknown"
            rb"|\b(?:EPERM|EACCES)\b",
            line, re.I,
        ):
            for label, pattern in ACCOUNT_STARTUP_ERRORS:
                if not re.search(pattern, line, re.I):
                    continue
                details = None
                if label == "permission-denied" and permission_context:
                    details = permission_details(line, *permission_context)
                    if details["permission_path"] == "managed-config":
                        startup_errors.setdefault("managed-config-denied", details)
                startup_errors.setdefault(label, details)

    while select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
        chunk = os.read(fd, 8192)
        if not chunk:
            observe_startup_error(pending)
            if issue:
                return TRACE_AUTH_ACTIVITY
            if invalid or pending:
                return TRACE_UNFRAMED_AFTER_WITNESS if covered else TRACE_UNFRAMED
            return 0 if covered else TRACE_MISSING
        if stderr_copy is not None:
            stderr_copy.write(chunk)
            stderr_copy.flush()
        if time.monotonic() >= deadline:
            break
        lines = (pending + chunk).split(b"\n")
        if dropping:
            if len(lines) == 1:
                continue
            lines.pop(0)
            dropping = False
        pending = lines.pop()
        if len(pending) > MAX_REPLY_BYTES:
            invalid = dropping = True
            pending = b""
        for line in lines:
            observe_startup_error(line)
            if not line.lstrip().startswith(b"{"):
                # The JSON tracing subscriber shares stderr with ordinary diagnostics.
                # Plain text can reveal auth activity, but cannot attest the tracing channel.
                issue |= auth_issue(line)
                continue
            try:
                event = json.loads(line) if len(line) <= MAX_REPLY_BYTES else None
                fields = event["fields"]
                if not isinstance(fields, dict):
                    raise ValueError
                target, level, message = event["target"], event["level"], fields.get("message", "")
                if not all(isinstance(value, str) for value in (target, level, message)):
                    raise ValueError
                message_bytes = message.encode()
            except (TypeError, KeyError, ValueError, RecursionError):
                invalid = True
                continue
            issue |= auth_issue(message_bytes)
            connection_id, request_id = fields.get("connection_id"), fields.get("request_id")
            covered |= (
                target == APP_SERVER_TRACE and level == "TRACE" and message in witnesses
                and isinstance(connection_id, str) and re.fullmatch(r"ConnectionId\(\d+\)", connection_id) is not None
                and isinstance(request_id, str) and re.fullmatch(r'Integer\(-?\d+\)|String\(".*"\)', request_id) is not None
            )
    return TRACE_AUTH_ACTIVITY if issue else TRACE_NO_EOF


def account(argv, *, deadline=None, signed_out=False, report_pid=False, permission_context=(), stderr_copy=None):
    """Read account type without requesting tokens or forwarding any payload."""
    # https://learn.chatgpt.com/docs/app-server#1-check-auth-state
    deadline = deadline if deadline is not None else time.monotonic() + 6
    diagnostic = signed_out or bool(permission_context)
    try:
        process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError:
        if diagnostic:
            return ACCOUNT_SPAWN_FAILED
        raise
    with process:
        phase = ACCOUNT_INITIALIZE_FAILED
        startup_errors = {}
        reader = None
        try:
            verdict = []
            trace_fd = os.dup(process.stderr.fileno())
            process.stderr.close()

            def drain_trace():
                with os.fdopen(trace_fd, "rb") as stream:
                    try:
                        verdict.append(read_auth_trace(
                            stream.fileno(), deadline, {"account/read"},
                            startup_errors=startup_errors if diagnostic else None, permission_context=permission_context,
                            stderr_copy=stderr_copy,
                        ))
                    except OSError:
                        verdict.append(TRACE_MISSING)

            reader = threading.Thread(target=drain_trace, daemon=True)
            reader.start()
            if report_pid:
                print(json.dumps({"pid": process.pid}), flush=True)
            frames = reply_frames(process.stdout, deadline)
            rpc(process, frames, {"id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "agent-subprocess-live", "version": "1"},
            }}, 1)
            phase = ACCOUNT_READ_FAILED
            process.stdin.write(b'{"method":"initialized"}\n')
            result = rpc(process, frames, {"id": 2, "method": "account/read", "params": {"refreshToken": False}}, 2)
            phase = ACCOUNT_SHUTDOWN_FAILED
            process.stdin.close()
            for frame in frames:
                if "id" in frame or not isinstance(frame.get("method"), str) or auth_issue(frame):
                    raise ValueError("Unexpected account probe activity during shutdown")
            if process.wait(timeout=max(0, deadline - time.monotonic())) or time.monotonic() >= deadline:
                raise ValueError("The account probe child did not exit cleanly before its deadline")
            reader.join(timeout=max(0, deadline - time.monotonic()))
            if verdict != [0]:
                return verdict[0] if verdict else TRACE_MISSING
            info = result.get("account")
            if signed_out:
                if result.get("requiresOpenaiAuth") is True and "account" in result and info is None:
                    return 1
                return ACCOUNT_NOT_SIGNED_OUT
            return int(not (
                result.get("requiresOpenaiAuth") is True
                and isinstance(info, dict) and info.get("type") == "chatgpt"
            ))
        except (OSError, ValueError, RecursionError, subprocess.SubprocessError) as error:
            if diagnostic:
                if phase == ACCOUNT_INITIALIZE_FAILED:
                    if process.poll() is None:
                        process.kill()
                    if stderr_copy is not None:
                        process.wait(timeout=1)
                    if reader is not None:
                        reader.join(timeout=0.25)
                    if not report_pid:
                        return phase
                    if isinstance(error, AccountRpcError):
                        error_class = error.error_class
                    else:
                        error_class = next((label for label, _ in ACCOUNT_STARTUP_ERRORS if label in startup_errors),
                                           "unclassified")
                    details = startup_errors.get("permission-denied") or {}
                    if "managed-config-denied" in startup_errors:
                        error_class = "managed-config-denied"
                        details = startup_errors[error_class]
                    elif (
                        error_class in {"permission-denied", "config"} and details.get("permission_path") == "none"
                        and os.environ.get("CODEX_HOME") == str(permission_context[1])
                        and managed_config_open_denied()
                    ):
                        error_class = "managed-config-denied"
                        details = {"permission_path": "managed-config", "permission_verb": "open"}
                    print(json.dumps({"error_class": error_class, **details}), flush=True)
                return phase
            raise
        finally:
            if process.poll() is None:
                process.kill()


def backend_startup_checks(argv):
    """Run isolated syscall checks after a failed signed-out probe."""
    import fcntl
    import resource
    import sqlite3
    import tempfile
    from contextlib import closing

    home = Path(os.environ["CODEX_HOME"])
    tmp = home / "tmp"
    if (
        str(home) != os.environ["HOME"] or str(tmp) != os.environ["TMPDIR"] or home.parent.name != "home"
        or not home.name.startswith("codex-probe-") or Path.cwd() != home.parent.parent / "ws"
        or argv[1:4] != ["app-server", "--listen", "stdio://"]
    ):
        raise ValueError("The startup check requires a disposable probe home.")

    def check(name, operation):
        try:
            result = operation()
            status = result or "ok"
        except OSError as error:
            status = f"errno-{error.errno}"
        except sqlite3.Error as error:
            status = f"sqlite-{getattr(error, 'sqlite_errorcode', 'error')}"
        except (ValueError, subprocess.SubprocessError):
            status = "incomplete"
        print(f"startup_check={name} status={status}", flush=True)

    def canonicalize_home():
        home.stat()
        home.resolve(strict=True)
        Path.cwd()

    def arg0_helpers():
        with tempfile.TemporaryDirectory(prefix="codex-arg0-check-", dir=arg0_root) as scratch:
            with (Path(scratch) / ".lock").open("xb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                (Path(scratch) / "apply_patch").symlink_to(argv[0])

    def optional_metadata(path):
        try:
            path.stat()
        except FileNotFoundError:
            return "absent"
        return "present"

    def native_config():
        # Codex's early config mode conflicts with an explicit transport.
        result = subprocess.run(
            [*argv[:2], *argv[4:], "--print-startup-config"], stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3,
        )
        if re.search(rb"permission denied|operation not permitted", result.stdout + result.stderr, re.I):
            return "permission-denied"
        if result.returncode:
            return f"exit-{result.returncode}"
        reply = json.loads(result.stdout)
        if not isinstance(reply, dict):
            return "invalid-reply"
        return "rejected" if "error" in reply else None

    def optional_open(path):
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except FileNotFoundError:
            return "absent"
        os.close(fd)
        return "present"

    def log_directory_lock():
        fd = os.open(log_dir, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        finally:
            os.close(fd)

    def log_appender():
        with tempfile.NamedTemporaryFile(prefix="startup-check-", dir=log_dir, mode="ab") as log:
            log.write(b"synthetic-check\n")
            log.flush()

    def setrlimit():
        limits = resource.getrlimit(resource.RLIMIT_NOFILE)
        resource.setrlimit(resource.RLIMIT_NOFILE, limits)

    def spawn_helper():
        child = os.posix_spawn("/bin/sh", ["/bin/sh", "-c", "exit 0"], os.environ)
        _, status = os.waitpid(child, 0)
        return f"wait-status-{status}" if status else None

    def sqlite_open():
        os.statvfs(tmp)
        with tempfile.TemporaryDirectory(prefix="startup-check-", dir=tmp) as directory:
            with closing(sqlite3.connect(Path(directory) / "state.sqlite")) as db:
                db.execute("CREATE TABLE fixture (value INTEGER)")

    arg0_root = tmp / ("arg0-macos" if sys.platform == "darwin" else f"arg0-{sys.platform}")
    log_dir = tmp / "disabled-logs"
    check("codex-home-canonicalize", canonicalize_home)
    check("dotenv-metadata", lambda: optional_metadata(home / ".env"))
    check("arg0-mkdir-0700", lambda: arg0_root.mkdir(mode=0o700, exist_ok=True))
    check("arg0-chmod-0700", lambda: arg0_root.chmod(0o700))
    check("arg0-helper-flock-symlink", arg0_helpers)
    for path in CODEX_MANAGED_CONFIG_PATHS:
        check(f"managed-{path.name}", lambda: optional_metadata(path))
    check("native-config-and-auth", native_config)
    check("auth-file-open", lambda: optional_open(home / "auth.json"))
    check("environments-file-open", lambda: optional_open(home / "environments.toml"))
    check("log-dir-mkdir", lambda: log_dir.mkdir(mode=0o700, exist_ok=True))
    check("log-dir-flock", log_directory_lock)
    check("log-file-open-append", log_appender)
    check("setrlimit-nofile", setrlimit)
    check("posix-spawn-helper", spawn_helper)
    check("sqlite-open", sqlite_open)


def auth_issue(value):
    """Recognize native auth requests or diagnostics without retaining their text."""
    if isinstance(value, dict):
        if value.get("method") == "account/chatgptAuthTokens/refresh":
            return True
        if value.get("is_error") is not True:
            return False
        value = str(value.get("result", "")).encode()
    return re.search(
        rb"keychain (access prompt|prompt|dialog)|securityagent.{0,80}(prompt|dialog)"
        rb"|user interaction is not allowed|(?:refresh|fallback) login"
        rb"|refresh token (requested|expired|failed)|token refresh (requested|failed|started)"
        rb"|(?:failed to refresh|refreshing) (?:oauth |access )?token"
        rb"|please (?:run /login|sign in)|not logged in",
        value, re.IGNORECASE,
    ) is not None


def kernel_sandbox(event):
    """Attribute a Seatbelt denial to the kernel instead of to a log message alone."""
    sender = event.get("senderImagePath")
    return event.get("processID") == 0 and isinstance(sender, str) and sender.rsplit("/", 1)[-1] == "Sandbox"


def valid_denial_classes(values):
    """Validate the bounded operation/category pairs at the process boundary."""
    return isinstance(values, list) and len(values) <= DENIAL_LIMIT and all(
        isinstance(item, str) and item.partition(":")[0] in DENIAL_OPS
        and item.partition(":")[2] in DENIAL_TARGETS for item in values
    )


def diagnostic_path(target):
    """Normalize macOS path aliases lexically, without accessing the path."""
    path = PurePosixPath(target.removesuffix('"').removeprefix('"'))
    if not path.is_absolute() or ".." in path.parts:
        return None
    if path.is_relative_to("/System/Volumes/Data"):
        path = PurePosixPath("/") / path.relative_to("/System/Volumes/Data")
    if any(path.is_relative_to(prefix) for prefix in ("/tmp", "/var", "/etc")):
        path = PurePosixPath("/private") / path.relative_to("/")
    return path


def denial_target(target, run, probe_home, home, manifest=None):
    """Reduce a Seatbelt target without reading it or emitting its name."""
    if target == "vfs.disk-space":
        return target
    path = diagnostic_path(target)
    if path is None:
        return "other"
    if path == manifest:
        return "codex-package.json"
    if manifest is not None and path.parent == manifest.parent and path.name in {"codex-path", "codex-resources"}:
        return path.name
    if manifest is not None:
        bin_dir = manifest.parent / "bin"
        if path == bin_dir:
            return "codex-bin"
        if path == bin_dir / "codex-code-mode-host":
            return "codex-code-mode-host"
    if path == PurePosixPath("/dev/urandom"):
        return "urandom"
    if path.is_relative_to(home / ".codex" / "tmp" / "arg0-macos"):
        return "codex-arg0"
    if path.is_relative_to(run):
        if path.name == "installation_id":
            return "installation-id"
        if re.fullmatch(r"[a-z][a-z_]*_[0-9]+\.sqlite(?:-wal|-shm|-journal)?", path.name):
            return "sqlite"
        if path.is_relative_to(probe_home / "tmp" / "disabled-logs"):
            return "probe-log-dir"
        if path.is_relative_to(probe_home):
            return "probe-home"
        if path.is_relative_to(run / "ws"):
            return "workspace"
        if path.is_relative_to(run / "tmp"):
            return "run-tmp"
        return "run-root"
    if path == PurePosixPath("/private/etc/ssl/openssl.cnf"):
        return "system-ssl-config"
    if path in CODEX_MANAGED_CONFIG_CANONICAL:
        return "managed-config"
    if path.is_relative_to("/private/etc"):
        return "system-etc"
    if path.is_relative_to("/private/var/folders"):
        return "private-var-folders"
    return "home" if path.is_relative_to(home) else "other"


def ipc_from_events(events, marker, pid, authenticated, *, denial_context=(), sandbox_stream=False):
    """Reduce only the events between the two native witnesses."""
    services = set()
    denials = set()
    inside = issue = False
    service = r"([\w.-]+)(?=[\s\x22]|$)"
    prefix = SANDBOX_REPORT + r"[^()\r\n]+\(" + str(pid) + r"\)"
    denied = re.compile(prefix + MACH_DENIAL + service)
    operation_denied = re.compile(prefix + DENIAL + r"([a-z][a-z0-9-]*)(?: ([^\r\n]*))?")
    for event in events:
        if not isinstance(event, dict):
            break
        message = event.get("eventMessage", "")
        if not isinstance(message, str):
            break
        if message == f"{marker}:start":
            inside = True
            continue
        if not inside:
            continue
        if message == f"{marker}:end":
            verdict = sorted(services & (KEYCHAIN_IPC | TRUST_IPC)), issue
            if not denial_context:
                return verdict
            # Keep actionable startup denials even when background probes fill the limit.
            startup = {"system-info:vfs.disk-space", "file-read-metadata:codex-package.json",
                       "file-read-data:codex-package.json", "file-read-metadata:codex-path",
                       "file-read-metadata:codex-resources", "file-read-metadata:managed-config",
                       "file-read-data:managed-config"}
            named = sorted(item for item in denials if item in startup
                           or item.partition(":")[2] in CODEX_AUTH_DENIAL_TARGETS)[:DENIAL_LIMIT]
            return *verdict, sorted(named + sorted(denials - set(named))[:DENIAL_LIMIT - len(named)])
        if event.get("eventType") in {"lossEvent", "droppedEvent"} or re.search(LOG_LOSS, message, re.I):
            break
        # A live stream already selected sender == "Sandbox" at the source.
        if kernel_sandbox(event) or (sandbox_stream and event.get("processID") == 0):
            if denial := denied.match(message):
                services.add(denial[1])
            if denial_context and (denial := operation_denied.fullmatch(message.partition("\n")[0])):
                op = denial[1] if denial[1] in DENIAL_OPS else "other-op"
                category = denial_target(denial[2] or "", *denial_context)
                denials.add(f"{op}:{category}")
            if authenticated:
                helper_denial = re.match(HELPER_DENIAL + service, message)
                if helper_denial:
                    services.add(helper_denial[1])
        # A platform auth helper may act under its own PID or report the
        # requesting child. Conservatively reject activity from either in
        # this window when it cannot be attributed more narrowly.
        source = (event.get("processImagePath") or "").rsplit("/", 1)[-1]
        helper = source in AUTH_HELPERS or event.get("subsystem") in AUTH_SUBSYSTEMS
        if authenticated and (helper or event.get("processID") == pid):
            if source == "SecurityAgent" and "<private>" in message:
                break
            issue |= auth_issue(message.encode()) or (
                helper and re.search(r"prompt|dialog|user interaction", message, re.I) is not None
            )
    raise ValueError("Incomplete native diagnostic window")


class SandboxDenialStream:
    """Collect a bounded window of live kernel records without persisting payloads."""

    def __init__(self, marker, process_name, *, authenticated=False):
        subject = json.dumps(f"Sandbox: {process_name}(")
        predicate = (
            f'(sender == "Sandbox" AND eventMessage CONTAINS {subject})'
            f' OR eventMessage == "{marker}:start" OR eventMessage == "{marker}:end"'
            f' OR eventMessage MATCHES[c] ".*{LOG_LOSS}.*"'
        )
        if authenticated:
            helpers = ", ".join(json.dumps(name) for name in sorted(AUTH_HELPERS))
            subsystems = ", ".join(json.dumps(name) for name in sorted(AUTH_SUBSYSTEMS))
            predicate += (
                f" OR (process IN {{{helpers}}} OR subsystem IN {{{subsystems}}})"
                f" OR ({KERNEL_SANDBOX} AND eventMessage MATCHES " + json.dumps(HELPER_DENIAL + ".*") + ")"
            )
        self.marker = marker
        self.events = []
        self.pending = b""
        self.size = 0
        self.process = subprocess.Popen(
            [*LOG_COMMAND, "stream", "--style", "ndjson", "--level", "info", "--predicate", predicate],
            env={}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )

    def until(self, edge, deadline):
        """Read through the witness, preserving split NDJSON records between calls."""
        expected = f"{self.marker}:{edge}"
        fd = self.process.stdout.fileno()
        while time.monotonic() < deadline:
            if not select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
                break
            chunk = os.read(fd, 8192)
            self.size += len(chunk)
            if not chunk or self.size > MAX_LOG_BYTES:
                raise ValueError("The live Seatbelt log stream was incomplete.")
            lines = (self.pending + chunk).split(b"\n")
            self.pending = lines.pop()
            reached = False
            for line in lines:
                if not line or line.startswith(b"Filtering the log data"):
                    continue
                event = json.loads(line)
                if not isinstance(event, dict):
                    raise ValueError("Invalid live Seatbelt records.")
                self.events.append(event)
                reached |= event.get("eventMessage") == expected
            if reached:
                return True
        return False

    def close(self):
        """Stop the stream and discard its in-memory window."""
        if self.process.poll() is None:
            self.process.kill()
        try:
            self.process.wait(timeout=2)
        finally:
            self.process.stdout.close()
            self.events.clear()


def log_events(start, end, *filters, deadline):
    """Run one bounded log query with no raw diagnostic output to the supervisor."""
    deadline = min(deadline, time.monotonic() + LOG_QUERY_SECONDS)
    with subprocess.Popen(
        [*LOG_COMMAND, "show", "--start", start, "--end", end, "--info", "--debug", "--loss",
         "--style", "ndjson", *filters],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    ) as process:
        data = bytearray()
        fd = process.stdout.fileno()
        try:
            while select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
                chunk = os.read(fd, 8192)
                if not chunk:
                    break
                data.extend(chunk)
                if len(data) > MAX_LOG_BYTES or time.monotonic() >= deadline:
                    raise ValueError("Native diagnostics exceeded their limit")
            else:
                raise ValueError("Native diagnostics did not complete")
            if process.wait(timeout=max(0, deadline - time.monotonic())):
                raise ValueError("Native diagnostics are unavailable")
        finally:
            if process.poll() is None:
                process.kill()
    events = [json.loads(line) for line in data.splitlines()]
    if not all(isinstance(event, dict) for event in events):
        raise ValueError("Invalid native diagnostics")
    return events


def provider_auth_activity(events, pid):
    """Classify the output of the PID query, including incomplete coverage."""
    issue = covered = False
    for event in events:
        message = event.get("eventMessage", "")
        if (
            not isinstance(message, str) or event.get("eventType") in {"lossEvent", "droppedEvent"}
            or re.search(LOG_LOSS, message, re.I)
        ):
            raise ValueError("Incomplete provider diagnostics")
        if message:
            if event.get("processID") != pid or "<private>" in message:
                raise ValueError("Provider diagnostics could not be attributed")
            rejected = auth_issue(message.encode())
            issue |= rejected
            covered |= rejected or AUTH_CHANNEL.search(message) is not None
    if not covered:
        raise ValueError("The provider auth diagnostic channel was not observed")
    return issue


def ipc(start, end, marker, pid, authenticated, *, provider_trace=False, wait_for_keychain=False, denial_context=()):
    """Read unified-log events in a separate process and emit a verdict only."""
    helpers = ", ".join(json.dumps(name) for name in sorted(AUTH_HELPERS))
    subsystems = ", ".join(json.dumps(name) for name in sorted(AUTH_SUBSYSTEMS))
    # The Keychain witness is checked using senderImagePath by the reducer.
    # Avoid an extra filter on log show's separate sender name in that query.
    kernel_source = "processID == 0" if wait_for_keychain or denial_context else KERNEL_SANDBOX
    denied_operation = "" if denial_context else ' AND eventMessage CONTAINS "mach-lookup "'
    predicate = (
        f'(eventMessage == "{marker}:start" OR eventMessage == "{marker}:end")'
        f' OR ({kernel_source} AND (eventMessage BEGINSWITH "Sandbox: " OR eventMessage CONTAINS " for Sandbox: ")'
        f' AND (eventMessage CONTAINS "({pid}) deny(" OR eventMessage CONTAINS "({pid}) System Policy: deny(")'
        f'{denied_operation})'
        f' OR (eventMessage MATCHES[c] ".*{LOG_LOSS}.*")'
        f' OR (process IN {{{helpers}}} OR subsystem IN {{{subsystems}}})'
    )
    if authenticated:
        predicate += f" OR ({KERNEL_SANDBOX} AND eventMessage MATCHES " + json.dumps(HELPER_DENIAL + ".*") + ")"
    # logger can exit before log show can see the end witness. Keep the window
    # fixed while waiting for it, with time reserved for Claude's PID query.
    deadline = time.monotonic() + IPC_LOG_SECONDS
    query_provider = authenticated and not provider_trace
    witness_deadline = deadline - LOG_QUERY_SECONDS if query_provider else deadline
    settle_deadline = witness_deadline
    verdict = None
    while time.monotonic() < settle_deadline:
        context = log_events(start, end, "--predicate", predicate, deadline=witness_deadline)
        if any(event.get("eventMessage") == f"{marker}:end" for event in context):
            verdict = ipc_from_events(context, marker, pid, authenticated, denial_context=denial_context)
            services, issue = verdict[:2]
            if issue or (not denial_context and (not wait_for_keychain or KEYCHAIN_IPC.intersection(services))):
                break
            # The end marker can become visible before the kernel reports arrive.
            # Recheck the same window, including if early Codex denials are already visible.
            grace = DENIAL_LOG_GRACE_SECONDS if denial_context else KEYCHAIN_LOG_GRACE_SECONDS
            settle_deadline = min(settle_deadline, time.monotonic() + grace)
        remaining = settle_deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(0.1, remaining))
    if verdict is None:
        raise ValueError("Native diagnostics did not include the end witness")

    services, issue = verdict[:2]
    if query_provider:
        # Codex's provider auth witness comes from its stderr reader.
        events = log_events(start, end, "--process", str(pid), deadline=deadline)
        issue |= provider_auth_activity(events, pid)
    return (services, issue, verdict[2]) if denial_context else (services, issue)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["ipc"]:
            start, end, marker, pid, mode, *paths = sys.argv[2:]
            if mode == "codex-denials":
                if len(paths) not in (3, 4):
                    raise ValueError("Incomplete diagnostic paths")
            elif paths:
                raise ValueError("Unexpected diagnostic paths")
            print(json.dumps(ipc(start, end, marker, int(pid), mode in {"auth", "trace"},
                                 provider_trace=mode == "trace", wait_for_keychain=mode == "keychain",
                                 denial_context=tuple(map(PurePosixPath, paths)))))
            code = 0
        elif sys.argv[1:2] == ["trace"]:
            code = read_auth_trace(0, float(sys.argv[2]), {"thread/start", "thread/resume"})
        elif sys.argv[1:2] in (["backend"], ["backend-trace"]):
            run, probe_home, home = map(PurePosixPath, sys.argv[3:6])
            code = account(sys.argv[6:], deadline=float(sys.argv[2]), signed_out=True, report_pid=True,
                           permission_context=(run, probe_home, home),
                           stderr_copy=sys.stderr.buffer if sys.argv[1] == "backend-trace" else None)
        elif sys.argv[1:2] in (["auth-probe"], ["auth-replay"]):
            run, store, home = map(Path, sys.argv[3:6])
            replay = sys.argv[1] == "auth-replay"
            if replay and (
                home != run.parent / "auth-home" or Path.cwd() != run / "ws" or store != home / ".codex"
                or os.environ.get("HOME") != str(home) or "CODEX_HOME" in os.environ
                or home.is_symlink() or store.is_symlink() or (store / "installation_id").is_symlink()
            ):
                raise ValueError("The auth replay requires a disposable home without credentials.")
            code = account(sys.argv[6:], deadline=float(sys.argv[2]), report_pid=not replay,
                           permission_context=(run, store, home),
                           stderr_copy=sys.stderr.buffer if replay else None)
        elif sys.argv[1:2] == ["backend-startup-checks"]:
            backend_startup_checks(sys.argv[2:])
            code = 0
        elif sys.argv[1:2] == ["account"]:
            code = account(sys.argv[3:], deadline=float(sys.argv[2]), report_pid=True)
        else:
            code = account(sys.argv[1:])
    except (OSError, ValueError, RecursionError, subprocess.SubprocessError):
        code = 125
    sys.exit(code)
