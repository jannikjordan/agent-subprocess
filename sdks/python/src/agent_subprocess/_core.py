"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` runs one operation on one core process. Its parts
follow docs/protocol.md: the resolver (`resolve_core`), the launch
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
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

from ._models import ProviderInfo, RunError, RunEvent, RunRequest, RunResult, SessionRequest
from ._session_events import SessionFailure, SessionResult
from ._session_wire import SessionFrames, encode_open_session
from ._wire import (
    CANCEL_FRAME,
    Finished,
    Hello,
    InboundFrames,
    LineReader,
    WireError,
    encode_list_providers,
    encode_run,
    run_opt_ins,
)
from ._wire import _PROVIDERS, _STATUS_OF_CODE, _deadline

if os.name == "nt":
    from asyncio import windows_utils

CORE_NAME = "agent-subprocess-core.exe" if os.name == "nt" else "agent-subprocess-core"
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
WATCHDOG_SECONDS = 30.0
_SESSION_HANDSHAKE_SECONDS = 120.0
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


def resolve_core() -> Path:
    """Return the core to start: the override, or the one the wheel bundles.

    `AGENT_SUBPROCESS_CORE_PATH` is trusted deployment input. An empty,
    relative or NUL-containing value raises `ValueError`. Whether the file
    can run is checked at launch, so that failure is a `core_error` result.
    The core is never searched on `PATH`.
    """
    configured = os.environ.get(CORE_PATH_VARIABLE)
    if configured is None:
        return Path(__file__).resolve().parent / "_core" / CORE_NAME
    if "\0" in configured or not Path(configured).is_absolute():
        raise ValueError(f"{CORE_PATH_VARIABLE} must be an absolute path to the core.")
    return Path(configured)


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

    @property
    def budget(self) -> object:
        return self.request.deadline_seconds

    def frame(self, seconds: float) -> bytes:
        request = replace(self.request, deadline_seconds=seconds)
        return encode_run(self.run_id, request, _host_relative(self.executable))

    @property
    def opt_ins(self) -> frozenset[str]:
        """The opt-in request fields the request carries; `hello` must list their features."""
        return frozenset(run_opt_ins(self.request))

    def inbound(self) -> InboundFrames:
        return InboundFrames(self.run_id, self.request.provider, self.opt_ins)

    def failure(self, error: RunError) -> Finished:
        status = _STATUS_OF_CODE.get(error.code, "failed")
        return Finished(RunResult(self.run_id, self.request.provider, status, error=error))


def _host_relative(executable: object) -> object:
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
    if not Path(program).is_absolute():
        try:
            program = str(Path(program).resolve())
        except (OSError, RuntimeError):
            program = os.path.abspath(program)
    return (program, *items[1:])


@dataclass(frozen=True, slots=True)
class InventoryOperation:
    """One provider inventory, always answered with the codex and claude entries."""

    include_usage: bool
    deadline_seconds: float
    executables: Mapping | None = None

    @property
    def budget(self) -> object:
        return self.deadline_seconds

    def frame(self, seconds: float) -> bytes:
        return encode_list_providers(self.include_usage, seconds, self.executables)

    def inbound(self) -> InboundFrames:
        return InboundFrames()

    def failure(self, error: RunError) -> Finished:
        usage = "unavailable" if self.include_usage is True else "not_requested"
        return Finished(
            tuple(ProviderInfo(name, usage_status=usage, error=error) for name in _PROVIDERS)
        )


@dataclass(frozen=True, slots=True)
class SessionOperation:
    """The session handshake and its distinct terminal result."""

    session_ref: str
    request: SessionRequest
    executable: object = None

    def frame(self) -> bytes:
        return encode_open_session(self.session_ref, self.request, self.executable)

    def inbound(self) -> SessionFrames:
        return SessionFrames(self.session_ref, self.request.provider, approval_mode=self.request.approval_mode)

    def failure(self, error: RunError) -> Finished:
        status = {"cancelled": "cancelled", "timeout": "timed_out"}.get(error.code, "failed")
        return Finished(SessionResult(
            self.session_ref, self.request.provider, status,
            SessionFailure(error.code, error.message), None,
        ))

    @staticmethod
    def finished(frame: dict[str, Any]) -> Finished:
        record = frame["session"]
        error = record["error"]
        return Finished(SessionResult(
            record["session_ref"], record["provider"], record["status"],
            None if error is None else SessionFailure(**error), record["native_session_id"],
        ))


