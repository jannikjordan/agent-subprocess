"""Private provider-side probes. Only status codes cross the launch boundary."""

import hashlib
import json
import os
import re
import select
import signal
import subprocess
import sys
import threading
import time
from collections import Counter
from dataclasses import dataclass, field
from enum import IntEnum

MAX_REPLY_BYTES = 64 * 1024
MAX_LOG_BYTES = 2 * 1024 * 1024
LOG_COMMAND = ("/usr/bin/log",)
LOGGER_IMAGE = "/usr/bin/logger"
LOG_QUERY_SECONDS = 2
LOG_REAP_SECONDS = 0.5
IPC_BEACON_SECONDS = 0.2
IPC_QUERY_SECONDS = 13
# Budget reaping separately from interpreter startup and delivering the verdict.
IPC_PROBE_GRACE_SECONDS = LOG_REAP_SECONDS + 0.5
IPC_PROBE_TIMEOUT = IPC_QUERY_SECONDS + IPC_PROBE_GRACE_SECONDS
IPC_LOG_TIMEOUT, IPC_EVIDENCE_MISSING = 80, 81


class StreamFailure(IntEnum):
    """Fixed status codes for the private log stream protocol."""

    LAUNCH = 82
    BEACON = 83
    START = 84
    END = 85
    SHUTDOWN = 86
    LOSS = 87
    FRAMING = 88
    RECORD = 89
    LIMIT = 90
    DIAGNOSTIC = 91
    FOOTER = 92
    EXIT = 93
    PID = 94
    COVERAGE = 95
    REAP = 96
    IO = 97
    CANCELLED = 98
    EMIT = 99
    MISSING_FOOTER = 100
    COUNT = 101
    DENIAL = 102
    REFRESH = 103
    FIXTURE_RECORDS = 104


IPC_ERRORS = {
    IPC_LOG_TIMEOUT: "A unified log query exceeded its deadline.",
    IPC_EVIDENCE_MISSING: "The unified log did not deliver the required witnesses.",
    StreamFailure.LAUNCH: "The unified log stream could not be launched.",
    StreamFailure.BEACON: "The unified log stream did not deliver the readiness beacon.",
    StreamFailure.START: "The unified log stream did not deliver the start witness.",
    StreamFailure.END: "The unified log stream did not deliver the end witness.",
    StreamFailure.SHUTDOWN: "The unified log stream did not finish shutting down before its deadline.",
    StreamFailure.LOSS: "The unified log stream reported dropped records.",
    StreamFailure.FRAMING: "The unified log stream returned a partial line.",
    StreamFailure.RECORD: "The unified log stream returned a malformed or unknown NDJSON record.",
    StreamFailure.LIMIT: "The unified log stream exceeded its byte limit.",
    StreamFailure.DIAGNOSTIC: "The unified log stream returned unexpected diagnostic output.",
    StreamFailure.FOOTER: "The unified log stream returned an invalid or misplaced completion record.",
    StreamFailure.EXIT: "The unified log stream exited unsuccessfully.",
    StreamFailure.PID: "The fixture PID was missing or invalid.",
    StreamFailure.COVERAGE: "The streamed records did not establish the fixture IPC and auth window.",
    StreamFailure.REAP: "The unified log process could not be reaped.",
    StreamFailure.IO: "The private reader could not read or stop the unified log stream.",
    StreamFailure.CANCELLED: "The unified log stream was cancelled.",
    StreamFailure.EMIT: "The private reader could not emit the readiness or start witness.",
    StreamFailure.MISSING_FOOTER: "The unified log stream closed without its completion record.",
    StreamFailure.COUNT: "The unified log completion count did not match the records read.",
    StreamFailure.DENIAL: "The unified log stream did not deliver the fixture IPC denial.",
    StreamFailure.REFRESH: "The unified log stream did not deliver the fixture auth refresh.",
    StreamFailure.FIXTURE_RECORDS: "The unified log stream did not deliver the fixture IPC denial or auth refresh.",
}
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
TRACE_ERRORS = {
    TRACE_MISSING: "no request witness",
    TRACE_UNFRAMED: "malformed or incomplete stderr records",
    TRACE_UNFRAMED_AFTER_WITNESS: "request witness accompanied by malformed or incomplete stderr records",
    TRACE_NO_EOF: "stderr did not close",
}
CODEX_TRACE_ENV = {"LOG_FORMAT": "json", "RUST_LOG": f"{APP_SERVER_TRACE}=trace,{LOGIN_TRACE}=info"}
LOG_LOSS = r"(?:log|trace) (?:messages|events|data) (?:were )?(?:dropped|lost)"
STREAM_DROP_NOTICE = "=== Messages dropped during live streaming"
STREAM_LOGD_LOSS = (
    rf"(?:(?:unified )?{LOG_LOSS}[.]?"
    r"|lost (?:realtime|[><=~]*[0-9,]+ unreliable) messages(?: from .+)?[.]?)"
)
STREAM_EVENT_TYPES = frozenset({
    "activityCreateEvent", "activityTransitionEvent", "logEvent", "metricEvent", "signpostEvent",
    "stateEvent", "timesyncEvent", "traceEvent", "userActionEvent",
})
HELPER_DENIAL = (
    r"Sandbox: (?:" + "|".join(sorted(AUTH_HELPERS)) + r")\(\d+\) deny\(\d+\) mach-lookup "
)


