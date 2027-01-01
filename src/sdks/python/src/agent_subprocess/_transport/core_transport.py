"""One operation over one core process."""

import asyncio
import itertools
from collections.abc import Callable

from .. import _protocol_tables as tables
from .._codec.inbound import InboundFrames
from .._codec.outbound import CANCEL_FRAME
from .._codec.results import Finished, Hello
from .._codec.session import SessionFrames
from .._install import InstallOperation
from .._operations.requests import Operation, RequestFrame, SessionSink, Sink, asks
from .._trust import TrustOperation
from .._update import UpdateOperation
from .check_stage import CheckStage
from .deciding import Deciding
from .decision import Facts, Instant
from .flow import SessionFlow
from .handshake import Handshake
from .launch import Launch
from .lifecycle import Lifecycle
from .locate import CoreLocation
from .core_process import _CoreProcess
from .reader import Reader

WATCHDOG_SECONDS = float(tables.WATCHDOG_SECONDS)


# The stdout reader pauses the pipe at twice this many unread bytes.
_STREAM_LIMIT = 64 * 1024


class CoreTransport(SessionFlow, Lifecycle, Launch, Handshake, Reader, Deciding, CheckStage):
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
        trace=None,
        started: float | None = None,
        wishes: tuple[str, ...] = (),
    ):
        self._loop = asyncio.get_running_loop()
        # The budget counts from the call (or `started`), so startup and the handshake count.
        self._started = self._loop.time() if started is None else started
        self._observations = itertools.count()
        self._core = core
        self._operation = operation
        #: The "local only" members every request of this client carries.
        self._wishes = wishes
        self._sink = sink
        self._on_settled = on_settled
        self._session_sink = session_sink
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
        self._request: RequestFrame | bytes | None = None
        self._timer: asyncio.TimerHandle | None = None
        self._launching: asyncio.Task | None = None
        self._inventory_hello = Hello(0, "")
        self._init_check(asks(operation))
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

    async def settled_result(self) -> Finished:
        """The outcome for a caller that owns the operation: one that leaves
        stops the core and lets it settle before unwinding."""
        try:
            return await self.result()
        except asyncio.CancelledError:
            self.cancel()
            await self.result()
            raise

    async def closed(self) -> None:
        """Wait until the core has exited and every handle is closed.

        If startup exceeds the watchdog, this confirms logical disposal.
        The owner still kills and reaps any core whose spawn returns later.

        After a watchdog expiry on POSIX, or on Windows when the OS refused
        the kill, the SDK leaves the core running, so this then waits for the
        core's own exit, which its `_CoreProcess` reports.
        """
        await asyncio.shield(self._cleaned)


    def send_input(self, frame: bytes) -> bool:
        """Write a frame the running operation reads; False when the request is not out or no longer runs."""
        if self._settled.done() or not self._greeted or self._request is not None or self._stdin_closed():
            return False
        self._write(frame)
        return True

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
        if self._request_pending or self._holding or self._stdin_closed():
            # A cancel frame must not interleave with the unsent request,
            # and a closed stdin takes none: giving it up arms the watchdog.
            self._give_up_stdin()
        elif self._facts.cancel_written_at is None:
            self._facts.cancel_written_at = self._now()
            self._write(CANCEL_FRAME)
        self._evaluate()

    def _now(self) -> Instant:
        return self._loop.time(), next(self._observations)
