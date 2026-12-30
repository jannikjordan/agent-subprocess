"""The flow control and the command side of a `CoreTransport`."""

import asyncio
import os
from collections.abc import Callable

from .._codec.errors import WireError
from .._codec.inbound import InboundFrames
from .._codec.results import Hello
from .._codec.session import SessionFrames

_DEFER_SESSION_OPEN_FLUSH = os.name == "nt"


class SessionFlow:
    """Session commands, receipts and the single written frame."""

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
                # A timer may run up to one clock tick early, so every refusal arms it anew.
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
