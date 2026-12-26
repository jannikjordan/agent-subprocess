"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` runs one operation on one core process. Its parts
follow docs/protocol/transport.md and docs/protocol/deadlines.md: the resolver (`resolve_core`), the launch
(`_spawn`), the single stdin writer (`_write`), the handshake (`_on_hello`),
the stdout reader (`_read`) and the decision (`decide`), which alone turns
the recorded facts into an outcome, watchdog included. Every path, internal
failures included, settles the operation exactly once. The process itself
has one owner from launch to reaping, `_CoreProcess`, whose thread reaps it
on every platform whether or not the caller's loop still runs; reaping never
delays the caller.

Loop shutdown (`asyncio.run` cancelling the remaining tasks) and any other
cancellation of the lifecycle count as a cancel of the operation: the
lifecycle stays the owner until the core exits or the watchdog expires, so
shutdown waits at most that long. On Windows expiry kills the core and the
lifecycle serves it until the exit confirms the kill. A POSIX core still
running at expiry, left to finish its own provider cleanup, and a Windows
core the OS refused to kill are let go: the SDK closes its pipes, forgets
the operation and leaves the process to its `_CoreProcess`.

Frames hold prompts and answers, so nothing here logs or raises their
contents. Core stderr is drained and discarded.
"""

import asyncio
import itertools
import logging
import math
import os
import select
import stat
import subprocess
import threading
import time
import weakref
from collections.abc import Awaitable, Callable, Mapping, Sequence
from contextvars import copy_context
from dataclasses import dataclass, field, replace
from enum import Enum, auto
from pathlib import Path
from typing import Any

from ._auth import AuthEvent, AuthFrames, AuthOperation
from ._models import AppToolsServers, Prompt, ProviderInfo, RunError, RunEvent, RunRequest, RunResult, SessionRequest
from ._session_events import SessionFailure, SessionResult
from ._session_wire import AGENT_APPROVALS_FEATURE, SessionFrames, SessionOpenEncodings, prepare_open_session
from ._trust import TrustOperation
from ._install import WINDOWS_INSTALL, InstallOperation
from ._update import UpdateOperation
from ._wire import (
    CANCEL_FRAME,
    Finished,
    Hello,
    InboundFrames,
    LineReader,
    MAX_OUTBOUND_FRAME_BYTES,
    MissingCoreFeature,
    WireError,
    encode_list_providers,
    prepare_run,
)
from ._wire import _PROVIDERS, _STATUS_OF_CODE, _deadline

if os.name == "nt":
    from asyncio import windows_utils

CORE_NAME = "agent-subprocess-core.exe" if os.name == "nt" else "agent-subprocess-core"
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
WATCHDOG_SECONDS = 30.0
_SESSION_HANDSHAKE_SECONDS = 120.0
_DEFER_SESSION_OPEN_FLUSH = os.name == "nt"
# Windows kills the core at watchdog expiry; POSIX leaves it to exit on its own.
_KILL_AT_EXPIRY = os.name == "nt"
_READ_CHUNK = 256 * 1024
# The stdout reader pauses the pipe at twice this many unread bytes.
_STREAM_LIMIT = 64 * 1024
# A terminal Ctrl-C reaches only the host, whose cancellation closes the run.
_NEW_GROUP = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    if os.name == "nt"
    else {"start_new_session": True}
)
# The request is encoded once, before the core starts, with this stand-in for
# the deadline. Its JSON text is as wide as the longest positive float, and the
# remaining budget replaces it padded to the same width, so the frame size the
# 8 MiB check saw is the size written. Inside a JSON string every quote is
# escaped, so the key and number together occur only as the real member.
_DEADLINE_TOKEN = 1.2345678901234567e300
_DEADLINE_KEY = b'"deadline_seconds":'
_TOKEN_TEXT = _DEADLINE_KEY + repr(_DEADLINE_TOKEN).encode()
_INTERRUPTED = {
    "cancelled": "The run was cancelled.",
    "timeout": "The run exceeded its deadline.",
}
_HANDSHAKE_FAILED = "The core did not complete the protocol handshake."
_EXITED = "The core exited without a result."
_EXPIRED = "The core did not finish within the watchdog period."
_INTERNAL = "The SDK failed while it handled the core."
_LOG = logging.getLogger("agent_subprocess")
# asyncio keeps only weak references to tasks; a lifecycle still serving a
# core must not be collected while it waits.
_LIVE: set[asyncio.Task] = set()


class _BundledCore(Enum):
    DEFAULT = auto()


CoreLocation = Path | _BundledCore


def configured_core() -> CoreLocation:
    """Capture and validate the override, deferring bundled lookup to startup.

    `AGENT_SUBPROCESS_CORE_PATH` is trusted deployment input. An empty,
    relative or NUL-containing value raises `ValueError`. Whether the file
    can run is checked at launch, so that failure is a `core_error` result.
    The core is never searched on `PATH`.
    """
    configured = os.environ.get(CORE_PATH_VARIABLE)
    if configured is None:
        return _BundledCore.DEFAULT
    if "\0" in configured or not Path(configured).is_absolute():
        raise ValueError(f"{CORE_PATH_VARIABLE} must be an absolute path to the core.")
    return Path(configured)


def _bundled_core() -> Path:
    return Path(__file__).resolve().parent / "_core" / CORE_NAME


def resolve_core() -> Path:
    """Resolve the override or bundled core for synchronous release checks."""
    core = configured_core()
    return _bundled_core() if core is _BundledCore.DEFAULT else core


def core_path() -> Path | None:
    """The resolved core when it is a file, else None (the release scripts' view)."""
    path = resolve_core()
    return path if path.is_file() else None


def _cannot_run(core: Path) -> str:
    """The `core_error` message for a core that cannot start: its path and the fix."""
    return (
        f"The core {core} is missing or cannot be started. Install a platform "
        "wheel of agent-subprocess from its GitHub release, which bundles the "
        f"core, or set {CORE_PATH_VARIABLE} to a built core."
    )


def _runnable(core: Path) -> bool:
    try:
        return stat.S_ISREG(os.stat(core).st_mode) and os.access(core, os.X_OK)
    except (OSError, ValueError):
        return False


@dataclass(frozen=True, slots=True)
class RunOperation:
    """One run: its frame, its inbound checks and its synthesized results."""

    run_id: str
    request: RunRequest
    executable: object = None
    startup_error: RunError | None = field(default=None, kw_only=True)

    @property
    def configured(self) -> bool:
        """Only requests that reach the configured driver use its control lane."""
        return (self.request.permissions == "user_cli" and not self.request.max_used_percent
                and not (isinstance(self.request.prompt, Prompt) and self.request.prompt.images))

    @property
    def budget(self) -> object:
        return self.request.deadline_seconds

    def prepare(
        self, seconds: float, host_cwd: str | OSError | None = None,
    ) -> tuple[bytes, frozenset[str]]:
        if self.startup_error is not None:
            raise WireError(self.startup_error.code, self.startup_error.message)
        request = replace(self.request, deadline_seconds=seconds)
        return prepare_run(self.run_id, request, _host_relative(self.executable, host_cwd))

    def inbound(self, opt_ins: frozenset[str]) -> InboundFrames:
        return InboundFrames(
            self.run_id, self.request.provider, opt_ins, self.request.reports,
            thresholds=self.request.max_used_percent, on_unavailable=self.request.on_unavailable,
        )

    def failure(self, error: RunError) -> Finished:
        status = _STATUS_OF_CODE.get(error.code, "failed")
        return Finished(RunResult(self.run_id, self.request.provider, status, error=error), synthesized=True)


def _host_relative(executable: object, host_cwd: str | OSError | None) -> object:
    """Resolve a relative program against the host's directory, as before the core.

    `Client` accepts only absolute programs; a session built directly may
    still name one relative to the host process, which the core, whose
    path checks are absolute-only, could not resolve. It is resolved when
    the operation is prepared, against the directory in effect then. The
    path is not required to exist: the core reports a missing one as
    `cli_missing`. A value that is not a path is left for the wire to reject.
    """
    if executable is None:
        return None
    items = (
        tuple(executable)
        if isinstance(executable, Sequence) and not isinstance(executable, str)
        else (executable,)
    )
    if not items:
        return executable
    try:
        program = os.fspath(items[0])  # type: ignore[call-overload]
    except Exception:  # __fspath__ is the caller's code, so anything can fail
        return executable
    if not isinstance(program, str) or not program or "\0" in program:
        return executable
    path = Path(program)
    if not path.is_absolute():
        if isinstance(host_cwd, OSError):
            raise host_cwd
        if host_cwd is not None:
            path = Path(host_cwd) / path
        try:
            program = str(path.resolve())
        except (OSError, RuntimeError):
            program = os.path.abspath(path)
    return (program, *items[1:])


@dataclass(frozen=True, slots=True)
class InventoryOperation:
    """One provider inventory, always answered with the codex and claude entries."""

    include_usage: bool
    deadline_seconds: float
    executables: Mapping | None = None
    operation: str | None = None
    include_models: bool = False

    @property
    def budget(self) -> object:
        return self.deadline_seconds

    def frame(self, seconds: float) -> bytes:
        return encode_list_providers(self.include_usage, seconds, self.executables, self.operation, self.include_models)

    def inbound(self) -> InboundFrames:
        features = {"auth"} if self.operation == "auth" else set()
        if self.include_models:
            features.add("model_catalog")
        return InboundFrames(opt_ins=frozenset(features))

    def failure(self, error: RunError) -> Finished:
        usage = "unavailable" if self.include_usage is True else "not_requested"
        return Finished(
            tuple(ProviderInfo(name, usage_status=usage, error=error,
                               model_catalog_error=error if self.include_models else None) for name in _PROVIDERS)
        )


@dataclass(frozen=True, slots=True)
class SessionOperation:
    """The session handshake and its distinct terminal result."""

    session_ref: str
    request: SessionRequest
    executable: object = None

    def frame(self) -> SessionOpenEncodings:
        return prepare_open_session(self.session_ref, self.request, self.executable)

    def inbound(self) -> SessionFrames:
        return SessionFrames(
            self.session_ref, self.request.provider, approval_mode=self.request.approval_mode,
            ephemeral=self.request.session == "ephemeral", policy=self.request.approval_policy is not None,
            app_tools=self.request.permissions == "app_tools",
            app_tools_multi_server=isinstance(self.request.app_tools, AppToolsServers),
            app_tools_system_prompt=self.request.system_prompt is not None,
        )

    def failure(self, error: RunError) -> Finished:
        status = {"cancelled": "cancelled", "timeout": "timed_out"}.get(error.code, "failed")
        return Finished(SessionResult(
            self.session_ref, self.request.provider, status,
            SessionFailure(error.code, error.message, error.reason, error.tool, error.remedy), None,
        ))

    @staticmethod
    def finished(frame: dict[str, Any]) -> Finished:
        record = frame["session"]
        error = record["error"]
        return Finished(SessionResult(
            record["session_ref"], record["provider"], record["status"],
            None if error is None else SessionFailure(**error), record["native_session_id"],
            auth_source=record.get("auth_source"),
        ))


Operation = RunOperation | InventoryOperation | SessionOperation | AuthOperation | TrustOperation | InstallOperation | UpdateOperation
Sink = Callable[[RunEvent | AuthEvent | Finished], None]
SessionSink = Callable[[dict[str, Any], int], Awaitable[None]]


class RequestFrame:
    """The encoded request, with a fixed-width slot for the deadline.

    All encoding and copying happens here, before the core starts; stamping
    the remaining budget only overwrites the slot in place, so nothing slow
    runs between the last clock check and the write.
    """

    __slots__ = ("data", "_slot", "opt_ins")

    def __init__(self, frame: bytes, opt_ins: frozenset[str] = frozenset()):
        self.opt_ins = opt_ins
        if frame.count(_TOKEN_TEXT) != 1:  # the encoder's own layout, never the caller's data
            raise AssertionError("The request frame does not hold one deadline.")
        start = frame.index(_TOKEN_TEXT) + len(_DEADLINE_KEY)
        self.data = bytearray(frame)
        self._slot = slice(start, start + len(_TOKEN_TEXT) - len(_DEADLINE_KEY))

    def __len__(self) -> int:
        return len(self.data)

    def stamp(self, seconds: float) -> bytearray:
        """The frame with `seconds` in the slot, padded to the same size."""
        self.data[self._slot] = repr(seconds).encode().ljust(self._slot.stop - self._slot.start)
        return self.data


def prepare(operation: RunOperation | InventoryOperation | AuthOperation | TrustOperation | InstallOperation | UpdateOperation) -> tuple[float, RequestFrame]:
    """Validate the budget and encode the request once, deadline left open.

    Raises `WireError` (`invalid_request`) for anything that cannot be sent.
    """
    budget = _deadline(operation.budget)
    return budget, _request_frame(operation)


def _request_frame(
    operation: RunOperation | InventoryOperation | AuthOperation | TrustOperation | InstallOperation | UpdateOperation, host_cwd: str | OSError | None = None,
) -> RequestFrame:
    if isinstance(operation, RunOperation):
        return RequestFrame(*operation.prepare(_DEADLINE_TOKEN, host_cwd))
    return RequestFrame(operation.frame(_DEADLINE_TOKEN))


def with_deadline(frame: RequestFrame, seconds: float) -> bytes:
    """A copy of `frame` stamped with `seconds`."""
    return bytes(frame.stamp(seconds))


# An instant is (loop time, observation number): events on one clock tick
# keep the order the transport observed them in.
Instant = tuple[float, int]
# The scheduled deadline comes before every observation on its own tick.
_DEADLINE_ORDER = -1
_NEVER: Instant = (math.inf, 0)


@dataclass(slots=True)
class Facts:
    """What happened to one operation, each at the instant it was observed.

    The transport only records facts; `decide` alone turns them into an
    outcome and a cleanup step, so every settle point applies the same rules.
    """

    deadline: float = math.inf
    # "pending" until the launch ends, then "running" or "never".
    process: str = "pending"
    rejected: RunError | None = None
    internal_at: Instant | None = None
    cancelled_at: Instant | None = None
    hello_at: Instant | None = None
    # The first handshake failure (bad first frame, EOF before hello, launch).
    handshake_error: tuple[Instant, str | RunError] | None = None
    cancel_written_at: Instant | None = None
    stdin_closed_at: Instant | None = None
    close_started_at: Instant | None = None
    exited_at: Instant | None = None
    reader_paused: bool = False
    reader_resumed_at: Instant | None = None
    # Stdout ended or the SDK closed its read handle.
    eof: bool = False
    finished: Finished | None = None
    # Why the core broke the protocol after the handshake.
    problem: str | None = None
    session_failure: RunError | None = None


@dataclass(frozen=True, slots=True)
class Decision:
    """The outcome for a set of facts at one instant, and what to do meanwhile.

    The outcome counts only the first time it is not None; the cleanup
    fields keep applying after that, until the core is reaped and its
    stdout is closed.
    """

    outcome: RunError | Finished | None = None
    at: str = ""
    # The handshake succeeded.
    greeted: bool = False
    # The budget to send, if the request may be written now: what is left
    # now, on the SDK's clock. The core counts it from the frame's receipt.
    budget: float | None = None
    # The handshake failed: kill the core once it is attached.
    terminate: bool = False
    # The code of the first handshake cause, which a `terminate` arm stands for.
    cause: str | None = None
    # The watchdog ran out: stop serving the core.
    expire: bool = False
    # (instant, trigger) of the one watchdog arm, once there is one.
    armed: tuple[Instant, str] | None = None
    deadline_passed: bool = False
    # When the decision can next change by time alone.
    wake: float | None = None


def decide(facts: Facts, now: float, watchdog: float) -> Decision:
    """Decide the operation's outcome and cleanup from `facts` as of `now`.

    Pure. An elapsed deadline counts from the deadline instant, whether or
    not its timer ran, and a watchdog counts from its first trigger's
    instant, so a callback still queued behind a slow frame changes nothing.
    Before the handshake the first of cancel, deadline and handshake failure
    wins, the core is terminated and the watchdog arms at that instant; the
    cause settles once no core runs. After it, the first of the deadline,
    the cancel write, giving up stdin and the core's exit arms the watchdog,
    and the operation settles at a validated `finished` or once stdout EOF
    and the exit were both observed. The request may be written only before
    the deadline, with the budget left at that instant.
    Expiry settles as `core_error` and takes precedence; until stdout is
    closed and the core reaped, the watchdog keeps running after any
    settlement.
    """
    if facts.rejected is not None:
        return Decision(facts.rejected, "request")
    passed = now >= facts.deadline
    deadline = (facts.deadline, _DEADLINE_ORDER) if passed else None
    hello = facts.hello_at or _NEVER
    causes = [
        (at, error)
        for at, error in (
            (facts.cancelled_at, _interrupted("cancelled")),
            (deadline, _interrupted("timeout")),
            *_handshake_failure(facts),
        )
        if at is not None and at < hello
    ]
    first = min(causes, key=lambda cause: cause[0]) if causes else None
    greeted = facts.hello_at is not None and first is None
    started = facts.process != "never"
    if greeted:
        exit_arm = facts.exited_at
        if facts.reader_paused:
            exit_arm = None
        elif exit_arm is not None and facts.reader_resumed_at is not None:
            exit_arm = max(exit_arm, facts.reader_resumed_at)
        triggers = (
            (deadline, "deadline"),
            (facts.cancel_written_at, "cancel"),
            (facts.stdin_closed_at, "stdin_close"),
            (facts.close_started_at, "close"),
            (exit_arm, "core_exit"),
        )
    else:
        triggers = (
            (first[0] if first is not None and started else None, "terminate"),
            (facts.stdin_closed_at, "stdin_close"),
            (facts.exited_at, "core_exit"),
        )
    armed = min(((at, cause) for at, cause in triggers if at is not None), default=None)
    expiry = None if armed is None else armed[0][0] + watchdog
    expired = expiry is not None and now >= expiry
    cleaned = not started or facts.exited_at is not None and facts.eof
    outcome, at = _outcome(facts, first, greeted, expired, deadline)
    wakes = [] if cleaned or expired or expiry is None else [expiry]
    if outcome is None and not passed and math.isfinite(facts.deadline):
        wakes.append(facts.deadline)
    writable = greeted and outcome is None and not passed
    return Decision(
        outcome,
        at,
        greeted=greeted,
        budget=facts.deadline - now if writable else None,
        terminate=first is not None and started and facts.exited_at is None,
        cause=None if first is None else first[1].code,
        expire=expired,
        armed=armed,
        deadline_passed=passed,
        wake=min(wakes, default=None),
    )


def _outcome(facts: Facts, first, greeted: bool, expired: bool, deadline) -> tuple:
    """The outcome and where it settles, or (None, "") while it is still open."""
    if expired:
        return RunError("core_error", _EXPIRED), "expiry"
    if facts.internal_at is not None:
        return RunError("core_error", _INTERNAL), "internal"
    if not greeted:
        if first is not None and (facts.process == "never" or facts.exited_at is not None):
            return first[1], "handshake"
        return None, ""
    if facts.finished is not None:
        return facts.finished, "finished"
    if facts.eof and facts.exited_at is not None:
        if facts.session_failure is not None:
            return facts.session_failure, "session_failure"
        interruptions = [
            (at, code)
            for at, code in ((facts.cancelled_at, "cancelled"), (deadline, "timeout"))
            if at is not None
        ]
        if interruptions:
            return _interrupted(min(interruptions)[1]), "eof_and_exit"
        return RunError("core_error", facts.problem or _EXITED), "eof_and_exit"
    return None, ""


def _interrupted(code: str) -> RunError:
    return RunError(code, _INTERRUPTED[code])


def _handshake_failure(facts: Facts) -> list[tuple[Instant, RunError]]:
    if facts.handshake_error is None:
        return []
    at, message = facts.handshake_error
    return [(at, message if isinstance(message, RunError) else RunError("core_error", message))]


class _CorePipe(asyncio.Protocol):
    """Connects one of the core's pipes to its transport; stderr is dropped.

    The transport learns of the pipe at `connection_made`, before the
    launch attaches the core, so an EOF while a later pipe still connects
    is never lost; the core's owner learns when the loop closed it.
    """

    def __init__(self, owner: "CoreTransport", process: "_CoreProcess", fd: int):
        process.reserve(fd)
        self._owner = owner
        self._process = process
        self._fd = fd

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self._owner._on_pipe_made(self._fd, transport)

    def data_received(self, data: bytes) -> None:
        if self._fd == 1:
            self._owner._stdout.feed_data(data)

    def connection_lost(self, exc: Exception | None) -> None:
        self._owner._on_pipe_closed(self._fd)
        # asyncio closes its handle after calling this protocol method.
        self._owner._loop.call_soon(self._process.unpiped, self._fd)

    def resume_writing(self) -> None:
        self._owner._on_flushed()


def _windows_has_console() -> bool:
    """Check attachment to the caller's Windows console."""
    import ctypes

    pid = ctypes.c_uint32()
    return ctypes.windll.kernel32.GetConsoleProcessList(ctypes.byref(pid), 1) != 0


def _windows_creation_flags(has_console: bool, new_group: int, detached: int) -> int:
    """Inherit an existing console or start the core without a console."""
    return new_group if has_console else new_group | detached


def _spawn_core(core: Path, *, inherit_terminal: bool = False) -> tuple[subprocess.Popen, tuple]:
    """Start the core with three pipes; return it and the SDK's pipe ends."""
    if os.name == "nt":
        flags = _windows_creation_flags(
            _windows_has_console(), subprocess.CREATE_NEW_PROCESS_GROUP, subprocess.DETACHED_PROCESS,
        )
        return _spawn_overlapped([str(core)], bufsize=0, creationflags=flags)
    group = _NEW_GROUP
    if inherit_terminal:
        # Keep the caller's session and terminal. A separate process group
        # keeps core shutdown signals scoped to the core.
        group = {"process_group": 0}
    popen = subprocess.Popen(
        [str(core)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        **group,
    )
    return popen, (popen.stdin, popen.stdout, popen.stderr)


def _spawn_overlapped(argv: list[str], **options) -> tuple[subprocess.Popen, tuple]:
    """Windows: start `argv` with overlapped parent ends, as the proactor needs.

    Every handle is owned from its creation, so a pipe or launch that fails
    part way closes all that were made before it.
    """
    import msvcrt
    import _winapi

    owned: list[int] = []  # raw handles to close on failure
    parents = []
    child_fds: list[int] = []
    try:
        for fd in (0, 1, 2):
            # The SDK writes stdin and reads stdout and stderr.
            pair = windows_utils.pipe(overlapped=(False, True) if fd == 0 else (True, False), duplex=fd == 0)
            owned.extend(pair)
            child, parent = pair if fd == 0 else pair[::-1]
            child_fds.append(msvcrt.open_osfhandle(child, os.O_RDONLY if fd == 0 else 0))
            owned.remove(child)  # the descriptor owns it now
            parents.append(windows_utils.PipeHandle(parent))
            owned.remove(parent)  # the wrapper owns it now
        pipes = tuple(parents)
        popen = subprocess.Popen(argv, stdin=child_fds[0], stdout=child_fds[1], stderr=child_fds[2], **options)
    except BaseException:
        for parent in parents:
            _close_resource(parent.close)
        for handle in owned:
            _close_resource(_winapi.CloseHandle, handle)
        raise
    finally:
        for descriptor in child_fds:
            # A close error must not discard a successfully created child.
            _close_resource(os.close, descriptor)
    return popen, pipes


def _close_resource(close: Callable, *args) -> None:
    """Give each resource its own close attempt during cleanup."""
    try:
        close(*args)
    except Exception as error:
        _LOG.debug("A core handle close failed: %s.", type(error).__name__)


def _pipe_closed(pipe) -> bool:
    return pipe.handle is None if os.name == "nt" else pipe.closed


class _ExitWatch:
    """Waits for a POSIX child's exit, with a timeout, without reaping it.

    A pidfd on Linux, a kqueue exit filter on macOS (whose Python lacks
    `waitid` before 3.13). A child that already exited cannot be watched
    (`ESRCH`) and counts as exited. `open` returns None where no watch can
    be set up, and `wait` raises `OSError` when the watch fails: the owner
    then polls instead.
    """

    @classmethod
    def open(cls, pid: int) -> "_ExitWatch | None":
        try:
            if hasattr(os, "pidfd_open"):
                try:
                    return cls(pidfd=os.pidfd_open(pid))
                except ProcessLookupError:
                    return cls(exited=True)
            if hasattr(select, "kqueue"):
                queue = select.kqueue()
                watch = select.kevent(
                    pid,
                    filter=select.KQ_FILTER_PROC,
                    flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                    fflags=select.KQ_NOTE_EXIT,
                )
                try:
                    queue.control([watch], 0, 0)
                except ProcessLookupError:
                    queue.close()
                    return cls(exited=True)
                except BaseException:
                    queue.close()
                    raise
                return cls(queue=queue)
        except OSError:
            pass  # no pidfds or no descriptor to spare
        return None

    def __init__(self, pidfd: int | None = None, queue=None, exited: bool = False):
        self._exited = exited
        self._pidfd = pidfd
        self._queue = queue
        self._poll = None
        if pidfd is not None:
            # `poll`, as `select` rejects descriptors past FD_SETSIZE.
            self._poll = select.poll()
            self._poll.register(pidfd, select.POLLIN)

    def wait(self, timeout: float) -> bool:
        """True once the child exited; False after `timeout` seconds."""
        if not self._exited:
            if self._poll is not None:
                events = self._poll.poll(timeout * 1000)
                failed = any(flags & (select.POLLERR | select.POLLNVAL) for _, flags in events)
            elif self._queue is not None:
                events = self._queue.control(None, 1, timeout)
                failed = any(event.flags & select.KQ_EV_ERROR for event in events)
            else:
                return False
            if failed:
                raise OSError("the exit watch failed")  # not an exit: the owner polls instead
            self._exited = bool(events)
        return self._exited

    def close(self) -> None:
        if self._pidfd is not None:
            os.close(self._pidfd)
            self._pidfd = self._poll = None
        if self._queue is not None:
            self._queue.close()
            self._queue = None


class _StartupState(Enum):
    PREPARING = auto()
    SPAWNING = auto()
    OFFERED = auto()
    ATTACHING = auto()
    ATTACHED = auto()
    STOPPING = auto()
    DONE = auto()


class _StartupEnded(Exception):
    """The owner expired the claim before the loop finished attaching pipes."""


@dataclass(frozen=True, slots=True)
class _Prepared:
    core: Path
    request: RequestFrame | bytes | SessionOpenEncodings
    inbound: InboundFrames | SessionFrames | TrustOperation | InstallOperation | UpdateOperation


@dataclass(frozen=True, slots=True)
class _StartupFailure:
    error: RunError
    at: float
    rejected: bool = False
    internal: bool = False


class _CoreProcess:
    """Prepare, start and supervise one child on its dedicated owner thread.

    The startup lock covers the offer and each transfer of a pipe to asyncio.
    No blocking work or loop scheduling runs under it. The separate reaping
    lock keeps a POSIX kill from signalling a reused PID.
    """

    CHECK = 0.25
    # Without a watch, the poll interval doubles from the first to the second.
    POLL = (0.005, 0.05)
    _clock = staticmethod(time.monotonic)

    def __init__(self, transport: "CoreTransport", host_cwd: str | OSError | None):
        self._loop = transport._loop
        self._transport = weakref.ref(transport)
        self._inputs = (transport._operation, transport._core, host_cwd)
        self._context = copy_context()
        # Relate the two clocks by their remaining durations, never by epoch.
        self._loop_at, self._owner_at = self._loop.time(), self._clock()
        self._deadline = self._owner_at + (transport._facts.deadline - self._loop_at)
        self._expiry = self._deadline + transport._watchdog_seconds
        self._startup_lock = threading.Lock()
        self._state = _StartupState.PREPARING
        self._interrupted = False
        self._offer: _Prepared | None = None
        self._report: tuple[_StartupFailure | None, int | None] | None = None
        self._changed = threading.Event()
        self._reserved: set[int] = set()
        self._kill_requests: list[str] = []
        self._close_attempts: dict[int, int] = {}
        self._lock = threading.Lock()
        self._popen: subprocess.Popen | None = None
        self._pipes: tuple = ()
        self._watch: _ExitWatch | None = None
        self._returncode: int | None = None
        self._thread = threading.Thread(target=self._run, name="agent-subprocess-core", daemon=True)

    def start(self) -> None:
        """Start the owner after the event loop has armed the startup timer."""
        self._thread.start()

    def interrupt(self, remaining: float) -> None:
        """Disallow entry into Popen and shorten the attachment cutoff."""
        expiry = self._clock() + remaining
        with self._startup_lock:
            if self._interrupted:
                return
            self._interrupted = True
            self._expiry = min(self._expiry, expiry)
        self._changed.set()

    def claim(self) -> _Prepared | None:
        """Claim a queued offer before the loop touches any raw pipe."""
        with self._startup_lock:
            if self._state is not _StartupState.OFFERED or self._clock() >= self._expiry:
                return None
            self._state = _StartupState.ATTACHING
            offer, self._offer = self._offer, None
            return offer

    def reserve(self, fd: int) -> None:
        """Reserve a raw end immediately before asyncio registers it."""
        with self._startup_lock:
            self._check_claim()
            self._reserved.add(fd)

    def attached(self) -> None:
        """Give asyncio the pipes after it has installed exit reporting."""
        with self._startup_lock:
            self._check_claim()
            self._state = _StartupState.ATTACHED
        self._changed.set()

    def _check_claim(self) -> None:
        if self._state is not _StartupState.ATTACHING or self._clock() >= self._expiry:
            raise _StartupEnded

    def stop(self, *, expired: bool = False) -> None:
        """Give up startup and let the owner clean up any child."""
        with self._startup_lock:
            if self._state in (_StartupState.ATTACHED, _StartupState.DONE):
                return
            if expired:
                self._expiry = min(self._expiry, self._clock())
            self._state = _StartupState.STOPPING
            self._offer = None
        self._changed.set()

    def _may_start(self) -> bool:
        with self._startup_lock:
            if (
                self._state is _StartupState.STOPPING or self._interrupted
                or self._loop.is_closed() or self._clock() >= self._deadline
            ):
                return False
            self._state = _StartupState.SPAWNING
            return True

    def _prepare_and_spawn(self) -> _StartupFailure | None:
        operation, core, host_cwd = self._inputs
        del self._inputs
        with self._startup_lock:
            if self._loop.is_closed() or (
                self._state is _StartupState.STOPPING and self._clock() >= self._expiry
            ):
                return None
        # A startup cancelled before validation ran still owes the caller
        # its validation result, unless the watchdog has already released it.
        try:
            request = (
                operation.frame() if isinstance(operation, SessionOperation)
                else _request_frame(operation, host_cwd)
            )
            inbound = (operation.inbound(request.opt_ins) if isinstance(operation, RunOperation)
                       else operation.inbound())
        except WireError as error:
            return self._failure(error.run_error(), rejected=True)

        if not self._may_start():
            return None
        if core is _BundledCore.DEFAULT:
            core = _bundled_core()
        if not self._may_start():
            return None
        if not _runnable(core):
            return self._failure(RunError("core_error", _cannot_run(core)))
        # This check commits process creation. An interruption after it still
        # allows a late attachment, unless the loop gives up the claim.
        if not self._may_start():
            return None
        needs_terminal = isinstance(operation, AuthOperation) and operation.needs_caller_terminal
        if os.name == "nt" and needs_terminal and not _windows_has_console():
            return self._failure(
                RunError("unsupported_setting", "Terminal sign-in needs an existing Windows console."),
                rejected=True,
            )
        try:
            inherit_terminal = (
                needs_terminal or isinstance(operation, InventoryOperation) and operation.operation == "auth"
            )
            options = {"inherit_terminal": True} if inherit_terminal else {}
            popen, self._pipes = _spawn_core(core, **options)
        except (OSError, NotImplementedError):
            return self._failure(RunError("core_error", _cannot_run(core)))
        self._popen, self.pid = popen, popen.pid
        self._thread.name = f"agent-subprocess-core-{self.pid}"
        # Open the watch before any kill can see (and inside Popen reap) the child.
        if os.name != "nt":
            self._watch = _ExitWatch.open(self.pid)
        self._await_attachment(_Prepared(core, request, inbound))
        return None

    def _failure(self, error: RunError, *, rejected: bool = False, internal: bool = False) -> _StartupFailure:
        at = self._loop_at + (self._clock() - self._owner_at)
        return _StartupFailure(error, at, rejected=rejected, internal=internal)

    def _await_attachment(self, offer: _Prepared) -> None:
        with self._startup_lock:
            if self._state is not _StartupState.SPAWNING:
                return
            if self._loop.is_closed() or self._clock() >= self._expiry:
                self._state = _StartupState.STOPPING
                return
            self._offer = offer
            self._state = _StartupState.OFFERED
        transport = self._transport()
        if transport is None or not self._queue(transport._startup_offered):
            self.stop()
            return
        del transport, offer
        while True:
            self._changed.clear()
            with self._startup_lock:
                if self._state in (_StartupState.ATTACHED, _StartupState.STOPPING):
                    return
                wait = min(self.CHECK, self._expiry - self._clock())
                if self._loop.is_closed() or wait <= 0:
                    self._state = _StartupState.STOPPING
                    self._offer = None
                    return
            self._changed.wait(wait)

    @property
    def returncode(self) -> int | None:
        """The exit status once reaped, `Popen`-style; None while it runs."""
        return self._returncode

    def pipe(self, fd: int):
        """The SDK's end of stdin (0), stdout (1) or stderr (2)."""
        return self._pipes[fd]

    def kill(self) -> None:
        """Kill the core unless it was reaped; raises `OSError` if the OS refuses."""
        with self._lock:
            if self._popen is not None:
                self._popen.kill()

    def request_kill(self, reason: str) -> None:
        """Ask the owner to signal the child without waiting for the reap lock."""
        with self._startup_lock:
            self._kill_requests.append(reason)
        self._changed.set()

    def _send_kills(self) -> None:
        with self._startup_lock:
            requests, self._kill_requests = self._kill_requests, []
        for reason in requests:
            try:
                self.kill()
            except OSError:
                transport = self._transport()
                if transport is not None:
                    self._queue(transport._kill_failed, reason)

    def unpiped(self, fd: int) -> None:
        """The loop finished closing a pipe and relinquished it to the owner."""
        with self._startup_lock:
            self._reserved.discard(fd)
        self._changed.set()

    def _run(self) -> None:
        failure = None
        try:
            failure = self._context.run(self._prepare_and_spawn)
        except BaseException as error:
            failure = self._failure(RunError("core_error", _INTERNAL), internal=True)
            _LOG.error("Core startup failed: %s.", type(error).__name__)
        finally:
            del self._context
            try:
                self._finish(failure)
            finally:
                self._release_lifecycle()

    def _finish(self, failure: _StartupFailure | None) -> None:
        self.stop()
        attached = self._state is _StartupState.ATTACHED
        if self._popen is not None:
            retry_stdin = False
            if not attached:
                self._close_owned_pipes()
                try:
                    self.kill()
                except OSError:
                    retry_stdin = True
            self._await_exit(retry_stdin=retry_stdin)
            with self._lock:
                self._returncode = self._popen.wait()
                self._popen = None
        if attached:
            self._report_exit()
        self._wait_for_pipes()
        if not attached:
            self._complete_startup(failure)

    def _report_exit(self) -> None:
        transport = self._transport()
        if transport is not None:
            self._queue(transport._on_exit)

    def _queue(self, callback: Callable, *args) -> bool:
        if not self._loop.is_closed():
            try:
                self._loop.call_soon_threadsafe(callback, *args)
                return True
            except RuntimeError:
                pass  # the caller closed the loop meanwhile
        return False

    def _complete_startup(self, failure: _StartupFailure | None) -> None:
        with self._startup_lock:
            self._state = _StartupState.DONE
            self._report = (failure, self._returncode)
        transport = self._transport()
        if transport is not None:
            # The queued bound method holds the lifecycle if the loop resumes.
            # Closing the loop discards it. Neither case needs an acknowledgement.
            self._queue(transport._startup_finished)

    def report(self) -> tuple[_StartupFailure | None, int | None] | None:
        """Read completed startup facts even if the notification is still queued."""
        with self._startup_lock:
            return self._report

    def _wait_for_pipes(self) -> None:
        while True:
            self._changed.clear()
            if self._close_owned_pipes(after_exit=True):
                return
            self._changed.wait(self.CHECK)

    def _close_owned_pipes(self, *, after_exit: bool = False, retry_stdin: bool = False) -> bool:
        """Close owner-held ends and report whether any loop-held ends remain."""
        with self._startup_lock:
            reserved = set() if self._loop.is_closed() else self._reserved.copy()
        for fd, pipe in enumerate(self._pipes):
            if pipe is None or fd in reserved:
                continue
            limit = 2 if after_exit or (retry_stdin and fd == 0) else 1
            attempts = self._close_attempts.get(fd, 0)
            while attempts < limit and not _pipe_closed(pipe):
                _close_resource(pipe.close)
                attempts += 1
                self._close_attempts[fd] = attempts
            if after_exit and attempts == 2 and not _pipe_closed(pipe):
                _LOG.warning("A core pipe could not be closed after reaping.")
                self._pipes = self._pipes[:fd] + (None,) + self._pipes[fd + 1:]
        # Use the same ownership snapshot. If the loop just relinquished an
        # open handle, the next pass will take responsibility for closing it.
        return all(_pipe_closed(self.pipe(fd)) for fd in reserved)

    def _release_lifecycle(self) -> None:
        transport = self._transport()
        if transport is not None:
            _LIVE.discard(transport._task)

    def _await_exit(self, *, retry_stdin: bool = False) -> None:
        """Return once the core exited, unreaped on POSIX unless polled under the lock."""
        assert self._popen is not None
        delay = self.POLL[0]
        try:
            while True:
                self._changed.clear()
                self._send_kills()
                if self._popen.returncode is not None:
                    return
                if retry_stdin:
                    # A failed registration can return stdin to the owner
                    # after a refused kill. EOF can still end the child.
                    self._close_owned_pipes(retry_stdin=True)
                if os.name == "nt":
                    try:
                        self._popen.wait(self.CHECK)
                        return
                    except subprocess.TimeoutExpired:
                        pass
                elif self._watch is not None:
                    try:
                        if self._watch.wait(self.CHECK):
                            return
                    except OSError:
                        self._drop_watch()  # a failed watch must not end the reaper
                        continue
                else:
                    with self._lock:
                        if self._popen.poll() is not None:
                            return
                    self._changed.wait(delay)
                    delay = min(2 * delay, self.POLL[1])
                if self._loop.is_closed():
                    self._close_owned_pipes()
                    self._release_lifecycle()
        finally:
            self._drop_watch()

    def _drop_watch(self) -> None:
        """Dispose of the exit watch; a failure to close it never ends the reaper."""
        watch, self._watch = self._watch, None
        if watch is not None:
            try:
                watch.close()
            except OSError:
                pass  # the descriptor is lost either way


class CoreTransport:
    """One operation over one core process.

    Start it inside a running loop. `sink` receives each validated event and
    the `finished` frame that settles the operation. `on_settled` is called
    once with the settled `Finished`, synthesized ones included, at the
    moment it settles, so a result reaches it even while the loop shuts
    down. `result` returns the settled `Finished`; `closed` waits for the
    cleanup; `cancel` asks the core to stop. `watchdog_seconds` and `trace` exist for tests: a trace has
    `record(event, **detail)` and an awaitable `frame(line)`, called with
    each complete line before it is validated.

    Every event only records a fact and calls `_evaluate`, which asks
    `decide` and carries out its decision: terminate, give up on the core,
    settle, or wake again later. Settling ends the caller's wait, not the
    cleanup: the watchdog keeps running until the core is reaped and its
    stdout is closed.
    """

    def __init__(
        self,
        core: CoreLocation,
        operation: Operation,
        sink: Sink,
        *,
        watchdog_seconds: float = WATCHDOG_SECONDS,
        on_settled: Callable[[Finished], None] | None = None,
        session_sink: SessionSink | None = None,
        session_can_read: Callable[[], bool] | None = None,
        session_negotiate: Callable[[bool], None] | None = None,
        trace=None,
    ):
        self._loop = asyncio.get_running_loop()
        # The budget counts from the call, so startup and the handshake count.
        self._started = self._loop.time()
        self._observations = itertools.count()
        self._core = core
        self._operation = operation
        self._sink = sink
        self._on_settled = on_settled
        self._session_sink = session_sink
        self._session_negotiate = session_negotiate
        self._session_can_read = session_can_read
        self._opening_hello: Hello | None = None
        self._session_hello: Hello | None = None
        self._flow = asyncio.Event()
        self._session_progress = 0
        self._watchdog_seconds = watchdog_seconds
        self._trace = trace
        self._facts = Facts()
        self._settled: asyncio.Future[Finished] = self._loop.create_future()
        self._cleaned: asyncio.Future[None] = self._loop.create_future()
        self._stdout = asyncio.StreamReader(limit=_STREAM_LIMIT)
        # Set only by the exit callback, the one proof that the core is gone.
        self._exited: asyncio.Future[None] = self._loop.create_future()
        # Set at the exit or the expiry: the lifecycle owns the core until then.
        self._released: asyncio.Future[None] = self._loop.create_future()
        self._startup_ready: asyncio.Future[None] = self._loop.create_future()
        self._startup: _CoreProcess | None = None
        # Set once every pipe of a started core is connected.
        self._process: _CoreProcess | None = None
        self._pipes: dict[int, asyncio.BaseTransport] = {}
        self._open_pipes: set[int] = set()
        self._disposed = False
        # Set once the SDK's ends of the core's pipes are all closed.
        self._unpiped: asyncio.Future[None] = self._loop.create_future()
        self._stdin: asyncio.WriteTransport | None = None
        # Built once the request is known to be valid: an invalid one fails before.
        self._inbound: InboundFrames | SessionFrames | TrustOperation | InstallOperation | UpdateOperation | None = None
        self._request: RequestFrame | bytes | SessionOpenEncodings | None = None
        self._timer: asyncio.TimerHandle | None = None
        self._launching: asyncio.Task | None = None
        self._inventory_hello: tuple[str, ...] = ()
        self._greeted = False
        self._request_pending = False
        self._gave_up_stdin = False
        # Why the core was killed: the failed handshake, the expiry, or both.
        self._kills: set[str] = set()
        self._terminating = False
        self._expired = False
        # What the trace was already told, so each is recorded once.
        self._told: set[str] = set()
        self._task = self._loop.create_task(self._lifecycle())
        self._task.add_done_callback(self._on_done)

    async def result(self) -> Finished:
        """The settled outcome; awaiting it never cancels the operation."""
        return await asyncio.shield(self._settled)

    async def closed(self) -> None:
        """Wait until the core has exited and every handle is closed.

        If startup exceeds the watchdog, this confirms logical disposal.
        The owner still kills and reaps any core whose spawn returns later.

        After a watchdog expiry on POSIX, or on Windows when the OS refused
        the kill, the SDK leaves the core running, so this then waits for the
        core's own exit, which its `_CoreProcess` reports.
        """
        await asyncio.shield(self._cleaned)

    async def session_opened(self) -> Hello | None:
        """Wait for the open frame to flush or startup to fail."""
        await self._wait_flow(lambda: self._session_hello is not None)
        return self._session_hello

    def flow_changed(self) -> None:
        """Wake a reader or writer whose buffer or control state changed."""
        self._flow.set()

    async def _wait_flow(self, ready: Callable[[], bool], *, reading: bool = False) -> None:
        try:
            while not self._settled.done() and not ready():
                if reading and not self._facts.reader_paused:
                    # Bytes left by an exited core stay readable while the caller is paused.
                    self._facts.reader_paused = True
                    self._evaluate()
                    if self._settled.done():
                        return
                self._flow.clear()
                try:
                    await self._flow.wait()
                except asyncio.CancelledError:
                    if not reading:
                        raise
                    self._cancelled_from_outside()
        finally:
            if reading and self._facts.reader_paused:
                self._facts.reader_paused = False
                self._facts.reader_resumed_at = self._now()
                self._evaluate()

    def session_command_sent(self, command_id: str, closing: bool) -> None:
        """Record the command prefix for terminal barrier validation."""
        assert isinstance(self._inbound, (SessionFrames, InboundFrames))
        self._inbound.command_sent(command_id, closing)

    def session_progress(self) -> None:
        """Record public consumption or a resumed receipt waiter and wake the reader."""
        self._session_progress += 1
        self.flow_changed()

    async def session_offer(self, offer: Callable[[], bool]) -> None:
        """Hold a full control frame until progress, cancellation or the stall bound."""
        progress = self._session_progress
        deadline: float | None = None
        timer: asyncio.TimerHandle | None = None

        def ready() -> bool:
            nonlocal progress, deadline, timer
            now = self._loop.time()
            if progress != self._session_progress:
                progress = self._session_progress
                deadline = None
            try:
                return offer()
            except WireError as error:
                if error.code != "consumer_stalled":
                    raise
                if deadline is None:
                    deadline = now + self._watchdog_seconds
                if now >= deadline:
                    raise
                if timer is None or timer.when() != deadline:
                    if timer is not None:
                        timer.cancel()
                    timer = self._loop.call_at(deadline, self.flow_changed)
                return False

        try:
            await self._wait_flow(ready, reading=True)
        finally:
            if timer is not None:
                timer.cancel()

    def session_failed(self, error: WireError) -> None:
        """Stop command dispatch and drain after bounded SDK control overflow."""
        self._frame_error(error)
        self.flow_changed()

    async def session_writable(self) -> bool:
        """Wait for the preceding write to flush, without waiting for its result."""
        await self._wait_flow(lambda: not self._request_pending or self._stdin_closed())
        self._evaluate()
        if self._settled.done():
            return False
        if self._stdin_closed():
            self._give_up_stdin()
            self._evaluate()
            return False
        return True

    def write_frame(self, frame: bytes) -> None:
        """Submit one whole frame from the loop and track its flush."""
        self._request_pending = True
        self._write(frame)
        if self._opening_hello is not None and _DEFER_SESSION_OPEN_FLUSH:
            # Proactor queues delivery of an immediate write completion
            # during write(), before this check. Pending writes use resume_writing.
            self._loop.call_soon(self._on_flushed)
        else:
            self._on_flushed()

    def start_session_close(self) -> None:
        """Bound close even when the core has stopped reading commands."""
        self._facts.close_started_at = self._now()
        self._evaluate()
        self.flow_changed()

    @property
    def session_cancelled(self) -> bool:
        """Whether loop or caller cancellation started draining the transport."""
        return self._facts.cancelled_at is not None

    def cancel(self) -> None:
        """Ask the core to stop; the result says `cancelled` unless it settled first."""
        if self._settled.done():
            return
        if self._facts.cancelled_at is None:
            self._facts.cancelled_at = self._now()
            self.flow_changed()
            if self._trace is not None:
                self._trace.record("interrupt", code="cancelled")
        # Expiry, settlement or a failed handshake may already be due.
        self._evaluate()
        if self._settled.done() or self._expired or not self._greeted:
            return
        if self._request_pending or self._stdin_closed():
            # A cancel frame must not interleave with the unsent request,
            # and a closed stdin takes none: giving it up arms the watchdog.
            self._give_up_stdin()
        elif self._facts.cancel_written_at is None:
            self._facts.cancel_written_at = self._now()
            self._write(CANCEL_FRAME)
        self._evaluate()

    def _now(self) -> Instant:
        return self._loop.time(), next(self._observations)

    # Lifecycle -------------------------------------------------------------

    async def _lifecycle(self) -> None:
        """Run the operation, then stay the owner until the core exits or expires."""
        # An eager task factory can enter startup before create_task returns.
        task = asyncio.current_task()
        assert task is not None
        self._task = task
        _LIVE.add(task)
        try:
            if await self._spawn():
                await self._read()
                await self._outlast(self._released)
        except Exception as error:  # a defect here or in the caller's sink
            _LOG.error("The core transport failed: %s.", type(error).__name__)
            self._facts.internal_at = self._now()
            self._evaluate()
            self._abandon()
            self._evaluate()
            if self._process is not None:
                await self._outlast(self._released)
        finally:
            self._dispose()
        # The pipes close on later loop turns; a loop that shut down before
        # them would leak their handles. The core's own owner reaps it.
        await self._outlast(self._unpiped)
        _LIVE.discard(task)

    async def _outlast(self, future: asyncio.Future) -> None:
        """Wait until `future` is done, ignoring its result.

        A cancellation of the lifecycle meanwhile counts as a cancel of the
        operation, and the wait goes on.
        """
        while not future.done():
            try:
                await asyncio.wait((future,))
            except asyncio.CancelledError:
                self._cancelled_from_outside()

    def _cancelled_from_outside(self) -> None:
        """Loop shutdown or a caller cancelled the lifecycle: cancel the operation.

        The lifecycle goes on draining stdout and waiting for the exit, so
        the core's own cleanup runs and the process is reaped; the watchdog
        bounds the wait.
        """
        self._task.uncancel()
        self.cancel()

    def _on_done(self, task: asyncio.Task) -> None:
        """A lifecycle cancelled before its first step is a cancel; no core was started.

        Every later cancellation is absorbed by `_outlast`, so this is the
        only way the lifecycle ends cancelled. The exit callback and the
        timer stay the owners of anything else.
        """
        _LIVE.discard(task)
        if not task.cancelled():
            return
        self._facts.process = "never"
        self._facts.eof = True
        self.cancel()
        self._evaluate()
        # A lifecycle cancelled before its first step never ran its cleanup.
        self._dispose()

    def _abandon(self) -> None:
        """Stop serving the core: no more reads or writes, and no launch.

        The owner kills and reaps a core that never attached.
        """
        self._give_up_stdin()
        self._close_pipe(1, "stdout_closed")
        self._facts.eof = True
        if self._launching is not None:
            # A connect can have registered a descriptor before asyncio calls
            # connection_made. Let the launch unwind before taking it back.
            self._launching.cancel()
        elif self._process is None:
            self._stop_startup()

    def _dispose(self) -> None:
        """Close the SDK's ends of the pipes once the lifecycle lets go of the core.

        A core still running here keeps running under its `_CoreProcess`,
        which reaps it on any platform, loop or not; the operation's state
        is dropped, so the core keeps none of it alive. A loop the caller
        closed meanwhile (the lifecycle is then collected unfinished) leaves
        nothing to do here: the core's owner released the pipe ends.
        """
        if self._loop.is_closed():
            return
        self._disposed = True
        if self._process is not None and not self._reaped():
            self._give_up_stdin()
            self._close_pipe(1, "stdout_closed")
            self._close_pipe(2, "stderr_closed")
            self._drop_operation()
        else:
            for fd in (0, 1, 2):
                self._close_pipe(fd)
        self._finish_cleanup()

    def _on_pipe_closed(self, fd: int) -> None:
        """asyncio closed the SDK's end of one of the core's pipes."""
        if fd not in self._open_pipes:
            return  # a pipe of a launch that never attached
        self._open_pipes.discard(fd)
        if fd == 1:
            self._stdout.feed_eof()
        if fd == 0 and isinstance(self._operation, SessionOperation):
            if self._opening_hello is not None:
                self._failed_session_open()
            self.flow_changed()
        self._finish_cleanup()

    def _finish_cleanup(self) -> None:
        """Cleanup ends once the lifecycle let go, every pipe is closed and the core was reaped."""
        if not self._disposed or self._open_pipes:
            return
        if not self._unpiped.done():
            self._unpiped.set_result(None)
        if not self._cleaned.done() and (self._process is None or self._reaped()):
            self._cleaned.set_result(None)

    def _drop_operation(self) -> None:
        """Forget the request, the caller's callbacks and unread output.

        Only a core that outlived its lifecycle needs this: the process handle
        and the facts that decide its cleanup are all that stay reachable.
        """
        self._operation = self._request = None  # type: ignore[assignment]
        self._sink = lambda frame: None
        self._session_sink = self._session_can_read = None
        self._on_settled = None
        self._inbound = None
        self._facts.finished = None
        self._stdout = asyncio.StreamReader()
        self._stdout.feed_eof()

    async def _spawn(self) -> bool:
        """Arm the deadline and start request preparation on the core's owner."""
        try:
            budget = (
                _SESSION_HANDSHAKE_SECONDS if isinstance(self._operation, SessionOperation)
                else _deadline(self._operation.budget)
            )
        except WireError as error:
            self._facts.rejected = error.run_error()
            self._facts.process = "never"
            self._evaluate()
            return False
        self._facts.deadline = self._started + budget
        if self._expired or self._evaluate().expire:
            return False
        host_cwd = None
        if isinstance(self._operation, RunOperation) and self._operation.executable is not None:
            try:
                host_cwd = os.getcwd()  # a later chdir must not change relative launcher resolution
            except OSError as error:
                host_cwd = error.with_traceback(None)  # only relative launchers need it
        self._startup = _CoreProcess(self, host_cwd)
        self._evaluate()
        if self._expired:
            return False
        try:
            self._startup.start()
        except Exception as error:
            _LOG.error("Core startup failed: %s.", type(error).__name__)
            if not self._evaluate().expire:
                self._facts.process = "never"
                self._facts.internal_at = self._now()
                self._evaluate()
            return False
        await self._launch()
        if self._process is None:
            await self._outlast(self._released)
        return self._process is not None

    async def _launch(self) -> None:
        """Start the core in a task of its own and wait for it.

        A cancellation of the lifecycle meanwhile is a cancel and leaves the
        launch to finish, so a core it started is served and reaped. Only
        expiry, or loop shutdown cancelling every task, cancels the launch
        itself; `_open` then kills the core it started.
        """
        launch = self._loop.create_task(self._open())
        self._launching = launch
        try:
            await self._outlast(launch)
        finally:
            self._launching = None
        if launch.cancelled():
            # This includes a launch cancelled before its first step.
            if self._process is None:
                self.cancel()
                self._stop_startup()
        elif (error := launch.exception()) is not None:
            if self._process is not None:
                raise error
            self._attachment_failed(error)

    async def _open(self) -> None:
        """Claim the owner's offer and adopt its pipes on the caller's loop."""
        process = self._startup
        assert process is not None
        try:
            await asyncio.shield(self._startup_ready)
            self._evaluate()
            if self._expired:
                return
            offer = process.claim()
            if offer is None:
                return
            self._core, self._request, self._inbound = offer.core, offer.request, offer.inbound
            for fd, connect in (
                (0, self._loop.connect_write_pipe),
                (1, self._loop.connect_read_pipe),
                (2, self._loop.connect_read_pipe),
            ):
                try:
                    await connect(lambda fd=fd: _CorePipe(self, process, fd), process.pipe(fd))
                finally:
                    if fd not in self._pipes:
                        process.unpiped(fd)  # registration failed before connection_made
            self._connected(process)
        except _StartupEnded:
            self._stop_startup()
        except asyncio.CancelledError:
            self.cancel()
            self._stop_startup()
            raise
        except Exception as error:
            self._attachment_failed(error)

    def _stop_startup(self) -> None:
        for fd in (0, 1, 2):
            _close_resource(self._close_pipe, fd)
        if self._startup is not None:
            self._startup.stop(expired=self._expired)

    def _attachment_failed(self, error: BaseException) -> None:
        if self._expired:
            return
        if isinstance(error, (OSError, NotImplementedError)):
            assert isinstance(self._core, Path)
            self._fail_handshake(_cannot_run(self._core))
        else:
            _LOG.error("Core pipe attachment failed: %s.", type(error).__name__)
            self._facts.internal_at = self._now()
            self._fail_handshake(_INTERNAL)
        self._stop_startup()

    def _startup_offered(self) -> None:
        if not self._startup_ready.done():
            self._startup_ready.set_result(None)

    def _startup_finished(self) -> None:
        self._evaluate()

    def _accept_startup_report(self, now: float) -> None:
        """Apply terminal startup facts even if the notification is still queued."""
        if self._released.done() or self._startup is None:
            return
        report = self._startup.report()
        if report is None:
            return
        failure, returncode = report
        pending = decide(self._facts, now, self._watchdog_seconds)
        # A late callback must not hide a failure recorded within the watchdog.
        if not pending.expire or (
            failure is not None and pending.armed is not None
            and failure.at < pending.armed[0][0] + self._watchdog_seconds
        ):
            if returncode is None:
                self._facts.process = "never"
            else:
                self._facts.process = "running"
                self._facts.exited_at = self._now()
                self._facts.eof = True
                self._exited.set_result(None)
            if failure is not None:
                at = (failure.at, next(self._observations))
                if failure.rejected:
                    self._facts.rejected = failure.error
                elif failure.internal:
                    self._facts.internal_at = at
                elif self._facts.handshake_error is None or at < self._facts.handshake_error[0]:
                    self._facts.handshake_error = (at, failure.error)
        self._startup_offered()
        self._released.set_result(None)

    def _on_pipe_made(self, fd: int, pipe: asyncio.BaseTransport) -> None:
        """A pipe of the core connected; it counts as open from now on."""
        self._pipes[fd] = pipe
        self._open_pipes.add(fd)

    def _connected(self, process: _CoreProcess) -> None:
        self._stdout.set_transport(self._pipes[1])  # type: ignore[arg-type]
        stdin = self._pipes[0]
        # Pause at any unsent byte, so `_on_flushed` means "all written".
        stdin.set_write_buffer_limits(high=0)  # type: ignore[attr-defined]
        process.attached()
        self._stdin = stdin  # type: ignore[assignment]
        self._process = process
        self._facts.process = "running"
        if self._trace is not None:
            self._trace.record("spawn", pid=process.pid, stdin=stdin)
        self._evaluate()  # a cancel or the deadline during the launch kills it now

    def _reaped(self) -> bool:
        """The core's exit was observed: the only proof that it is gone."""
        return self._facts.exited_at is not None

    def _on_exit(self) -> None:
        """The core's owner reaped it: the one proof that it is gone."""
        assert self._process is not None
        self._facts.exited_at = self._now()
        if self._trace is not None:
            self._trace.record("exit", code=self._process.returncode)
        self._exited.set_result(None)
        if not self._released.done():
            self._released.set_result(None)
        self._evaluate()
        self._finish_cleanup()

    # Writer ----------------------------------------------------------------

    def _write(self, data: bytes) -> None:
        """The only place that writes the core's stdin."""
        assert self._stdin is not None
        self._stdin.write(data)

    def _send_request(self, remaining: float) -> None:
        """Stamp the budget the caller just authorized and write at once."""
        assert self._request is not None
        request, self._request = self._request, None
        frame = request if isinstance(request, bytes) else request.stamp(remaining)
        if isinstance(self._operation, TrustOperation):
            if self._facts.cancelled_at is not None or self._stdin_closed():
                self._give_up_stdin()
                self._evaluate()
                return
            # A write can deliver a prefix before the transport reports failure.
            self._operation.dispatched = True
        self.write_frame(frame)

    def _on_flushed(self) -> None:
        if self._opening_hello is not None and self._stdin_closed():
            self._failed_session_open()
            return
        if self._stdin is not None and self._stdin.get_write_buffer_size() == 0:
            if self._opening_hello is not None:
                if self._loop.time() < self._facts.deadline:
                    self._session_hello, self._opening_hello = self._opening_hello, None
                    self._facts.deadline = math.inf
                self._evaluate()
            self._request_pending = False
            self.flow_changed()

    def _stdin_closed(self) -> bool:
        return self._stdin is None or self._stdin.is_closing()

    def _give_up_stdin(self) -> None:
        """Abort stdin, dropping unsent bytes; the moment arms the watchdog.

        It counts even when the core already closed its end: what matters is
        that the SDK will not write again.
        """
        if self._gave_up_stdin or self._stdin is None:
            return
        self._gave_up_stdin = True
        self._opening_hello = None
        self._request_pending = False
        self._request = None
        if not self._stdin.is_closing():
            self._stdin.abort()
        self._facts.stdin_closed_at = self._now()
        self.flow_changed()
        if self._trace is not None:
            self._trace.record("stdin_closed")

    def _close_pipe(self, fd: int, event: str | None = None) -> None:
        pipe = self._pipes.get(fd)
        if pipe is not None and not pipe.is_closing():
            pipe.close()
            if self._trace is not None and event is not None:
                self._trace.record(event)

    # Handshake -------------------------------------------------------------

    def _failed_session_open(self) -> None:
        """Drain a core that lost its input before the session request flushed."""
        self._facts.session_failure = RunError("core_error", "The core closed stdin before session startup.")
        self._give_up_stdin()
        self._evaluate()

    def _on_hello(self, hello: Hello) -> None:
        assert self._process is not None
        self._facts.hello_at = self._now()
        if not self._evaluate().greeted or self._greeted or self._settled.done():
            return
        if self._trace is not None:
            self._trace.record("hello")
        if not isinstance(self._operation, (SessionOperation, AuthOperation)):
            self._log_hello(hello)
        self._evaluate()  # timer and trace bookkeeping, before the last clock sample
        # Authorized only before the deadline; nothing runs before the write.
        budget = decide(self._facts, self._loop.time(), self._watchdog_seconds).budget
        self._greeted = True
        if isinstance(self._operation, InventoryOperation):
            self._inventory_hello = tuple(hello.features)
            if self._operation.operation == "auth" and "operation_facts_v1" in hello.features:
                assert isinstance(self._inbound, InboundFrames)
                opt_ins = [name for name in ("operation_facts_v1", WINDOWS_INSTALL) if name in hello.features]
                if not self._opt_in(opt_ins, "inventory"):
                    return
                self._inbound.select_operation_facts()
        if (isinstance(self._operation, InstallOperation) and WINDOWS_INSTALL in hello.features
                and not self._opt_in([WINDOWS_INSTALL], "installer")):
            return
        if budget is None:
            self._give_up_stdin()  # too late for a request; stdin EOF ends the core
            self._evaluate()
            return
        if isinstance(self._operation, RunOperation):
            assert isinstance(self._inbound, InboundFrames)
            for feature, select in (("run_usage", self._inbound.select_run_usage),
                                    ("tool_inventory", self._inbound.select_tool_inventory)):
                if feature in hello.features:
                    if not self._opt_in([feature], "run"):
                        return
                    select()
        if isinstance(self._operation, RunOperation) and self._operation.configured:
            enabled = "interactive_event_credit" in hello.features
            assert isinstance(self._request, RequestFrame) and isinstance(self._inbound, InboundFrames)
            if enabled:
                from ._protocol_tables import EVENT_WINDOW_FRAMES, EVENT_WINDOW_BYTES
                import json
                self._request.data[-2:] = b',"event_window":' + json.dumps({"frames":EVENT_WINDOW_FRAMES,"bytes":EVENT_WINDOW_BYTES}, separators=(",",":")).encode() + b'}\n'
                if len(self._request) > 8 * 1024 * 1024:
                    self.session_failed(WireError("invalid_request", "The run request is too large."))
                    return
            self._inbound.select_credit(enabled)
            if self._session_negotiate is not None:
                self._session_negotiate(enabled)
        if isinstance(self._operation, SessionOperation):
            if self._stdin_closed():
                self._failed_session_open()
                return
            assert isinstance(self._request, SessionOpenEncodings)
            enabled = "interactive_event_credit" in hello.features
            selected = self._request.credited if enabled else self._request.legacy
            if AGENT_APPROVALS_FEATURE in hello.features:
                selected = selected[:-2] + f',"{AGENT_APPROVALS_FEATURE}":true}}\n'.encode()
            if len(selected) > 8 * 1024 * 1024:
                self.session_failed(WireError("invalid_request", "The session request is too large."))
                return
            self._request = selected
            assert isinstance(self._inbound, SessionFrames)
            self._inbound.select_credit(enabled)
            if self._session_negotiate is not None:
                self._session_negotiate(enabled)
            self._opening_hello = hello
        self._send_request(budget)
        if self._facts.cancelled_at is not None:
            self.cancel()  # a cancel that came while the handshake finished

    def _opt_in(self, names: list[str], request: str) -> bool:
        """Add the members the core's hello allows to the waiting request frame."""
        assert isinstance(self._request, RequestFrame)
        extension = "".join(f',"{name}":true' for name in names).encode() + b"}\n"
        if len(self._request) + len(extension) - 2 > MAX_OUTBOUND_FRAME_BYTES:
            self._frame_error(WireError("invalid_request", f"The {request} request is too large."))
            return False
        self._request.data[-2:] = extension
        return True

    def _log_hello(self, hello: Hello) -> None:
        assert self._process is not None
        _LOG.debug(
            "Core %s (pid %s) speaks protocol %s as version %s.",
            self._core,
            self._process.pid,
            hello.protocol,
            hello.core_version,
            extra={
                "core_path": str(self._core),
                "core_pid": self._process.pid,
                "protocol": hello.protocol,
                "core_version": hello.core_version,
            },
        )

    def _fail_handshake(self, message: str | RunError) -> None:
        if self._facts.handshake_error is None:
            self._facts.handshake_error = (self._now(), message)
            if self._trace is not None:
                self._trace.record("handshake_failed")
        self._evaluate()

    def _terminate(self) -> None:
        """End a core whose handshake failed.

        A launch still in flight is left to finish: `_connected` kills the
        core it attaches, and expiry gives up a launch that never does.
        """
        self._terminating = True
        self._kill("handshake")

    def _kill(self, reason: str) -> bool:
        """Request a kill once per reason; True if the owner must confirm it."""
        if self._process is None or self._reaped() or reason in self._kills:
            return False
        self._kills.add(reason)
        if self._trace is not None:
            self._trace.record("kill", reason=reason)
        self._process.request_kill(reason)
        return True

    def _kill_failed(self, reason: str) -> None:
        if self._trace is not None:
            self._trace.record("kill_failed")
        self._give_up_stdin()
        if reason == "expiry" and not self._released.done():
            self._released.set_result(None)

    # Reader ----------------------------------------------------------------

    async def _read(self) -> None:
        """Drain stdout to EOF; after a bad frame, keep draining and discard."""
        lines = LineReader()
        while chunk := await self._chunk():
            try:
                for line in lines.feed(chunk):
                    await self._frame(line)
            except WireError as error:
                lines.discard()
                self._frame_error(error)
        try:
            lines.finish()
        except WireError as error:
            self._frame_error(error)
        self._facts.eof = True
        if self._trace is not None:
            self._trace.record("eof")
        if not self._greeted:
            self._fail_handshake(_HANDSHAKE_FAILED)
        else:
            self._give_up_stdin()
            self._evaluate()

    async def _chunk(self) -> bytes:
        """The next stdout chunk; a cancellation meanwhile is a cancel, and reading goes on."""
        while True:
            try:
                await self._wait_session_reader()
                return await self._stdout.read(_READ_CHUNK)
            except asyncio.CancelledError:
                self._cancelled_from_outside()

    async def _wait_session_reader(self) -> None:
        can_read = self._session_can_read
        if can_read is not None:
            await self._wait_flow(
                lambda: self.session_cancelled or self._gave_up_stdin or can_read(), reading=True,
            )

    async def _frame(self, line: bytearray) -> None:
        await self._wait_session_reader()
        if self._trace is not None and not isinstance(self._operation, AuthOperation):
            await self._trace.frame(line)
        if self._expired or self._terminating or self._settled.done() or self._facts.session_failure is not None:
            return
        # Frames arrive only from a launched core, which needs a valid request.
        assert self._inbound is not None
        frame = self._inbound.accept(line)
        if frame is None:
            return
        if isinstance(frame, Hello):
            self._on_hello(frame)
            return
        if isinstance(frame, dict):
            if frame["type"] != "finished":
                assert self._session_sink is not None
                self._evaluate()
                if not self._settled.done():
                    await self._session_sink(frame, len(line) + 1)
                return
            frame = self._operation.finished(frame)
        if (isinstance(frame, RunEvent) and frame.kind == "answer_delta"
                and isinstance(self._operation, RunOperation) and self._operation.configured):
            assert self._session_sink is not None
            self._evaluate()
            if not self._settled.done():
                await self._session_sink({"type":"event", "session_ref":frame.run_id,
                    "provider":frame.provider, "sequence":frame.sequence, "turn_id":None,
                    "kind":frame.kind, "data":{"text":frame.text}}, len(line) + 1)
            return
        if not isinstance(frame, Finished):
            # Validation may have crossed the deadline or the watchdog.
            self._evaluate()
            if not self._settled.done():
                self._sink(frame)
            return
        if isinstance(self._operation, InventoryOperation):
            expected = (self._operation.operation == "auth"
                        and {"operation_facts_v1", "install_cli"}.issubset(self._inventory_hello))
            if any((entry.installer is not None) != expected for entry in frame.result):
                self._frame_error(WireError("protocol_error", "Invalid installer availability presence."))
                return
            expects_gui = self._operation.operation == "auth" and "claude_gui_auth" in self._inventory_hello
            if any((entry._gui_auth is not None) != expects_gui for entry in frame.result):
                self._frame_error(WireError("protocol_error", "Invalid GUI auth facts presence."))
                return
            for entry in frame.result:
                object.__setattr__(entry, "_hello_features", self._inventory_hello)
                object.__setattr__(entry, "_requested_operation", self._operation.operation)
        self._facts.finished = frame
        self._evaluate()
        if self._settled.done() and self._settled.result() is frame:
            # The result is final; stdin goes, and the watchdog guards the rest.
            self._give_up_stdin()
            self._evaluate()
            self._sink(frame)

    def _frame_error(self, error: WireError) -> None:
        if not self._greeted:
            cause = (
                error.run_error()
                if isinstance(error, MissingCoreFeature) or (isinstance(self._operation, SessionOperation) and error.code == "unsupported_setting")
                else _HANDSHAKE_FAILED
            )
            self._fail_handshake(cause)
            return
        if error.code == "consumer_stalled":
            self._facts.session_failure = error.run_error()
        if isinstance(self._operation, AuthOperation) and self._operation.is_gui:
            self._facts.session_failure = RunError("protocol_error", error.message)
        if self._facts.problem is None:
            self._facts.problem = error.message
        self._give_up_stdin()
        self._evaluate()

    # Deciding --------------------------------------------------------------

    def _evaluate(self) -> Decision:
        """Ask `decide` about the facts now and carry out its decision.

        The first outcome settles the operation; the cleanup steps keep
        applying after it.
        """
        now = self._loop.time()
        if self._process is None:
            self._accept_startup_report(now)
        decision = decide(self._facts, now, self._watchdog_seconds)
        if self._settled.done() and self._cleaned.done():  # nothing is left to act on
            return decision
        if self._trace is not None:
            self._tell(decision)
        if decision.deadline_passed and self._request_pending:
            # A request still crossing the pipe is out of time: the core sees
            # a truncated frame and exits, and EOF and exit settle `timed_out`.
            self._give_up_stdin()
        if decision.expire and not self._expired:
            self._expired = True
            self._abandon()
            # A killed core is still served until its exit confirms the kill;
            # a core left running, or one the OS refused to kill, is left to
            # its `_CoreProcess` now.
            killed = _KILL_AT_EXPIRY and not isinstance(self._operation, AuthOperation) and self._kill("expiry")
            if not killed and not self._released.done():
                self._released.set_result(None)
        if decision.terminate:
            if self._process is None and self._startup is not None and decision.armed is not None:
                remaining = decision.armed[0][0] + self._watchdog_seconds - self._loop.time()
                self._startup.interrupt(remaining)
            self._terminate()
        if decision.outcome is not None and not self._settled.done():
            outcome = decision.outcome
            if isinstance(outcome, RunError):
                if isinstance(self._operation, AuthOperation) and isinstance(self._inbound, AuthFrames):
                    if self._operation.is_gui and decision.at == "expiry":
                        # Preserve the GUI operation's interruption at the transport
                        # boundary. No synthetic result can verify provider cleanup.
                        if self._facts.session_failure is not None:
                            outcome = self._facts.session_failure
                        else:
                            assert decision.armed is not None
                            interruption = {"cancel": "cancelled", "deadline": "timeout"}.get(
                                decision.armed[1], decision.cause,
                            )
                            if interruption in _INTERRUPTED:
                                outcome = _interrupted(interruption)
                    outcome = self._operation.failure(outcome, gui_started=self._inbound.gui_started)
                else:
                    outcome = self._operation.failure(outcome)
            self._settle(outcome, decision.at)
        if self._timer is not None:
            self._timer.cancel()
            self._timer = None
        if decision.wake is not None:
            self._timer = self._loop.call_at(decision.wake, self._evaluate)
        return decision

    def _tell(self, decision: Decision) -> None:
        """Record the deadline, the arm and the expiry once each, at their instants."""
        assert self._trace is not None
        if decision.deadline_passed and "deadline" not in self._told:
            self._told.add("deadline")
            self._trace.record("deadline", at=self._facts.deadline)
        if decision.armed is not None and "armed" not in self._told:
            self._told.add("armed")
            self._trace.record(
                "armed", by=decision.armed[1], cause=decision.cause, at=decision.armed[0][0]
            )
        if decision.expire and "expired" not in self._told:
            self._told.add("expired")
            self._trace.record("expired", at=decision.armed[0][0] + self._watchdog_seconds)

    def _settle(self, finished: Finished, at: str) -> None:
        if self._trace is not None:
            self._trace.record("settle", at=at, alive=not self._reaped())
        self._settled.set_result(finished)
        self.flow_changed()
        if self._on_settled is not None:
            self._on_settled(finished)