class LogQueryTimeout(ValueError):
    """The log command did not finish within the query budget."""

    def __init__(self):
        super().__init__(IPC_ERRORS[IPC_LOG_TIMEOUT])


class IpcEvidencePending(ValueError):
    """A complete query returned no evidence of the required coverage."""


class IpcStreamError(ValueError):
    """A stream check failed with an allowlisted reason."""

    def __init__(self, code):
        self.code = code
        super().__init__(IPC_ERRORS[code])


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


def rpc(process, frames, request, request_id):
    """Send a typed App Server request and read only its matching reply."""
    process.stdin.write(json.dumps(request).encode() + b"\n")
    process.stdin.flush()
    for frame in frames:
        if type(frame.get("id")) is int and frame["id"] == request_id:
            result = frame.get("result")
            if isinstance(result, dict) and "error" not in frame:
                return result
            break
        if "id" not in frame and isinstance(frame.get("method"), str) and not auth_issue(frame):
            continue
        break
    raise ValueError("Invalid account probe reply")


def read_auth_trace(fd, deadline, methods):
    """Consume private App Server stderr in memory and return a fixed verdict."""
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/lib.rs#L695-L734
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/message_processor.rs#L705-L717
    witnesses = {f"app-server request: {method}" for method in methods}
    covered = issue = invalid = dropping = False
    pending = b""
    while select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
        chunk = os.read(fd, 8192)
        if not chunk:
            if issue:
                return TRACE_AUTH_ACTIVITY
            if invalid or pending:
                return TRACE_UNFRAMED_AFTER_WITNESS if covered else TRACE_UNFRAMED
            return 0 if covered else TRACE_MISSING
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


def account(argv, *, deadline=None, signed_out=False, report_pid=False):
    """Read account type without requesting tokens or forwarding any payload."""
    # https://learn.chatgpt.com/docs/app-server#1-check-auth-state
    deadline = deadline if deadline is not None else time.monotonic() + 6
    with subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
        try:
            verdict = []
            trace_fd = os.dup(process.stderr.fileno())
            process.stderr.close()

            def drain_trace():
                with os.fdopen(trace_fd, "rb") as stream:
                    try:
                        verdict.append(read_auth_trace(stream.fileno(), deadline, {"account/read"}))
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
            process.stdin.write(b'{"method":"initialized"}\n')
            result = rpc(process, frames, {"id": 2, "method": "account/read", "params": {"refreshToken": False}}, 2)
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
                return 1 if result.get("requiresOpenaiAuth") is True and "account" in result and info is None else 125
            return int(not (
                result.get("requiresOpenaiAuth") is True
                and isinstance(info, dict) and info.get("type") == "chatgpt"
            ))
        finally:
            if process.poll() is None:
                process.kill()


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


def log_loss(event, message):
    """Recognize both structured and textual reports of unified log loss."""
    return event.get("eventType") in {"lossEvent", "droppedEvent"} or re.search(LOG_LOSS, message, re.I) is not None


