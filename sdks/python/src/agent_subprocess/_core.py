"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` owns one core process from start to reaping. Its parts
follow docs/protocol.md: the resolver (`resolve_core`), the launch
(`_spawn`), the single stdin writer (`_write`), the handshake (`_on_hello`),
the stdout reader (`_read`), the watchdog (`_arm`, `_on_expiry`) and
settling (`_settle`). Every path settles the operation exactly once; reaping
continues in the background and never delays the caller.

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
from ._wire import _PROVIDERS, _STATUS_OF_CODE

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
_INTERRUPTED = {
    "cancelled": "The run was cancelled.",
    "timeout": "The run exceeded its deadline.",
}
_HANDSHAKE_FAILED = "The core did not complete the protocol handshake."
_EXITED = "The core exited without a result."
_EXPIRED = "The core did not finish within the watchdog period."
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
    if "\0" in configured or not os.path.isabs(configured):
        raise ValueError(f"{CORE_PATH_VARIABLE} must be an absolute path to the core.")
    return Path(configured)


def core_path() -> Path | None:
    """The resolved core when it is a file, else None (the release scripts' view)."""
    path = resolve_core()
    return path if path.is_file() else None


def _unusable(core: Path) -> str | None:
    """Why `core` cannot be started, naming the path and the fix; None if it can."""
    try:
        mode = os.stat(core).st_mode
        usable = stat.S_ISREG(mode) and os.access(core, os.X_OK)
    except (OSError, ValueError):
        usable = False
    if usable:
        return None
    return (
        f"The core {core} is missing or not an executable file. Install a "
        "platform wheel of agent-subprocess from its GitHub release, which "
        f"bundles the core, or set {CORE_PATH_VARIABLE} to a built core."
    )


@dataclass(frozen=True, slots=True)
class RunOperation:
    """One run: its frame, its inbound checks and its synthesized results."""

    run_id: str
    request: RunRequest
    executable: object = None

    @property
    def budget(self) -> object:
        return self.request.deadline_seconds

    def frame(self, seconds: object) -> bytes:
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

    def frame(self, seconds: object) -> bytes:
        return encode_list_providers(self.include_usage, seconds, self.executables)  # type: ignore[arg-type]

    def inbound(self) -> InboundFrames:
        return InboundFrames()

    def failure(self, error: RunError) -> Finished:
        usage = "unavailable" if self.include_usage is True else "not_requested"
        return Finished(
            tuple(ProviderInfo(name, usage_status=usage, error=error) for name in _PROVIDERS)
        )


Operation = RunOperation | InventoryOperation
Sink = Callable[[RunEvent | Finished], None]


