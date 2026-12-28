"""The lifecycle task of a `CoreTransport`."""

import asyncio
import logging

from .._operations.requests import SessionOperation
from .core_process import _LIVE

_LOG = logging.getLogger("agent_subprocess")


class Lifecycle:
    """Owns the core until it exits or expires, then disposes of the pipes."""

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
        self._operation = self._request = self._hello = None  # type: ignore[assignment]
        self._sink = lambda frame: None
        self._session_sink = self._session_can_read = None
        self._on_settled = None
        self._inbound = None
        self._facts.finished = None
        self._stdout = asyncio.StreamReader()
        self._stdout.feed_eof()
