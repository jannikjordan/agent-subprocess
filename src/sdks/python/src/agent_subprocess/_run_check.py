"""The answer to a run's check, as `client.start` and `Session` show it.

`client.start` asks through the run's own transport. A `Session` built directly
has no chance to await, so it asks a core of its own first, in one short
synchronous call: hello, one `check` frame, one answer, end of input.
"""

import asyncio
import contextlib
import logging
import os
import subprocess
import threading
import time
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING

from ._codec.check import Checked, CheckFrames, Reported, StatusFrames
from ._transport import core_process, core_transport, handshake, locate, spawn
from ._transport.decision import _EXPIRED, _INTERNAL, _interrupted
from ._models import RunError, RunSettingError
from ._session_events import SessionError, SessionFailure
from ._codec.errors import MissingCoreFeature, WireError
from ._codec.inbound import InboundFrames
from ._codec.line_reader import LineReader
from ._codec.outbound import _deadline
from ._codec.results import Hello

if TYPE_CHECKING:
    from ._operations.requests import RunOperation

_LOG = logging.getLogger("agent_subprocess")

_CHUNK = 64 * 1024

# What a core is asked once it said hello: the frame and the decoder of its one
# answer, or the error that keeps it unasked.
Question = Callable[[Hello], "tuple[bytes, CheckFrames | StatusFrames] | RunError"]


def raise_refusal(answer: Checked | None) -> None:
    """Raise what the core's refusal says to raise. A refusal as `result` is
    the run's own result and raises nothing."""
    if answer is None or answer.refusal is None or answer.refusal["raise_as"] == "result":
        return
    fields = dict(answer.refusal)
    if fields.pop("raise_as") == "session":
        raise SessionError(SessionFailure(**fields))
    raise RunSettingError(**fields)


async def await_check(transport: "core_transport.CoreTransport", answered: Callable[[], Awaitable[object]],
                      accept: Callable[[], object] = lambda: None) -> Checked | None:
    """Wait with `answered` for the core's answer and raise what a refusal says
    to raise, then what `accept` raises where the refusal raised nothing. Such a
    caller, or a cancelled one, gets that back only once the core is gone."""
    try:
        await answered()
        raise_refusal(transport.answer)
        accept()
    except (asyncio.CancelledError, Exception):
        transport.cancel()  # changes nothing once the operation settled
        await _outlast_core(transport)
        raise
    return transport.answer


async def _outlast_core(transport: "core_transport.CoreTransport") -> None:
    """Wait until the operation settled and its core is let go, however often
    the caller is cancelled meanwhile; the cancellation is raised afterwards."""
    async def gone() -> None:
        await transport.result()
        await transport.let_go()

    waiting = asyncio.ensure_future(gone())
    cancelled = False
    while not waiting.done():
        try:
            await asyncio.shield(waiting)
        except asyncio.CancelledError:
            cancelled = True
    if cancelled:
        raise asyncio.CancelledError


def refusal_result(answer: Checked | None) -> RunError | None:
    """The error of a run the core refused as a failed result."""
    if answer is None or answer.refusal is None:
        return None
    fields = dict(answer.refusal)
    del fields["raise_as"]
    return RunError(**fields)


def check_frame_of(operation: "RunOperation") -> bytes | RunError:
    """The check frame, with the transport's boundary around reading the
    settings: nothing the application's code raises leaves it."""
    try:
        return operation.check_frame()
    except WireError as error:
        return error.run_error()
    except Exception as error:
        _LOG.error("Encoding the request failed: %s.", type(error).__name__)
        return RunError("core_error", _INTERNAL)


def check_now(core: locate.CoreLocation, run_id: str, frame: bytes, budget: object, since: float | None = None,
              unfit: Callable[[Hello], RunError | None] = lambda hello: None) -> Checked | RunError:
    """Check a request with a core of its own, within its deadline, counted from `since`."""
    try:
        seconds, by_deadline = _deadline(budget), True
    except WireError:
        seconds, by_deadline = core_transport.WATCHDOG_SECONDS, False  # the core decides whether this raises
    if by_deadline and since is not None:
        seconds -= time.monotonic() - since
    if seconds > core_transport.WATCHDOG_SECONDS:
        seconds, by_deadline = core_transport.WATCHDOG_SECONDS, False
    def question(hello: Hello):
        return unfit(hello) or (frame, CheckFrames(run_id))

    return ask_core(core, question, seconds, by_deadline)