class Trace:
    """Private instrumentation for the transport tests; this one records nothing.

    `record` names what happened (`write`, `hello`, `armed`, `kill`, `exit`,
    `stdin_closed`, `stdout_closed`, `expired`, `deliver`, `settle`) with
    details. `frame` is awaited with each complete line before it is
    validated.
    """

    def record(self, event: str, **detail: object) -> None:
        pass

    async def frame(self, line: bytearray) -> None:
        pass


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
    asks the core to stop. `watchdog_seconds` and `trace` exist for tests.
    """

    def __init__(
        self,
        core: Path,
        operation: Operation,
        sink: Sink,
        *,
        watchdog_seconds: float = WATCHDOG_SECONDS,
        trace: Trace | None = None,
    ):
        self._loop = asyncio.get_running_loop()
        self._core = core
        self._operation = operation
        self._sink = sink
        self._watchdog_seconds = watchdog_seconds
        self._trace = trace or Trace()
        self._settled: asyncio.Future[Finished] = self._loop.create_future()
        self._stdout = asyncio.StreamReader(limit=_STREAM_LIMIT)
        self._exited: asyncio.Future[None] = self._loop.create_future()
        self._process: asyncio.SubprocessTransport | None = None
        self._stdin: asyncio.WriteTransport | None = None
        self._inbound = operation.inbound()
        # The budget counts from the call, so startup and the handshake count.
        self._started = self._loop.time()
        self._deadline = self._started
        self._timers: list[asyncio.TimerHandle] = []
        self._greeted = False
        self._request_pending = False
        self._cancel_written = False
        # The first of cancel and deadline: it decides an interrupted result.
        self._interruption: str | None = None
        # A handshake outcome, settled once the killed core is reaped.
        self._handshake_error: RunError | None = None
        self._watchdog: asyncio.TimerHandle | None = None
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
            self._close_stdin()
        elif not self._cancel_written and not self._stdin_closed():
            self._cancel_written = True
            self._write(CANCEL_FRAME)
            self._arm("cancel")

    # Lifecycle -------------------------------------------------------------

    async def _lifecycle(self) -> None:
        try:
            if await self._spawn():
                await self._read()
                await self._exited
        except asyncio.CancelledError:
            # The loop is shutting down: stdin EOF makes the core end the
            # providers, as it does for a host that died.
            self._close_stdin()
            self._settle(self._operation.failure(self._interrupted("cancelled")), "abandoned")
            raise
        finally:
            for timer in self._timers:
                timer.cancel()
            if self._exited.done() and self._process is not None:
                # Closing earlier would kill a live core.
                self._process.close()

    async def _spawn(self) -> bool:
        """Validate the request, then start the core with three pipes."""
        try:
            self._operation.frame(self._operation.budget)
        except WireError as error:
            self._settle(self._operation.failure(RunError(error.code, error.message)), "request")
            return False
        self._deadline = self._started + self._operation.budget  # type: ignore[operator]
        self._timers.append(self._loop.call_at(self._deadline, self._on_deadline))
        if self._handshake_error is not None:
            self._settle_handshake()
            return False
        problem = _unusable(self._core)
        if problem is None:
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
                problem = f"The core {self._core} could not be started."
        if problem is not None:
            self._settle(self._operation.failure(RunError("core_error", problem)), "launch")
            return False
        if self._handshake_error is not None:  # cancelled or out of time while starting
            self._kill()
        return True

    def _connected(self, process: asyncio.SubprocessTransport) -> None:
        self._process = process
        self._trace.record("spawn", pid=process.get_pid())
        self._stdout.set_transport(process.get_pipe_transport(1))  # type: ignore[arg-type]
        self._stdin = process.get_pipe_transport(0)  # type: ignore[assignment]
        # Pause at any unsent byte, so `_on_flushed` means "all written".
        self._stdin.set_write_buffer_limits(high=0)  # type: ignore[union-attr]

    def _on_exit(self) -> None:
        assert self._process is not None
        self._trace.record("exit", code=self._process.get_returncode())
        self._exited.set_result(None)
        self._arm("core_exit")
        if self._handshake_error is not None:
            self._settle_handshake()
        else:
            self._settle_at_eof_and_exit()

    # Writer ----------------------------------------------------------------

    def _write(self, data: bytes) -> None:
        """The only place that writes the core's stdin."""
        self._trace.record("write", data=data)
        assert self._stdin is not None
        self._stdin.write(data)

    def _send_request(self, remaining: float) -> None:
        self._request_pending = True
        self._write(self._operation.frame(remaining))
        self._on_flushed()

    def _on_flushed(self) -> None:
        if self._stdin is not None and self._stdin.get_write_buffer_size() == 0:
            self._request_pending = False

    def _stdin_closed(self) -> bool:
        return self._stdin is None or self._stdin.is_closing()

    def _close_stdin(self) -> None:
        """Abort stdin: unsent bytes are dropped, never waited for."""
        if self._stdin_closed():
            return
        self._stdin.abort()
        self._request_pending = False
        self._trace.record("stdin_closed")
        self._arm("stdin_close")

    # Handshake -------------------------------------------------------------

    def _on_hello(self, hello: Hello) -> None:
        remaining = self._deadline - self._loop.time()
        if remaining <= 0:  # the deadline timer is due but has not run yet
            self._on_deadline()
            return
        self._greeted = True
        assert self._process is not None
        self._trace.record("hello")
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

        The outcome settles once the core is reaped.
        """
        if self._handshake_error is None:
            self._handshake_error = error
        if self._exited.done():
            self._settle_handshake()
        else:
            self._kill()

    def _settle_handshake(self) -> None:
        assert self._handshake_error is not None
        self._settle(self._operation.failure(self._handshake_error), "handshake")

    def _kill(self) -> None:
        if self._process is not None and not self._exited.done():
            self._trace.record("kill")
            self._process.kill()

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
        if self._settled.done():
            return
        if not self._greeted:
            self._fail_handshake(RunError("core_error", _HANDSHAKE_FAILED))
        else:
            self._close_stdin()
            self._settle_at_eof_and_exit()

    async def _frame(self, line: bytearray) -> None:
        await self._trace.frame(line)
        if self._expired or self._handshake_error is not None:
            return
        frame = self._inbound.accept(line)
        if isinstance(frame, Hello):
            self._on_hello(frame)
            return
        kind = frame.kind if isinstance(frame, RunEvent) else "finished"
        self._trace.record("deliver", kind=kind)
        self._sink(frame)
        if isinstance(frame, Finished):
            self._settle(frame, "finished")
            self._close_stdin()

    def _frame_error(self, error: WireError) -> None:
        if not self._greeted:
            self._fail_handshake(RunError("core_error", _HANDSHAKE_FAILED))
            return
        if self._problem is None:
            self._problem = error.message
        self._close_stdin()

    # Watchdog and settling -------------------------------------------------

    def _interrupt(self, code: str) -> None:
        if self._interruption is None:
            self._interruption = code
        self._trace.record("interrupt", code=code)

    @staticmethod
    def _interrupted(code: str) -> RunError:
        return RunError(code, _INTERRUPTED[code])

    def _on_deadline(self) -> None:
        if self._settled.done():
            return
        self._interrupt("timeout")
        if self._greeted:
            self._arm("deadline")
        else:
            self._fail_handshake(self._interrupted("timeout"))

    def _arm(self, cause: str) -> None:
        """Start the one watchdog at its first trigger."""
        if self._watchdog is not None:
            return
        self._trace.record("armed", by=cause)
        self._watchdog = self._loop.call_later(self._watchdog_seconds, self._on_expiry)
        self._timers.append(self._watchdog)

    def _on_expiry(self) -> None:
        """Give up on the core: close both handles, and on Windows kill it.

        On POSIX a live core stays the owner of provider cleanup, and the
        subprocess transport is not closed, since that would kill it.
        """
        self._expired = True
        self._trace.record("expired")
        self._close_stdin()
        if self._process is not None:
            self._process.get_pipe_transport(1).close()  # type: ignore[union-attr]
            self._trace.record("stdout_closed")
        if os.name == "nt":
            self._kill()
        self._settle(self._operation.failure(RunError("core_error", _EXPIRED)), "expiry")

    def _settle_at_eof_and_exit(self) -> None:
        if not (self._eof and self._exited.done()):
            return
        if self._interruption is not None:
            error = self._interrupted(self._interruption)
        else:
            error = RunError("core_error", self._problem or _EXITED)
        self._settle(self._operation.failure(error), "eof_and_exit")

    def _settle(self, finished: Finished, at: str) -> None:
        if self._settled.done():
            return
        self._trace.record("settle", at=at, alive=not self._exited.done())
        self._settled.set_result(finished)