def emit_ipc_marker(marker, edge, timeout):
    """Write a credential-free unified log witness."""
    subprocess.run(
        [LOGGER_IMAGE, "-t", "agent-subprocess-live", f"{marker}:{edge}"],
        env={}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        check=True, timeout=timeout,
    )


def ipc_bounds(events, marker, *, witness_image=None):
    """Find the exact witnesses and refuse loss anywhere in the query."""
    start, end = -1, None
    for index, event in enumerate(events):
        if not isinstance(event, dict):
            raise ValueError("Invalid native diagnostics")
        message = event.get("eventMessage", "")
        if not isinstance(message, str) or not isinstance(event.get("eventType"), (str, type(None))):
            raise ValueError("Invalid native diagnostics")
        if log_loss(event, message):
            raise ValueError("Incomplete native diagnostic window")
        if witness_image is not None and event.get("processImagePath") != witness_image:
            continue
        if message == f"{marker}:start":
            if start != -1 or end is not None:
                raise ValueError("Invalid native diagnostic witnesses")
            start = index
        elif message == f"{marker}:end" and (end is None or witness_image is None):
            if end is not None:  # Only the live stream repeats it, and its first one closes.
                raise ValueError("Invalid native diagnostic witnesses")
            end = index
    return start, end


def log_record_digest(event):
    """Compare snapshot records without retaining their text."""
    return hashlib.sha256(json.dumps(event, sort_keys=True).encode()).digest()


@dataclass
class IpcEvidence:
    """Retain adverse records until a later snapshot accounts for them."""

    pending: Counter = field(default_factory=Counter)
    after_start: set[bytes] = field(default_factory=set)
    before_end: set[bytes] = field(default_factory=set)

    def observe(self, adverse, events, start, end):
        missing = self.pending - adverse
        if missing:
            # A newly visible witness may prove that a pending record was outside the window.
            missing -= Counter(
                digest for digest in map(log_record_digest, events[:max(start, 0)]) if digest not in self.after_start
            )
            if end is not None:
                missing -= Counter(
                    digest for digest in map(log_record_digest, events[end + 1:]) if digest not in self.before_end
                )
        if missing:
            raise ValueError("A later native diagnostic snapshot omitted earlier adverse evidence")
        # Accounted records no longer need to reappear, but earlier witnesses still constrain them.
        self.pending = adverse
        if start != -1:
            self.after_start.update(adverse)
        if end is not None:
            self.before_end.update(adverse)


def ipc_from_events(events, marker, pid, authenticated, *, provider_trace=False, logger_fixture=False, seen=None):
    """Reduce the bounded snapshot and retain adverse records across retries."""
    start, end = ipc_bounds(events, marker, witness_image=LOGGER_IMAGE if logger_fixture else None)
    services = set()
    adverse = Counter()
    issue = covered = False
    require_provider = authenticated and not provider_trace
    denied = re.compile(r"\(" + str(pid) + r"\) deny\(\d+\) mach-lookup ([\w.-]+)(?=[\s\x22]|$)")
    for event in events[start + 1:end]:
        if logger_fixture and (
            event.get("processImagePath") != LOGGER_IMAGE
            or type(event.get("processID")) is not int or event["processID"] != pid
        ):
            continue
        message = event.get("eventMessage", "")
        denials = []
        if message.startswith("Sandbox: "):
            denials = denied.findall(message)
            if authenticated and (helper_denial := re.search(HELPER_DENIAL + r"([\w.-]+)(?=[\s\x22]|$)", message)):
                denials.append(helper_denial[1])
        services.update(denials)
        rejected = False
        if authenticated:
            # A platform helper may report auth activity under its own PID.
            image = event.get("processImagePath") or ""
            subsystem = event.get("subsystem") or ""
            if not isinstance(image, str) or not isinstance(subsystem, str):
                raise ValueError("Invalid native diagnostics")
            source = image.rsplit("/", 1)[-1]
            helper = source in AUTH_HELPERS or subsystem in AUTH_SUBSYSTEMS
            provider = event.get("processID") == pid
            if (source == "SecurityAgent" or (require_provider and provider)) and "<private>" in message:
                raise ValueError("Incomplete native diagnostic window")
            if helper or provider:
                rejected = auth_issue(message.encode())
                if require_provider and provider:
                    covered |= rejected or AUTH_CHANNEL.search(message) is not None
                rejected |= helper and re.search(r"prompt|dialog|user interaction", message, re.I) is not None
                issue |= rejected
        if seen is not None and (denials or rejected):
            adverse[log_record_digest(event)] += 1
    if seen is not None:
        seen.observe(adverse, events, start, end)
    if start == -1 or end is None:
        raise IpcEvidencePending("Native diagnostics did not include both witnesses")
    if require_provider and not covered:
        raise IpcEvidencePending("The provider auth diagnostic channel was not observed")
    return sorted(services & (KEYCHAIN_IPC | TRUST_IPC)), issue


