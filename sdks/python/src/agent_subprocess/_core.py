"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` owns one core process from start to reaping. Its parts
follow docs/protocol.md: the resolver (`resolve_core`), the launch
(`_spawn`), the single stdin writer (`_write`), the handshake (`_on_hello`),
the stdout reader (`_read`) and the decision (`decide`), which alone turns
the recorded facts into an outcome, watchdog included. Every path, internal
failures included, settles the operation exactly once; reaping continues in
the background and never delays the caller.

Frames hold prompts and answers, so nothing here logs or raises their
contents. Core stderr is drained and discarded.
"""

import asyncio
import logging
import math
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


@dataclass(slots=True)
class Facts:
    """What happened to one operation, each with the loop time it happened.

    The transport only records facts; `decide` alone turns them into an
    outcome, so every settle point applies the same rules.
    """

    deadline: float = math.inf
    # "pending" until the launch ends, then "running" or "never".
    process: str = "pending"
    rejected: RunError | None = None
    internal: bool = False
    cancelled_at: float | None = None
    hello_at: float | None = None
    # The first handshake failure (bad first frame, EOF before hello, launch).
    handshake_error: tuple[float, str] | None = None
    kill_failed_at: float | None = None
    cancel_written_at: float | None = None
    stdin_closed_at: float | None = None
    exited_at: float | None = None
    eof: bool = False
    finished: Finished | None = None
    # Why the core broke the protocol after the handshake.
    problem: str | None = None


@dataclass(frozen=True, slots=True)
class Decision:
    """The outcome for a set of facts at one instant, and what to do meanwhile."""

    outcome: RunError | Finished | None = None
    at: str = ""
    greeted: bool = False
    # A handshake failed and the started core must be killed.
    terminate: bool = False
    # The watchdog ran out: stop serving the core.
    expire: bool = False
    # (time, trigger) of the one watchdog arm, once there is one.
    armed: tuple[float, str] | None = None
    deadline_passed: bool = False
    # When the outcome can next change by time alone.
    wake: float | None = None


def decide(facts: Facts, now: float, watchdog: float) -> Decision:
    """Decide the operation's outcome from `facts` as of `now`.

    Pure. An elapsed deadline counts from the deadline instant, whether or
    not its timer ran, and a watchdog counts from its first trigger's
    instant, so a callback still queued behind a slow frame changes nothing.
    Before the handshake the first of cancel, deadline and handshake failure
    wins, and it settles once no core runs. After it, the first of the
    deadline, the cancel write, giving up stdin and the core's exit arms the
    watchdog; the operation settles at expiry, at a validated `finished`, or
    once stdout EOF and the exit were both observed.
    """
    if facts.rejected is not None:
        return Decision(facts.rejected, "request")
    if facts.internal:
        return Decision(RunError("core_error", _INTERNAL), "internal")
    passed = now >= facts.deadline
    deadline = facts.deadline if passed else None
    pending_deadline = None if passed else facts.deadline
    hello = math.inf if facts.hello_at is None else facts.hello_at
    # A recorded cancel or handshake failure stops frame handling, so one on
    # the same clock tick as a recorded hello came after it; the deadline is
    # the one cause time alone can bring, and on its instant it wins.
    causes = [
        (at, error)
        for at, error, wins_tie in (
            (facts.cancelled_at, _interrupted("cancelled"), False),
            (deadline, _interrupted("timeout"), True),
            *_handshake_failure(facts),
        )
        if at is not None and (at < hello or wins_tie and at == hello)
    ]
    if causes:
        error = min(causes, key=lambda cause: cause[0])[1]
        if facts.process == "never" or facts.exited_at is not None:
            return Decision(error, "handshake", deadline_passed=passed)
        if facts.kill_failed_at is None:
            return Decision(terminate=True, deadline_passed=passed)
        # The OS refused the kill: stdin EOF and the watchdog remain.
        armed = (facts.kill_failed_at, "kill_failed")
        expiry = armed[0] + watchdog
        if now >= expiry:
            return Decision(
                error, "expiry", terminate=True, expire=True, armed=armed, deadline_passed=passed
            )
        return Decision(terminate=True, armed=armed, deadline_passed=passed, wake=expiry)
    if facts.hello_at is None:
        return Decision(deadline_passed=passed, wake=pending_deadline)
    triggers = [
        (at, cause)
        for at, cause in (
            (deadline, "deadline"),
            (facts.cancel_written_at, "cancel"),
            (facts.stdin_closed_at, "stdin_close"),
            (facts.exited_at, "core_exit"),
        )
        if at is not None
    ]
    armed = min(triggers) if triggers else None
    expiry = None if armed is None else armed[0] + watchdog
    state = {"greeted": True, "armed": armed, "deadline_passed": passed}
    if expiry is not None and now >= expiry:
        return Decision(RunError("core_error", _EXPIRED), "expiry", expire=True, **state)
    if facts.finished is not None:
        return Decision(facts.finished, "finished", **state)
    if facts.eof and facts.exited_at is not None:
        interruptions = [
            (at, code)
            for at, code in ((facts.cancelled_at, "cancelled"), (deadline, "timeout"))
            if at is not None
        ]
        if interruptions:
            error = _interrupted(min(interruptions)[1])
        else:
            error = RunError("core_error", facts.problem or _EXITED)
        return Decision(error, "eof_and_exit", **state)
    wakes = [at for at in (pending_deadline, expiry) if at is not None]
    return Decision(wake=min(wakes) if wakes else None, **state)


def _interrupted(code: str) -> RunError:
    return RunError(code, _INTERRUPTED[code])


def _handshake_failure(facts: Facts) -> list[tuple[float, RunError, bool]]:
    if facts.handshake_error is None:
        return []
    at, message = facts.handshake_error
    return [(at, RunError("core_error", message), False)]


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
    the `finished` frame that settles the operation. `result` returns the
    settled `Finished`; `cancel` asks the core to stop. `watchdog_seconds`
    and `trace` exist for tests: a trace has `record(event, **detail)` and an
    awaitable `frame(line)`, called with each complete line before it is
    validated.

    Every event only records a fact and calls `_evaluate`, which asks
    `decide` and carries out its decision: kill, give up on the core,
    settle, or wake again later.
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
        self._facts = Facts()
        self._settled: asyncio.Future[Finished] = self._loop.create_future()
        self._stdout = asyncio.StreamReader(limit=_STREAM_LIMIT)
        self._exited: asyncio.Future[None] = self._loop.create_future()
        self._process: asyncio.SubprocessTransport | None = None
        self._stdin: asyncio.WriteTransport | None = None
        self._inbound = operation.inbound()
        self._request = b""
        self._timer: asyncio.TimerHandle | None = None
        self._greeted = False
        self._request_pending = False
        self._gave_up_stdin = False
        self._killed = False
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
        """Wait until the core has exited and every handle is closed."""
        await asyncio.shield(self._task)

    def cancel(self) -> None:
        """Ask the core to stop; the result says `cancelled` unless it settled first."""
        if self._settled.done():
            return
        if self._facts.cancelled_at is None:
            self._facts.cancelled_at = self._loop.time()
            if self._trace is not None:
                self._trace.record("interrupt", code="cancelled")
        if self._greeted:
            if self._request_pending or self._stdin_closed():
                # A cancel frame must not interleave with the unsent request,
                # and a closed stdin takes none: giving it up arms the watchdog.
                self._give_up_stdin()
            elif self._facts.cancel_written_at is None:
                self._facts.cancel_written_at = self._loop.time()
                self._write(CANCEL_FRAME)
        self._evaluate()

    # Lifecycle -------------------------------------------------------------

    async def _lifecycle(self) -> None:
        """Run the operation, then stay the reaping owner until the core exits."""
        try:
            if await self._spawn():
                await self._read()
                await self._exited
        except Exception as error:  # a defect here or in the caller's sink
            _LOG.error("The core transport failed: %s.", type(error).__name__)
            self._facts.internal = True
            self._evaluate()
            if self._abandon():
                await self._exited
        finally:
            self._dispose()

    def _on_done(self, task: asyncio.Task) -> None:
        """A cancelled lifecycle (loop shutdown) is a cancel with stdout abandoned.

        It may be cancelled before its first step; then no core was started.
        The exit callback and the timer stay the owners of what remains.
        """
        _LIVE.discard(task)
        if not task.cancelled():
            return
        if self._process is None:
            self._facts.process = "never"
        self._facts.eof = True
        self.cancel()

    def _abandon(self) -> bool:
        """Stop serving the core: no more reads or writes. True if it still runs."""
        self._give_up_stdin()
        self._close_pipe(1, "stdout_closed")
        return self._process is not None and not self._exited.done()

    def _dispose(self) -> None:
        """Release the handles; the process transport only once the core is gone.

        Closing it while the core runs would kill the core on POSIX, so a core
        left running here keeps its process handle until `_on_exit`.
        """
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
            self._facts.rejected = RunError(error.code, error.message)
            self._evaluate()
            return False
        self._facts.deadline = self._started + budget
        if self._facts.cancelled_at is None and _runnable(self._core):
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
            self._facts.process = "never"
            self._request = b""
            if self._facts.handshake_error is None:
                self._facts.handshake_error = (self._loop.time(), _cannot_run(self._core))
            self._evaluate()
            return False
        self._facts.process = "running"
        self._evaluate()  # a cancel or the deadline while starting terminates it
        return True

    def _connected(self, process: asyncio.SubprocessTransport) -> None:
        self._process = process
        self._stdout.set_transport(process.get_pipe_transport(1))  # type: ignore[arg-type]
        self._stdin = process.get_pipe_transport(0)  # type: ignore[assignment]
        # Pause at any unsent byte, so `_on_flushed` means "all written".
        self._stdin.set_write_buffer_limits(high=0)  # type: ignore[union-attr]
        if self._trace is not None:
            self._trace.record("spawn", pid=process.get_pid(), stdin=self._stdin)

    def _on_exit(self) -> None:
        assert self._process is not None
        self._facts.exited_at = self._loop.time()
        if self._trace is not None:
            self._trace.record("exit", code=self._process.get_returncode())
        self._exited.set_result(None)
        self._evaluate()
        if self._task.done():  # the lifecycle was abandoned; this is the last owner
            self._dispose()

    # Writer ----------------------------------------------------------------

    def _write(self, data: bytes) -> None:
        """The only place that writes the core's stdin."""
        assert self._stdin is not None
        self._stdin.write(data)

    def _send_request(self, remaining: float) -> None:
        self._request_pending = True
        request, self._request = self._request, b""
        self._write(with_deadline(request, remaining))
        self._on_flushed()

    def _on_flushed(self) -> None:
        if self._stdin is not None and self._stdin.get_write_buffer_size() == 0:
            self._request_pending = False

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
        self._request_pending = False
        self._request = b""
        if not self._stdin.is_closing():
            self._stdin.abort()
        self._facts.stdin_closed_at = self._loop.time()
        if self._trace is not None:
            self._trace.record("stdin_closed")

    def _close_pipe(self, fd: int, event: str) -> None:
        pipe = self._process.get_pipe_transport(fd) if self._process is not None else None
        if pipe is not None and not pipe.is_closing():
            pipe.close()
            if self._trace is not None:
                self._trace.record(event)

    # Handshake -------------------------------------------------------------

    def _on_hello(self, hello: Hello) -> None:
        assert self._process is not None
        now = self._loop.time()
        self._facts.hello_at = now
        decision = self._evaluate()
        if decision is None or not decision.greeted or self._greeted:
            return
        self._greeted = True
        if self._trace is not None:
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
        self._send_request(self._facts.deadline - now)

    def _fail_handshake(self, message: str) -> None:
        if self._facts.handshake_error is None:
            self._facts.handshake_error = (self._loop.time(), message)
        self._evaluate()

    def _kill(self) -> None:
        """Kill a live core once. If the OS refuses, stdin EOF and the watchdog remain."""
        if self._process is None or self._exited.done() or self._killed:
            return
        self._killed = True
        if self._trace is not None:
            self._trace.record("kill")
        try:
            self._process.kill()
        except OSError:
            self._facts.kill_failed_at = self._loop.time()
            if self._trace is not None:
                self._trace.record("kill_failed")
            self._give_up_stdin()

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
        self._facts.eof = True
        if self._trace is not None:
            self._trace.record("eof")
        if not self._greeted:
            self._fail_handshake(_HANDSHAKE_FAILED)
        else:
            self._give_up_stdin()
            self._evaluate()

    async def _frame(self, line: bytearray) -> None:
        if self._trace is not None:
            await self._trace.frame(line)
        if self._expired or self._terminating or self._settled.done():
            return
        frame = self._inbound.accept(line)
        if isinstance(frame, Hello):
            self._on_hello(frame)
            return
        if not isinstance(frame, Finished):
            # Validation may have crossed the deadline or the watchdog.
            self._evaluate()
            if not self._settled.done():
                self._sink(frame)
            return
        self._facts.finished = frame
        self._evaluate()
        if self._settled.done() and self._settled.result() is frame:
            self._sink(frame)
            self._give_up_stdin()

    def _frame_error(self, error: WireError) -> None:
        if not self._greeted:
            self._fail_handshake(_HANDSHAKE_FAILED)
            return
        if self._facts.problem is None:
            self._facts.problem = error.message
        self._give_up_stdin()
        self._evaluate()

    # Deciding --------------------------------------------------------------

    def _evaluate(self) -> Decision | None:
        """Ask `decide` about the facts now and carry out its decision."""
        if self._settled.done():
            return None
        decision = decide(self._facts, self._loop.time(), self._watchdog_seconds)
        if self._trace is not None:
            self._tell(decision)
        if decision.expire and not self._expired:
            self._expired = True
            self._abandon()
            if os.name == "nt":
                self._kill()
        if decision.terminate and not self._killed:
            self._terminating = True
            self._kill()
            if self._facts.kill_failed_at is not None:
                return self._evaluate()
        if decision.outcome is not None:
            outcome = decision.outcome
            if isinstance(outcome, RunError):
                outcome = self._operation.failure(outcome)
            self._settle(outcome, decision.at)
            return decision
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
            self._trace.record("armed", by=decision.armed[1], at=decision.armed[0])
        if decision.expire and "expired" not in self._told:
            self._told.add("expired")
            self._trace.record("expired", at=decision.armed[0] + self._watchdog_seconds)

    def _settle(self, finished: Finished, at: str) -> None:
        if self._timer is not None:
            self._timer.cancel()
            self._timer = None
        if self._trace is not None:
            self._trace.record("settle", at=at, alive=not self._exited.done())
        self._settled.set_result(finished)
