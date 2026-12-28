"""The one owner of a core process, from its launch to its reaping."""

import asyncio
import logging
import os
import subprocess
import threading
import time
import weakref
from collections.abc import Callable
from contextvars import copy_context
from typing import TYPE_CHECKING

from .._auth import AuthOperation
from .._codec.errors import WireError
from .._models import RunError
from .._operations.requests import InventoryOperation, first_request
from .._protocol_tables import AUTH_NO_CONSOLE
from .decision import _INTERNAL
from .exit_watch import _ExitWatch
from .locate import _BundledCore, _bundled_core, _cannot_run, _runnable
from .spawn import _close_resource, _pipe_closed, _spawn_core, _windows_has_console
from .startup import _Prepared, _StartupEnded, _StartupFailure, _StartupState

if TYPE_CHECKING:
    from .core_transport import CoreTransport


_LOG = logging.getLogger("agent_subprocess")
# asyncio keeps only weak references to tasks; a lifecycle still serving a
# core must not be collected while it waits.
_LIVE: set[asyncio.Task] = set()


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
            self._owner._feed(data)

    def connection_lost(self, exc: Exception | None) -> None:
        self._owner._on_pipe_closed(self._fd)
        # asyncio closes its handle after calling this protocol method.
        self._owner._loop.call_soon(self._process.unpiped, self._fd)

    def resume_writing(self) -> None:
        self._owner._on_flushed()


class _CoreProcess:
    """Prepare, start and supervise one child on its dedicated owner thread.

    The startup lock covers the offer and each transfer of a pipe to asyncio.
    No blocking work or loop scheduling runs under it. The separate reaping
    lock keeps a POSIX kill from signalling a reused PID.
    """

    CHECK = 0.25
    requested = False  # set by the loop before it writes the operation's request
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
            request, inbound = first_request(operation, host_cwd)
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
                RunError("unsupported_setting", AUTH_NO_CONSOLE),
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
                    if not self.requested:  # no provider to clean up, and no loop that could end it
                        _close_resource(self.kill)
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
