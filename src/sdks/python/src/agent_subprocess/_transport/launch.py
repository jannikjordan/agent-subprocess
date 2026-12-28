"""The launch of a `CoreTransport`: deadline, owner thread and pipes."""

import asyncio
import logging
import os
from pathlib import Path

from .. import _protocol_tables as tables
from .._codec.errors import WireError
from .._codec.outbound import _deadline
from .._operations.requests import RunOperation, SessionOperation, asks
from .decision import _INTERNAL, decide
from .locate import _cannot_run
from .core_process import _CorePipe, _CoreProcess
from .spawn import _close_resource
from .startup import _StartupEnded

_SESSION_HANDSHAKE_SECONDS = float(tables.SESSION_HANDSHAKE_SECONDS)


_LOG = logging.getLogger("agent_subprocess")


class Launch:
    """Arms the deadline, starts the core and adopts its pipes."""

    async def _spawn(self) -> bool:
        """Arm the deadline and start request preparation on the core's owner."""
        try:
            budget = (
                _SESSION_HANDSHAKE_SECONDS if isinstance(self._operation, SessionOperation)
                else _deadline(self._operation.budget)
            )
        except WireError as error:
            if not asks(self._operation):
                self._facts.rejected = error.run_error()
                self._facts.process = "never"
                self._evaluate()
                return False
            budget = self._undated_check()
        self._facts.deadline = self._started + budget
        if self._expired or self._evaluate().expire:
            return False
        host_cwd = None
        if isinstance(self._operation, RunOperation) and self._operation.executable is not None:
            try:
                host_cwd = os.getcwd()  # a later chdir must not change relative launcher resolution
            except OSError as error:
                host_cwd = error.with_traceback(None)  # only relative launchers need it
        self._host_cwd = host_cwd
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
