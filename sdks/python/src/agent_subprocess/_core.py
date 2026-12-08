"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` owns one core process from start to reaping. Its parts
follow docs/protocol.md: the resolver (`resolve_core`), the launch
(`_spawn`), the single stdin writer (`_write`), the handshake (`_on_hello`),
the stdout reader (`_read`), the watchdog (`_arm`, `_expire`) and settling
(`_settle`). Every path, internal failures included, settles the operation
exactly once; reaping continues in the background and never delays the
caller.

Frames hold prompts and answers, so nothing here logs or raises their
contents. Core stderr is drained and discarded.
"""

import asyncio
import logging
import os
import stat
import subprocess
from collections.abc import Callable, Mapping
from dataclasses import dataclass, replace
from pathlib import Path

from ._models import ProviderInfo, RunError, RunEvent, RunRequest, RunResult
from ._wire import (
    CANCEL_FRAME,
    Finished,
    Hello,
    InboundFrames,
    LineReader,
    WireError,
    encode_list_providers,
    encode_run,
)
from ._wire import _PROVIDERS, _STATUS_OF_CODE, _deadline

CORE_NAME = "agent-subprocess-core.exe" if os.name == "nt" else "agent-subprocess-core"
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
WATCHDOG_SECONDS = 30.0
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
# asyncio keeps only weak references to tasks; a core being reaped must not
# lose its task to garbage collection, which would kill a live child.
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
        return encode_run(self.run_id, request, self.executable)

    def inbound(self) -> InboundFrames:
        return InboundFrames(self.run_id, self.request.provider)

    def failure(self, error: RunError) -> Finished:
        status = _STATUS_OF_CODE.get(error.code, "failed")
        return Finished(RunResult(self.run_id, self.request.provider, status, error=error))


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


Operation = RunOperation | InventoryOperation
Sink = Callable[[RunEvent | Finished], None]


def prepare(operation: Operation) -> tuple[float, bytes]:
    """Validate the budget and encode the request once, deadline left open.

    Raises `WireError` (`invalid_request`) for anything that cannot be sent.
    """
    budget = _deadline(operation.budget)
    frame = operation.frame(_DEADLINE_TOKEN)
    if frame.count(_TOKEN_TEXT) != 1:  # the encoder's own layout, never the caller's data
        raise AssertionError("The request frame does not hold one deadline.")
    return budget, frame


def with_deadline(frame: bytes, seconds: float) -> bytes:
    """`frame` with the remaining budget in place of the token, same size."""
    number = repr(seconds).encode().ljust(len(_TOKEN_TEXT) - len(_DEADLINE_KEY))
    return frame.replace(_TOKEN_TEXT, _DEADLINE_KEY + number, 1)


class _CoreProtocol(asyncio.SubprocessProtocol):
    """Forwards the process callbacks to its transport; stderr is dropped."""

    def __init__(self, owner: "CoreTransport"):
        self._owner = owner

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self._owner._connected(transport)  # type: ignore[arg-type]

    def pipe_data_received(self, fd: int, data: bytes) -> None:
        if fd == 1:
            self._owner._stdout.feed_data(data)

    def pipe_connection_lost(self, fd: int, exc: Exception | None) -> None:
        if fd == 1:
            self._owner._stdout.feed_eof()

    def process_exited(self) -> None:
        self._owner._on_exit()

    def resume_writing(self) -> None:
        self._owner._on_flushed()


class CoreTransport:
    """One operation over one core process.

    Start it inside a running loop. `sink` receives each validated event and
    the `finished` frame. `result` returns the settled `Finished`; `cancel`
    asks the core to stop. `watchdog_seconds` and `trace` exist for tests:
    a trace has `record(event, **detail)` and an awaitable `frame(line)`,
    called with each complete line before it is validated.
    """

    def __init__(
        self,
        core: Path,
        operation: Operation,
        sink: Sink,
        *,
        watchdog_seconds: float = WATCHDOG_SECONDS,
        trace=None,
    ):
        self._loop = asyncio.get_running_loop()
        # The budget counts from the call, so startup and the handshake count.
        self._started = self._loop.time()
        self._core = core
        self._operation = operation
        self._sink = sink
        self._watchdog_seconds = watchdog_seconds
        self._trace = trace
        self._settled: asyncio.Future[Finished] = self._loop.create_future()
        self._stdout = asyncio.StreamReader(limit=_STREAM_LIMIT)
        self._exited: asyncio.Future[None] = self._loop.create_future()
        self._process: asyncio.SubprocessTransport | None = None
        self._stdin: asyncio.WriteTransport | None = None
        self._inbound = operation.inbound()
        self._request = b""
        self._deadline: float | None = None
        self._timers: list[asyncio.TimerHandle] = []
        self._greeted = False
        self._request_pending = False
        self._gave_up_stdin = False
        self._cancel_written = False
        self._killed = False
        # The first of cancel and deadline: it decides an interrupted result.
        self._interruption: str | None = None
        # A handshake outcome, settled once the killed core is reaped.
        self._handshake_error: RunError | None = None
        # The absolute time the watchdog expires, once armed.
        self._expiry: float | None = None
        self._expired = False
        self._eof = False
        # Why the core broke the protocol, for a core_error settled later.
        self._problem: str | None = None
        self._task = self._loop.create_task(self._lifecycle())
        _LIVE.add(self._task)
        self._task.add_done_callback(_LIVE.discard)

    async def result(self) -> Finished:
        """The settled outcome; awaiting it never cancels the operation."""
        return await asyncio.shield(self._settled)

    async def closed(self) -> None:
        """Wait until the core has exited and every handle is closed."""
        await asyncio.shield(self._task)

    def cancel(self) -> None:
        """Ask the core to stop; the result says `cancelled` unless it settled first."""
        if self._settled.done():
            return
        self._interrupt("cancelled")
        if not self._greeted:
            self._fail_handshake(self._interrupted("cancelled"))
        elif self._request_pending:
            # A cancel frame must not interleave with the unsent request.
            self._give_up_stdin()
        elif not self._cancel_written and not self._stdin_closed():
            self._cancel_written = True
            self._write(CANCEL_FRAME)
            self._arm("cancel")

    def _record(self, event: str, **detail: object) -> None:
        if self._trace is not None:
            self._trace.record(event, **detail)

    # Lifecycle -------------------------------------------------------------

    async def _lifecycle(self) -> None:
        """Run the operation, then stay the reaping owner until the core exits."""
        try:
            if await self._spawn():
                await self._read()
                await self._exited
        except asyncio.CancelledError:
            # The loop is shutting down: stdin EOF makes the core end the
            # providers, as it does for a host that died.
            self._settle(self._operation.failure(self._interrupted("cancelled")), "abandoned")
            raise
        except Exception as error:  # a defect here or in the caller's sink
            _LOG.error("The core transport failed: %s.", type(error).__name__)
            self._settle(self._operation.failure(RunError("core_error", _INTERNAL)), "internal")
            if self._abandon():
                await self._exited
        finally:
            self._dispose()

    def _abandon(self) -> bool:
        """Stop serving the core: no more reads or writes. True if it still runs."""
        self._give_up_stdin()
        self._close_pipe(1, "stdout_closed")
        return self._process is not None and not self._exited.done()

    def _dispose(self) -> None:
        """Release everything; the process transport only once the core is gone.

        Closing it while the core runs would kill the core on POSIX, so a core
        left running here keeps its process handle until `_on_exit`.
        """
        for timer in self._timers:
            timer.cancel()
        if self._process is None:
            return
        if self._exited.done():
            self._process.close()
            return
        self._give_up_stdin()
        self._close_pipe(1, "stdout_closed")
        self._close_pipe(2, "stderr_closed")

    async def _spawn(self) -> bool:
        """Validate and encode the request, then start the core with three pipes."""
        try:
            budget, self._request = prepare(self._operation)
        except WireError as error:
            self._settle(self._operation.failure(RunError(error.code, error.message)), "request")
            return False
        self._deadline = self._started + budget
        self._timers.append(self._loop.call_at(self._deadline, self._on_deadline))
        if self._handshake_error is None and _runnable(self._core):
            try:
                await self._loop.subprocess_exec(
                    lambda: _CoreProtocol(self),
                    str(self._core),
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    **_NEW_GROUP,
                )
            except (OSError, NotImplementedError):
                pass
        if self._process is None:
            # An earlier cancel or deadline keeps its outcome over a launch error.
            error = self._handshake_error or RunError("core_error", _cannot_run(self._core))
            self._settle(self._operation.failure(error), "launch")
            return False
        if self._handshake_error is not None:  # cancelled or out of time while starting
            self._kill()
        return True

    def _connected(self, process: asyncio.SubprocessTransport) -> None:
        self._process = process
        self._stdout.set_transport(process.get_pipe_transport(1))  # type: ignore[arg-type]
        self._stdin = process.get_pipe_transport(0)  # type: ignore[assignment]
        # Pause at any unsent byte, so `_on_flushed` means "all written".
        self._stdin.set_write_buffer_limits(high=0)  # type: ignore[union-attr]
        self._record("spawn", pid=process.get_pid(), stdin=self._stdin)

    def _on_exit(self) -> None:
        assert self._process is not None
        self._record("exit", code=self._process.get_returncode())
        self._exited.set_result(None)
        self._arm("core_exit")
        if self._handshake_error is not None:
            self._settle_handshake()
        else:
            self._settle_at_eof_and_exit()
        if self._task.done():  # the lifecycle was abandoned; this is the last owner
            self._dispose()

    # Writer ----------------------------------------------------------------

    def _write(self, data: bytes) -> None:
        """The only place that writes the core's stdin."""
        assert self._stdin is not None
        self._stdin.write(data)

    def _send_request(self, remaining: float) -> None:
        self._request_pending = True
        self._write(with_deadline(self._request, remaining))
        self._on_flushed()

    def _on_flushed(self) -> None:
        if self._stdin is not None and self._stdin.get_write_buffer_size() == 0:
            self._request_pending = False

    def _stdin_closed(self) -> bool:
        return self._stdin is None or self._stdin.is_closing()

    def _give_up_stdin(self) -> None:
        """Abort stdin, dropping unsent bytes, and arm the watchdog.

        It arms even when the core already closed its end: what counts is
        that the SDK will not write again.
        """
        if self._gave_up_stdin or self._stdin is None:
            return
        self._gave_up_stdin = True
        self._request_pending = False
        if not self._stdin.is_closing():
            self._stdin.abort()
        self._record("stdin_closed")
        if self._greeted:
            self._arm("stdin_close")

    def _close_pipe(self, fd: int, event: str) -> None:
        pipe = self._process.get_pipe_transport(fd) if self._process is not None else None
        if pipe is not None and not pipe.is_closing():
            pipe.close()
            self._record(event)

    # Handshake -------------------------------------------------------------

    def _on_hello(self, hello: Hello) -> None:
        assert self._process is not None and self._deadline is not None
        remaining = self._deadline - self._loop.time()
        if remaining <= 0:  # the deadline timer is due but has not run yet
            self._on_deadline()
            return
        self._greeted = True
        self._record("hello")
        _LOG.debug(
            "Core %s (pid %s) speaks protocol %s as version %s.",
            self._core,
            self._process.get_pid(),
            hello.protocol,
            hello.core_version,
            extra={
                "core_path": str(self._core),
                "core_pid": self._process.get_pid(),
                "protocol": hello.protocol,
                "core_version": hello.core_version,
            },
        )
        self._send_request(remaining)

    def _fail_handshake(self, error: RunError) -> None:
        """No provider runs before the request, so the core is killed on every OS.

        The first outcome wins, and it settles once a started core is reaped.
        """
        if self._handshake_error is not None:
            return
        self._handshake_error = error
        if self._exited.done():
            self._settle_handshake()
        else:
            self._kill()

    def _settle_handshake(self) -> None:
        assert self._handshake_error is not None
        self._settle(self._operation.failure(self._handshake_error), "handshake")

    def _kill(self) -> None:
        """Kill a live core once. If the OS refuses, stdin EOF and the watchdog remain."""
        if self._process is None or self._exited.done() or self._killed:
            return
        self._killed = True
        self._record("kill")
        try:
            self._process.kill()
        except OSError:
            self._record("kill_failed")
            self._give_up_stdin()
            self._arm("stdin_close")

    # Reader ----------------------------------------------------------------

    async def _read(self) -> None:
        """Drain stdout to EOF; after a bad frame, keep draining and discard."""
        lines = LineReader()
        while chunk := await self._stdout.read(_READ_CHUNK):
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
        self._eof = True
        self._record("eof")
        if self._settled.done():
            return
        if not self._greeted:
            self._fail_handshake(RunError("core_error", _HANDSHAKE_FAILED))
        else:
            self._give_up_stdin()
            self._settle_at_eof_and_exit()

    async def _frame(self, line: bytearray) -> None:
        if self._trace is not None:
            await self._trace.frame(line)
        if self._expired or self._handshake_error is not None:
            return
        frame = self._inbound.accept(line)
        # Validation can outlast the watchdog before its timer gets to run.
        if self._check_expiry():
            return
        if isinstance(frame, Hello):
            self._on_hello(frame)
            return
        if self._settled.done():
            return
        self._sink(frame)
        if isinstance(frame, Finished):
            self._settle(frame, "finished")
            self._give_up_stdin()

    def _frame_error(self, error: WireError) -> None:
        if not self._greeted:
            self._fail_handshake(RunError("core_error", _HANDSHAKE_FAILED))
            return
        if self._problem is None:
            self._problem = error.message
        self._give_up_stdin()

    # Watchdog and settling -------------------------------------------------

    def _interrupt(self, code: str) -> None:
        if self._interruption is None:
            self._interruption = code
        self._record("interrupt", code=code)

    @staticmethod
    def _interrupted(code: str) -> RunError:
        return RunError(code, _INTERRUPTED[code])

    def _on_deadline(self) -> None:
        if self._settled.done() or self._interruption == "timeout":
            return
        self._interrupt("timeout")
        if self._greeted:
            self._arm("deadline")
        else:
            self._fail_handshake(self._interrupted("timeout"))

    def _arm(self, cause: str) -> None:
        """Start the one watchdog at its first trigger."""
        if self._expiry is not None:
            return
        self._expiry = self._loop.time() + self._watchdog_seconds
        self._record("armed", by=cause)
        self._timers.append(self._loop.call_at(self._expiry, self._expire))

    def _check_expiry(self) -> bool:
        """Expire now if the watchdog time has passed, whether or not its timer ran."""
        if self._expiry is not None and self._loop.time() >= self._expiry:
            self._expire()
        return self._expired

    def _expire(self) -> None:
        """Give up on the core: close both handles, and on Windows kill it.

        On POSIX a live core stays the owner of provider cleanup, and the
        subprocess transport is not closed, since that would kill it.
        """
        if self._expired:
            return
        self._expired = True
        self._record("expired")
        self._abandon()
        if os.name == "nt":
            self._kill()
        self._settle(self._operation.failure(RunError("core_error", _EXPIRED)), "expiry")

    def _settle_at_eof_and_exit(self) -> None:
        if not (self._eof and self._exited.done()) or self._check_expiry():
            return
        if self._deadline is not None and self._loop.time() >= self._deadline:
            self._on_deadline()  # its timer may be due but not yet run
        if self._interruption is not None:
            error = self._interrupted(self._interruption)
        else:
            error = RunError("core_error", self._problem or _EXITED)
        self._settle(self._operation.failure(error), "eof_and_exit")

    def _settle(self, finished: Finished, at: str) -> None:
        if self._settled.done():
            return
        self._record("settle", at=at, alive=not self._exited.done())
        self._settled.set_result(finished)