def log_events(start, end, *filters, deadline, query_timeout=LOG_QUERY_SECONDS):
    """Run one bounded log query with no raw diagnostic output to the supervisor."""
    if query_timeout is not None:
        deadline = min(deadline, time.monotonic() + query_timeout)
    if time.monotonic() >= deadline:
        raise LogQueryTimeout
    reap_deadline = deadline + LOG_REAP_SECONDS
    process = subprocess.Popen(
        [*LOG_COMMAND, "show", "--start", start, "--end", end, "--info", "--debug", "--loss",
         "--style", "ndjson", *filters],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    data = bytearray()
    try:
        fd = process.stdout.fileno()
        while (remaining := deadline - time.monotonic()) > 0 and select.select([fd], [], [], remaining)[0]:
            chunk = os.read(fd, 8192)
            if not chunk:
                break
            data.extend(chunk)
            if len(data) > MAX_LOG_BYTES:
                raise ValueError("Native diagnostics exceeded their limit")
        else:
            raise LogQueryTimeout
        if process.wait(timeout=max(0, deadline - time.monotonic())):
            raise ValueError("Native diagnostics are unavailable")
    except subprocess.TimeoutExpired:
        raise LogQueryTimeout from None
    finally:
        try:
            process.stdout.close()
        finally:
            if process.poll() is None:
                process.kill()
                try:
                    process.wait(timeout=max(0, reap_deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    raise LogQueryTimeout from None
    if data and not data.endswith(b"\n"):
        raise ValueError("Invalid native diagnostics")
    events = [json.loads(line) for line in data.splitlines()]
    if not all(isinstance(event, dict) for event in events):
        raise ValueError("Invalid native diagnostics")
    # EOF and a successful exit can still leave a complete line but an incomplete snapshot.
    if not events or "finished" not in events[-1] or any("finished" in event for event in events[:-1]):
        raise ValueError("Native diagnostics did not include a final completion record")
    if time.monotonic() >= deadline:
        raise LogQueryTimeout
    return events[:-1]


def ipc_loss_predicate():
    """Preserve textual and attributed loss reports through the log filter."""
    helpers = ", ".join(json.dumps(name) for name in sorted(AUTH_HELPERS))
    subsystems = ", ".join(json.dumps(name) for name in sorted(AUTH_SUBSYSTEMS))
    return (
        '((eventMessage CONTAINS[c] " dropped" OR eventMessage CONTAINS[c] " lost")'
        ' AND (eventMessage CONTAINS[c] "log " OR eventMessage CONTAINS[c] "trace "))'
        # A structured loss record can have only helper or subsystem attribution.
        f" OR (process IN {{{helpers}}} OR subsystem IN {{{subsystems}}})"
    )


def ipc_predicate(marker, pid, authenticated, *, provider_trace=False):
    """Select the witnesses, relevant IPC and auth evidence, and log loss."""
    denials = f'eventMessage CONTAINS "({pid}) deny("'
    if authenticated:
        denials += " OR " + " OR ".join(
            f'eventMessage BEGINSWITH "Sandbox: {name}("' for name in sorted(AUTH_HELPERS)
        )
    witnesses = f'(eventMessage == "{marker}:start" OR eventMessage == "{marker}:end")'
    loss = ipc_loss_predicate()
    predicate = (
        f'{witnesses} OR (eventMessage BEGINSWITH "Sandbox: "'
        f' AND eventMessage CONTAINS " mach-lookup " AND ({denials})) OR {loss}'
    )
    if authenticated and not provider_trace:
        # The PID channel must be covered within the same two witnesses.
        predicate += f" OR (processID == {pid})"
    return predicate


def ipc(start, end, marker, pid, authenticated, *, provider_trace=False, deadline=None):
    """Read unified-log events in a separate process and emit a verdict only."""
    predicate = ipc_predicate(marker, pid, authenticated, provider_trace=provider_trace)
    # The supervisor supplies the remaining campaign or dedicated host-check budget.
    deadline = deadline if deadline is not None else time.monotonic() + IPC_QUERY_SECONDS
    seen = IpcEvidence()
    while True:
        events = log_events(start, end, "--predicate", predicate, deadline=deadline, query_timeout=None)
        try:
            verdict = ipc_from_events(events, marker, pid, authenticated, provider_trace=provider_trace, seen=seen)
        except IpcEvidencePending:
            time.sleep(min(0.1, max(0, deadline - time.monotonic())))
            if time.monotonic() >= deadline:
                raise
        else:
            if time.monotonic() >= deadline:
                raise LogQueryTimeout
            return verdict


def stream_command(marker):
    """Select one fixture window and preserve both native loss channels."""
    messages = ", ".join(json.dumps(f"{marker}:{edge}") for edge in ("ready", "start", "end"))
    evidence = json.dumps(f"{marker}:evidence ")
    # log exposes lossEvent in the predicate and reports live transport drops
    # through a separate callback, enabled by default without --ignore-dropped.
    predicate = (
        f'(process == "logger" AND (eventMessage IN {{{messages}}} OR eventMessage BEGINSWITH {evidence}))'
        ' OR (type == "lossEvent") OR (eventType == "droppedEvent")'
        f' OR (process == "logd" AND eventMessage MATCHES[c] {json.dumps(STREAM_LOGD_LOSS)})'
        ' OR (process == "securityd" AND eventMessage ==[c] "Unified log events were lost")'
    )
    return [*LOG_COMMAND, "stream", "--style", "ndjson", "--info", "--debug", "--predicate", predicate]


def fixture_ipc_messages(marker, pid):
    """Return the two exact records emitted by the authenticated fixture."""
    prefix = f"{marker}:evidence "
    return {
        StreamFailure.DENIAL: f"{prefix}Sandbox: fixture({pid}) deny(1) mach-lookup com.apple.securityd",
        StreamFailure.REFRESH: f"{prefix}refresh token requested",
    }


def stream_ipc_events(marker, deadline, ready, expected):
    """Capture privately from subscription proof through a drained SIGINT shutdown."""
    process = None
    events = []
    remaining = MAX_LOG_BYTES
    beacon_at = 0.0
    observed = set()
    missing = None
    stage = StreamFailure.BEACON
    finished = banner_seen = False

    def emit(edge):
        try:
            emit_ipc_marker(marker, edge, min(2, max(0, deadline - time.monotonic())))
        except (OSError, subprocess.SubprocessError):
            raise IpcStreamError(StreamFailure.EMIT) from None

    try:
        # A SIGTERM delivered during spawn must wait until cleanup owns the child.
        original_mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
        try:
            process = subprocess.Popen(
                stream_command(marker), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
        except OSError:
            raise IpcStreamError(StreamFailure.LAUNCH) from None
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, original_mask)
        stdout = process.stdout.fileno()
        streams = {stdout: bytearray(), process.stderr.fileno(): bytearray()}
        while streams:
            now = time.monotonic()
            if now >= deadline:
                raise IpcStreamError(stage)
            if stage == StreamFailure.BEACON and now >= beacon_at:
                emit("ready")
                beacon_at = time.monotonic() + IPC_BEACON_SECONDS
            wake = min(deadline, beacon_at) if stage == StreamFailure.BEACON else deadline
            for fd in select.select(list(streams), [], [], max(0, wake - time.monotonic()))[0]:
                chunk = os.read(fd, 8192)
                partial = streams[fd]
                if not chunk:
                    if partial:
                        raise IpcStreamError(StreamFailure.FRAMING)
                    del streams[fd]
                    continue
                remaining -= len(chunk)
                if remaining < 0:
                    raise IpcStreamError(StreamFailure.LIMIT)
                lines = (partial + chunk).split(b"\n")
                streams[fd] = lines.pop()
                for line in lines:
                    if line.startswith(STREAM_DROP_NOTICE.encode()):
                        raise IpcStreamError(StreamFailure.LOSS)
                    if fd == stdout and not line.strip():
                        # The NDJSON formatter separates the last event and footer with a blank line.
                        continue
                    if (
                        fd == stdout and not banner_seen and not events
                        and re.fullmatch(rb'Filtering the log data using ".+"', line)
                    ):
                        banner_seen = True
                        continue
                    if fd != stdout:
                        raise IpcStreamError(StreamFailure.DIAGNOSTIC)
                    if finished:
                        raise IpcStreamError(StreamFailure.FOOTER)
                    try:
                        event = json.loads(line)
                    except (ValueError, RecursionError):
                        raise IpcStreamError(StreamFailure.RECORD) from None
                    if not isinstance(event, dict):
                        raise IpcStreamError(StreamFailure.RECORD)
                    if "finished" in event:
                        count = event.get("count")
                        if (
                            stage != StreamFailure.SHUTDOWN or set(event) != {"finished", "count"}
                            or type(event["finished"]) is not int or event["finished"] != 1
                            or type(count) is not int
                        ):
                            raise IpcStreamError(StreamFailure.FOOTER)
                        if count != len(events):
                            raise IpcStreamError(StreamFailure.COUNT)
                        finished = True
                        continue
                    message = event.get("eventMessage", "")
                    if not isinstance(message, str) or not isinstance(event.get("eventType"), str):
                        raise IpcStreamError(StreamFailure.RECORD)
                    if (
                        "lossCount" in event or log_loss(event, message)
                        or message.startswith(STREAM_DROP_NOTICE)
                        or re.fullmatch(STREAM_LOGD_LOSS, message, re.I)
                    ):
                        raise IpcStreamError(StreamFailure.LOSS)
                    if event["eventType"] not in STREAM_EVENT_TYPES:
                        raise IpcStreamError(StreamFailure.RECORD)
                    if "processID" in event and (type(event["processID"]) is not int or event["processID"] < 0):
                        raise IpcStreamError(StreamFailure.RECORD)
                    events.append(event)
                    if event.get("processImagePath") != LOGGER_IMAGE:
                        continue
                    if (
                        event.get("processID", 0) <= 0 or type(event.get("machTimestamp")) is not int
                        or event["machTimestamp"] <= 0
                    ):
                        raise IpcStreamError(StreamFailure.RECORD)
                    if stage == StreamFailure.BEACON and message == f"{marker}:ready":
                        stage = StreamFailure.START
                        emit("start")
                    elif stage == StreamFailure.START and message == f"{marker}:start":
                        stage = StreamFailure.END
                        ready()
                    if message.startswith(f"{marker}:evidence "):
                        record = (event["processID"], message)
                        observed.add(record)
                        if missing is not None:
                            missing.pop(record, None)
                    if stage == StreamFailure.END and message == f"{marker}:end":
                        missing = {record: reason for record, reason in expected().items() if record not in observed}
                    if missing is not None and stage != StreamFailure.SHUTDOWN:
                        if missing:
                            stage = next(iter(missing.values())) if len(missing) == 1 else StreamFailure.FIXTURE_RECORDS
                        else:
                            stage = StreamFailure.SHUTDOWN
                            if time.monotonic() >= deadline:
                                raise IpcStreamError(stage)
                            if process.poll() is not None:
                                raise IpcStreamError(StreamFailure.MISSING_FOOTER)
                            process.send_signal(signal.SIGINT)
        if process.wait(timeout=max(0, deadline - time.monotonic())):
            raise IpcStreamError(StreamFailure.EXIT)
        if not finished:
            raise IpcStreamError(StreamFailure.MISSING_FOOTER if stage == StreamFailure.SHUTDOWN else stage)
        if time.monotonic() >= deadline:
            raise IpcStreamError(stage)
        return events
    except subprocess.TimeoutExpired:
        raise IpcStreamError(stage) from None
    except OSError:
        raise IpcStreamError(StreamFailure.IO) from None
    finally:
        if process is not None:
            try:
                if process.poll() is None:
                    process.kill()
                    try:
                        process.wait(timeout=LOG_REAP_SECONDS)
                    except subprocess.TimeoutExpired:
                        raise IpcStreamError(StreamFailure.REAP) from None
            finally:
                process.stdout.close()
                process.stderr.close()


def stream_ipc(marker, deadline, logger_fixture):
    """Return only the readiness handshake and reduced fixture verdict."""
    pid = None

    def expected():
        nonlocal pid
        try:
            frames = list(reply_frames(sys.stdin.buffer, deadline))
        except (OSError, ValueError, RecursionError):
            raise IpcStreamError(StreamFailure.PID) from None
        if len(frames) != 1 or set(frames[0]) != {"pid"} or type(pid := frames[0]["pid"]) is not int or pid <= 0:
            raise IpcStreamError(StreamFailure.PID)
        if not logger_fixture:
            return {}
        return {(pid, message): reason for reason, message in fixture_ipc_messages(marker, pid).items()}

    events = stream_ipc_events(marker, deadline, lambda: print("ready", flush=True), expected)
    return stream_ipc_verdict(events, marker, pid, logger_fixture)


def stream_ipc_verdict(events, marker, pid, logger_fixture):
    """Reduce the full validated capture in emission order."""
    try:
        # The stream can deliver records from different processes out of order.
        # Filter only after validation and loss checks have covered the capture.
        prefix = f"{marker}:evidence "
        logger_events = []
        for event in events:
            if event.get("processImagePath") != LOGGER_IMAGE:
                continue
            message = event.get("eventMessage", "")
            if message.startswith(prefix):
                # The namespace narrows collection. PID attribution remains in the reducer.
                event = dict(event, eventMessage=message.removeprefix(prefix))
            elif message not in (f"{marker}:start", f"{marker}:end"):
                continue
            logger_events.append(event)
        logger_events.sort(key=lambda event: event["machTimestamp"])
        start, end = ipc_bounds(logger_events, marker, witness_image=LOGGER_IMAGE)
        if start == -1 or end is None or start >= end:
            raise IpcStreamError(StreamFailure.COVERAGE)
        bounds = logger_events[start]["machTimestamp"], logger_events[end]["machTimestamp"]
        if bounds[0] == bounds[1] or any(
            event["processID"] == pid and event["machTimestamp"] in bounds
            for index, event in enumerate(logger_events) if index not in (start, end)
        ):
            raise IpcStreamError(StreamFailure.COVERAGE)
        if logger_fixture:
            messages = {event["eventMessage"] for event in logger_events[start + 1:end] if event["processID"] == pid}
            for reason, expected in fixture_ipc_messages(marker, pid).items():
                if expected.removeprefix(prefix) not in messages:
                    raise IpcStreamError(reason)
        return ipc_from_events(logger_events, marker, pid, logger_fixture, logger_fixture=True)
    except IpcStreamError:
        raise
    except ValueError:
        raise IpcStreamError(StreamFailure.COVERAGE) from None


def cancel_stream(_signal, _frame):
    """Unwind through stream cleanup if the supervisor aborts the fixture."""
    raise IpcStreamError(StreamFailure.CANCELLED)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["ipc"]:
            start, end, marker, pid, mode, deadline = sys.argv[2:]
            print(json.dumps(ipc(start, end, marker, int(pid), mode in {"auth", "trace"},
                                 provider_trace=mode == "trace",
                                 deadline=float(deadline))))
            code = 0
        elif sys.argv[1:2] == ["ipc-stream"]:
            marker, deadline, mode = sys.argv[2:]
            signal.signal(signal.SIGTERM, cancel_stream)
            print(json.dumps(stream_ipc(marker, float(deadline), mode == "logger-auth")))
            code = 0
        elif sys.argv[1:2] == ["trace"]:
            code = read_auth_trace(0, float(sys.argv[2]), {"thread/start", "thread/resume"})
        elif sys.argv[1:2] in (["account"], ["backend"]):
            code = account(sys.argv[3:], deadline=float(sys.argv[2]),
                           signed_out=sys.argv[1] == "backend", report_pid=True)
        else:
            code = account(sys.argv[1:])
    except IpcStreamError as error:
        code = error.code
    except LogQueryTimeout:
        code = IPC_LOG_TIMEOUT
    except IpcEvidencePending:
        code = IPC_EVIDENCE_MISSING
    except (OSError, ValueError, RecursionError, subprocess.SubprocessError):
        code = 125
    sys.exit(code)