def ask_core(core: locate.CoreLocation, question: Question, seconds: float,
             by_deadline: bool = False) -> "Checked | Reported | RunError":
    """Ask a core of its own one question, and end it. A core that is missing,
    silent or wrong is an answer too: no other core starts.

    The caller waits no longer than `seconds`, whatever the pipes or a kill do:
    the dialogue runs on a thread of its own.
    """
    ends = time.monotonic() + max(seconds, 0)
    path = locate._bundled_core() if core is locate._BundledCore.DEFAULT else core
    if not locate._runnable(path):
        return RunError("core_error", locate._cannot_run(path))
    dialogue = _Dialogue()
    thread = threading.Thread(target=dialogue.run, args=(path, question), name="agent-subprocess-check",
                              daemon=True)
    try:
        thread.start()  # inside the guard: an interrupt may arrive when the thread already runs
        if dialogue.answered.wait(max(ends - time.monotonic(), 0)):
            return dialogue.answer
    finally:
        if not dialogue.answered.is_set():  # out of time, or the caller was interrupted
            dialogue.abandon()
    return _interrupted("timeout") if by_deadline else RunError("core_error", _EXPIRED)


class _Dialogue:
    """One check with a core of its own, on a thread the caller can leave behind:
    neither starting the process nor its pipes hold the caller past the deadline.

    One thread at a time signals and reaps the core, so a kill never follows a
    reap that another thread made: the dialogue's, under `_lock` and without
    blocking there, until the caller abandons it, then the reaper's alone.
    """

    def __init__(self):
        self.answered = threading.Event()
        self.answer: Checked | Reported | RunError | None = None
        self._lock = threading.Lock()
        self._process: subprocess.Popen | None = None
        self._abandoned = False

    def run(self, path: os.PathLike, question: Question) -> None:
        """Start the core, ask it and end it."""
        try:
            process = _start(path)
        except Exception:  # the caller waits for an answer, whatever happened
            self.answer = RunError("core_error", locate._cannot_run(path))
            self.answered.set()
            return
        with self._lock:
            abandoned = self._abandoned
            if not abandoned:
                self._process = process
        if abandoned:  # no reaper knows of this core, so it is the dialogue's to end
            _close(process)
            _stop(process)
            return
        try:
            self.answer = _ask(process, question, lambda: self._exit_code(process))
        except BaseException as error:  # the caller waits for an answer, whatever happened
            cause = error.run_error() if isinstance(error, MissingCoreFeature) else None
            message = getattr(error, "message", handshake._HANDSHAKE_FAILED)
            self.answer = cause or RunError("core_error", message)
        self.answered.set()
        self._end(process)

    def _end(self, process: subprocess.Popen) -> None:
        """Close the pipes and, unless the reaper has the core, end it."""
        _close(process)
        with self._lock:
            if not self._abandoned and process.poll() is None:
                with contextlib.suppress(OSError):
                    process.kill()
        self._exit_code(process)

    def _exit_code(self, process: subprocess.Popen) -> int | None:
        """Wait for the core's exit; None once the core is the reaper's."""
        while True:
            with self._lock:
                if self._abandoned:
                    return None
                if (code := process.poll()) is not None:
                    return code
            time.sleep(core_process._CoreProcess.POLL[0])

    def abandon(self) -> None:
        """Kill and reap the core apart from the dialogue, which may stay blocked
        on an output that another process still holds. A core that does not exist
        yet is ended by the dialogue as soon as it does."""
        with self._lock:
            self._abandoned, process = True, self._process
        if process is not None:
            threading.Thread(target=_stop, args=(process,), name="agent-subprocess-check-reaper",
                             daemon=True).start()


def _start(path: os.PathLike) -> subprocess.Popen:
    options = {"start_new_session": True}
    if os.name == "nt":
        options = {"creationflags": spawn._windows_creation_flags(
            spawn._windows_has_console(), subprocess.CREATE_NEW_PROCESS_GROUP, subprocess.DETACHED_PROCESS)}
    return subprocess.Popen([str(path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            bufsize=0, **options)


def _lines(process: subprocess.Popen):
    """The core's frames until it closes its output."""
    reader = LineReader()
    while chunk := process.stdout.read(_CHUNK):
        yield from reader.feed(chunk)
    reader.finish()


def _ask(process: subprocess.Popen, question: Question,
         exit_code: Callable[[], int | None]) -> "Checked | Reported | RunError":
    lines = _lines(process)
    hello = next(lines, None)
    if hello is None:
        return RunError("core_error", handshake._HANDSHAKE_FAILED)
    asked = question(InboundFrames().accept(hello))
    if isinstance(asked, RunError):
        return asked
    frame, decoder = asked
    view = memoryview(frame)
    while view:
        view = view[process.stdin.write(view):]
    line = next(lines, None)
    if line is None:
        return RunError("core_error", "The core exited without a result.")
    answer = decoder.accept(line)
    process.stdin.close()
    if next(lines, None) is not None or exit_code() != 0:
        return RunError("core_error", "The core sent an unexpected or out-of-order frame.")
    return answer


def _stop(process: subprocess.Popen) -> None:
    """Kill a core that is still there and reap it. One that the OS would not
    kill is reaped when it exits by itself."""
    if process.poll() is None:
        with contextlib.suppress(OSError):
            process.kill()
    process.wait()


def _close(process: subprocess.Popen) -> None:
    for pipe in (process.stdin, process.stdout):
        with contextlib.suppress(OSError):
            pipe.close()