Operation = RunOperation | InventoryOperation | SessionOperation
Sink = Callable[[RunEvent | Finished], None]
SessionSink = Callable[[dict[str, Any], int], Awaitable[None]]


class RequestFrame:
    """The encoded request, with a fixed-width slot for the deadline.

    All encoding and copying happens here, before the core starts; stamping
    the remaining budget only overwrites the slot in place, so nothing slow
    runs between the last clock check and the write.
    """

    __slots__ = ("data", "_slot")

    def __init__(self, frame: bytes):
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


def prepare(operation: RunOperation | InventoryOperation) -> tuple[float, RequestFrame]:
    """Validate the budget and encode the request once, deadline left open.

    Raises `WireError` (`invalid_request`) for anything that cannot be sent.
    """
    budget = _deadline(operation.budget)
    return budget, RequestFrame(operation.frame(_DEADLINE_TOKEN))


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
        self._process.unpiped(self._fd)

    def resume_writing(self) -> None:
        self._owner._on_flushed()


def _spawn_core(core: Path) -> tuple[subprocess.Popen, tuple]:
    """Start the core with three pipes; return it and the SDK's pipe ends."""
    if os.name == "nt":
        return _spawn_overlapped([str(core)], bufsize=0, **_NEW_GROUP)
    popen = subprocess.Popen(
        [str(core)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        **_NEW_GROUP,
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
    parents: list[int] = []
    child_fds: list[int] = []
    try:
        for fd in (0, 1, 2):
            # The SDK writes stdin and reads stdout and stderr.
            pair = windows_utils.pipe(overlapped=(False, True) if fd == 0 else (True, False), duplex=fd == 0)
            owned.extend(pair)
            child, parent = pair if fd == 0 else pair[::-1]
            child_fds.append(msvcrt.open_osfhandle(child, os.O_RDONLY if fd == 0 else 0))
            owned.remove(child)  # the descriptor owns it now
            parents.append(parent)
        popen = subprocess.Popen(argv, stdin=child_fds[0], stdout=child_fds[1], stderr=child_fds[2], **options)
    except BaseException:
        for handle in owned:
            _winapi.CloseHandle(handle)
        raise
    finally:
        for descriptor in child_fds:
            os.close(descriptor)
    return popen, tuple(windows_utils.PipeHandle(handle) for handle in parents)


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


class _CoreProcess:
    """The one owner of a started core, until it is reaped and its pipes are closed.

    Its thread starts before the core does, so no core is ever left without
    an owner, and acts only once the constructor published the core. It
    waits for the exit without reaping (`_ExitWatch`, or the process handle
    on Windows), then reaps under the lock `kill` holds, so a kill never
    reaches a reused PID, and drops the `Popen`, whose Windows process handle
    closes with it. Without a working watch it polls `Popen.poll` under that
    lock. Reaping never depends on the caller's event loop.

    `watch` asks for the exit to be reported on the loop; the callback is
    held weakly, so a core that runs on keeps no operation state alive. The
    owner stays responsible for the pipe ends until the loop confirms each
    one closed (`unpiped`). Should the caller close the loop before that,
    this owner closes them and calls `on_orphaned`, so nothing stays open
    for a loop that is gone. asyncio has no hook for a loop's closing, so the
    owner checks for it every `CHECK` seconds.
    """

    CHECK = 0.25
    # Without a watch, the poll interval doubles from the first to the second.
    POLL = (0.005, 0.05)

    def __init__(self, core: Path, loop: asyncio.AbstractEventLoop, on_orphaned: Callable[[], None]):
        self._loop = loop
        self._on_orphaned = weakref.WeakMethod(on_orphaned)  # type: ignore[arg-type]
        self._lock = threading.Lock()
        self._on_exit: weakref.WeakMethod | None = None
        self._popen: subprocess.Popen | None = None
        self._pipes: tuple = ()
        self._watch: _ExitWatch | None = None
        self._returncode: int | None = None
        self._open = {0, 1, 2}  # pipe ends the loop has not confirmed closed
        self._unpiped = threading.Event()
        self._released = False
        self._published = threading.Event()
        self._reported = threading.Event()  # the loop ran the exit report
        self._thread = threading.Thread(target=self._run, name="agent-subprocess-core", daemon=True)
        self._thread.start()
        try:
            popen, self._pipes = _spawn_core(core)
            self._popen, self.pid = popen, popen.pid
            self._thread.name = f"agent-subprocess-core-{self.pid}"
            # The one ordering against PID reuse: the watch opens before any
            # `kill` can see (and, inside `Popen`, reap) the child, so its PID
            # is still the core's own.
            if os.name != "nt":
                self._watch = _ExitWatch.open(self.pid)
        finally:
            self._published.set()  # without a core the thread just ends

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

    def watch(self, on_exit: Callable[[], None]) -> None:
        """Call `on_exit` on the loop once the core is reaped; call it on the loop's thread."""
        with self._lock:
            self._on_exit = weakref.WeakMethod(on_exit)  # type: ignore[arg-type]
            reaped = self._returncode is not None
        if reaped:
            self._loop.call_soon(self._exited_on_loop)

    def unpiped(self, fd: int) -> None:
        """The SDK's end of pipe `fd` is closed; the last one ends this owner's duty."""
        with self._lock:
            self._open.discard(fd)
            if not self._open:
                self._unpiped.set()

    def abandon(self, adopted: set[int]) -> None:
        """Kill a core whose launch failed; close the pipe ends no transport adopted.

        The loop closes the adopted ones and confirms each (`unpiped`).
        """
        for fd in (0, 1, 2):
            if fd not in adopted:
                self.pipe(fd).close()
                self.unpiped(fd)
        try:
            self.kill()
        except OSError:
            pass  # it ends at stdin EOF; this owner still reaps it

    def _run(self) -> None:
        self._published.wait()
        if self._popen is None:
            return
        self._await_exit()
        with self._lock:
            self._returncode = self._popen.wait()
            self._popen = None
            report = self._on_exit is not None
        if report and not self._loop.is_closed():
            try:
                self._loop.call_soon_threadsafe(self._exited_on_loop)
            except RuntimeError:
                pass  # the loop closed; released below
        # Until the loop confirms every pipe end closed and took the report,
        # a loop closed meanwhile (even with every pipe closed but the report
        # still queued) leaves the release to this owner.
        while not (self._unpiped.is_set() and (not report or self._reported.is_set())):
            if self._release_if_orphaned():
                return
            (self._reported if self._unpiped.is_set() else self._unpiped).wait(self.CHECK)

    def _await_exit(self) -> None:
        """Return once the core exited, unreaped on POSIX unless polled under the lock."""
        assert self._popen is not None
        delay = self.POLL[0]
        try:
            while True:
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
                    time.sleep(delay)
                    delay = min(2 * delay, self.POLL[1])
                self._release_if_orphaned()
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

    def _exited_on_loop(self) -> None:
        self._reported.set()
        on_exit = self._on_exit() if self._on_exit is not None else None
        if on_exit is not None:
            on_exit()

    def _release_if_orphaned(self) -> bool:
        """Close the pipe ends and tell the operation once the loop closed; True then."""
        if not self._loop.is_closed():
            return False
        if not self._released:
            self._released = True
            for pipe in self._pipes:
                pipe.close()
            on_orphaned = self._on_orphaned()
            if on_orphaned is not None:
                on_orphaned()
        return True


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
        core: Path,
        operation: Operation,
        sink: Sink,
        *,
        watchdog_seconds: float = WATCHDOG_SECONDS,
        on_settled: Callable[[Finished], None] | None = None,
        session_sink: SessionSink | None = None,
        session_can_read: Callable[[], bool] | None = None,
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
        self._session_can_read = session_can_read
        self._opening_hello: Hello | None = None
        self._session_hello: Hello | None = None
        self._flow = asyncio.Event()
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
        # Set once every pipe of a started core is connected.
        self._process: _CoreProcess | None = None
        self._pipes: dict[int, asyncio.BaseTransport] = {}
        self._open_pipes: set[int] = set()
        self._disposed = False
        # Set once the SDK's ends of the core's pipes are all closed.
        self._unpiped: asyncio.Future[None] = self._loop.create_future()
        self._stdin: asyncio.WriteTransport | None = None
        # Built once the request is known to be valid: an invalid one fails before.
        self._inbound: InboundFrames | SessionFrames | None = None
        self._request: RequestFrame | bytes | None = None
        self._timer: asyncio.TimerHandle | None = None
        self._launching: asyncio.Task | None = None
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
        _LIVE.add(self._task)
        self._task.add_done_callback(self._on_done)

    async def result(self) -> Finished:
        """The settled outcome; awaiting it never cancels the operation."""
        return await asyncio.shield(self._settled)

    async def closed(self) -> None:
        """Wait until the core has exited and every handle is closed.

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

    async def session_offer(self, offer: Callable[[], bool]) -> None:
        """Retry the held frame without reading another until there is capacity."""
        await self._wait_flow(offer, reading=True)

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
        # A Proactor write can have an already-failed completion and no
        # queued bytes while the transport still reports an open pipe.
        completion = getattr(self._stdin, "_write_fut", None)
        if self._opening_hello is not None and completion is not None:
            completion.add_done_callback(self._on_open_write_done)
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
        if self._process is None:
            self._facts.process = "never"
        self._facts.eof = True
        self.cancel()
        self._evaluate()
        # A lifecycle cancelled before its first step never ran its cleanup.
        self._dispose()

    def _abandon(self) -> None:
        """Stop serving the core: no more reads or writes, and no launch.

        A cancelled launch kills the core it started (`_open`), and the
        core's `_CoreProcess` reaps it.
        """
        self._give_up_stdin()
        self._close_pipe(1, "stdout_closed")
        self._facts.eof = True
        if self._launching is not None:
            self._launching.cancel()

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
        """Validate and encode the request, then start the core with three pipes."""
        try:
            if isinstance(self._operation, SessionOperation):
                # The core applies the provider startup timeout after it receives open.
                budget, self._request = _SESSION_HANDSHAKE_SECONDS, self._operation.frame()
            else:
                budget, self._request = prepare(self._operation)
            self._inbound = self._operation.inbound()
        except WireError as error:
            self._facts.rejected = RunError(error.code, error.message)
            self._evaluate()
            return False
        self._facts.deadline = self._started + budget
        # Scheduled before the launch, so the deadline also bounds the launch.
        if not self._evaluate().terminate and _runnable(self._core):
            await self._launch()
        if self._process is None:
            self._facts.process = "never"
            self._request = None
            if self._facts.handshake_error is None:
                self._facts.handshake_error = (self._now(), _cannot_run(self._core))
            self._evaluate()
            return False
        self._facts.process = "running"
        self._evaluate()
        return True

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
        if not launch.cancelled():
            error = launch.exception()
            if error is not None and not isinstance(error, (OSError, NotImplementedError)):
                raise error

    async def _open(self) -> None:
        """Start the core, connect its three pipes to the loop, then attach it.

        A failure or cancellation before every pipe is connected kills the
        core and closes what was opened; its `_CoreProcess` still reaps it.
        A loop without pipe support raises `NotImplementedError`.
        """
        process = _CoreProcess(self._core, self._loop, self._orphaned)
        try:
            for fd, connect in (
                (0, self._loop.connect_write_pipe),
                (1, self._loop.connect_read_pipe),
                (2, self._loop.connect_read_pipe),
            ):
                await connect(lambda fd=fd: _CorePipe(self, process, fd), process.pipe(fd))
        except BaseException:
            for fd in (0, 1, 2):
                self._close_pipe(fd)
            process.abandon(set(self._pipes))
            raise
        self._connected(process)

    def _on_pipe_made(self, fd: int, pipe: asyncio.BaseTransport) -> None:
        """A pipe of the core connected; it counts as open from now on."""
        self._pipes[fd] = pipe
        self._open_pipes.add(fd)

    def _orphaned(self) -> None:
        """The caller closed the loop under this operation; called on the core owner's thread.

        The owner closed the pipe ends. Nothing of the loop runs any more,
        so the lifecycle is released for collection.
        """
        _LIVE.discard(self._task)

    def _connected(self, process: _CoreProcess) -> None:
        self._process = process
        self._stdout.set_transport(self._pipes[1])  # type: ignore[arg-type]
        self._stdin = self._pipes[0]  # type: ignore[assignment]
        # Pause at any unsent byte, so `_on_flushed` means "all written".
        self._stdin.set_write_buffer_limits(high=0)  # type: ignore[union-attr]
        if self._trace is not None:
            self._trace.record("spawn", pid=process.pid, stdin=self._stdin)
        process.watch(self._on_exit)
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
        self.write_frame(request if isinstance(request, bytes) else request.stamp(remaining))

    def _on_open_write_done(self, completion: asyncio.Future[int]) -> None:
        if self._opening_hello is None:
            return
        if completion.cancelled() or completion.exception() is not None:
            self._failed_session_open()
        else:
            self._on_flushed()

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
        if not isinstance(self._operation, SessionOperation):
            self._log_hello(hello)
        self._evaluate()  # timer and trace bookkeeping, before the last clock sample
        # Authorized only before the deadline; nothing runs before the write.
        budget = decide(self._facts, self._loop.time(), self._watchdog_seconds).budget
        self._greeted = True
        if budget is None:
            self._give_up_stdin()  # too late for a request; stdin EOF ends the core
            self._evaluate()
            return
        if isinstance(self._operation, SessionOperation):
            if self._stdin_closed():
                self._failed_session_open()
                return
            self._opening_hello = hello
        self._send_request(budget)
        if self._facts.cancelled_at is not None:
            self.cancel()  # a cancel that came while the handshake finished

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
        """Kill a live core once per `reason`; True when the kill was sent.

        If the OS refuses, stdin EOF and the watchdog remain.
        """
        if self._process is None or self._reaped() or reason in self._kills:
            return False
        self._kills.add(reason)
        if self._trace is not None:
            self._trace.record("kill", reason=reason)
        try:
            self._process.kill()
        except OSError:
            if self._trace is not None:
                self._trace.record("kill_failed")
            self._give_up_stdin()
            return False
        return True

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
        if self._trace is not None:
            await self._trace.frame(line)
        if self._expired or self._terminating or self._settled.done() or self._facts.session_failure is not None:
            return
        # Frames arrive only from a launched core, which needs a valid request.
        assert self._inbound is not None
        frame = self._inbound.accept(line)
        if isinstance(frame, Hello):
            self._on_hello(frame)
            return
        if isinstance(frame, dict):
            assert isinstance(self._operation, SessionOperation)
            if frame["type"] != "finished":
                assert self._session_sink is not None
                self._evaluate()
                if not self._settled.done():
                    await self._session_sink(frame, len(line) + 1)
                return
            frame = self._operation.finished(frame)
        if not isinstance(frame, Finished):
            # Validation may have crossed the deadline or the watchdog.
            self._evaluate()
            if not self._settled.done():
                self._sink(frame)
            return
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
                RunError(error.code, error.message)
                if isinstance(self._operation, SessionOperation) and error.code == "unsupported_setting"
                else _HANDSHAKE_FAILED
            )
            self._fail_handshake(cause)
            return
        if error.code == "consumer_stalled":
            self._facts.session_failure = RunError(error.code, error.message)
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
        decision = decide(self._facts, self._loop.time(), self._watchdog_seconds)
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
            killed = _KILL_AT_EXPIRY and self._kill("expiry")
            if not killed and not self._released.done():
                self._released.set_result(None)
        if decision.terminate:
            self._terminate()
        if decision.outcome is not None and not self._settled.done():
            outcome = decision.outcome
            if isinstance(outcome, RunError):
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
