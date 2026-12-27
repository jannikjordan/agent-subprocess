"""The answer to a run's check, as `client.start` and `Session` show it.

`client.start` asks through the run's own transport. A `Session` built directly
has no chance to await, so it asks a core of its own first, in one short
synchronous call: hello, one `check` frame, one answer, end of input.
"""

import contextlib
import os
import subprocess
import threading

from . import _core
from ._core_check import Checked, CheckFrames
from ._core_decide import _EXPIRED, _interrupted
from ._models import RunError, RunSettingError
from ._session_events import SessionError, SessionFailure
from ._wire import InboundFrames, LineReader, MissingCoreFeature, WireError, _deadline

_CHUNK = 64 * 1024


def raise_refusal(answer: Checked | None) -> None:
    """Raise what the core's refusal says to raise. A refusal as `result` is
    the run's own result and raises nothing."""
    if answer is None or answer.refusal is None or answer.refusal["raise_as"] == "result":
        return
    fields = dict(answer.refusal)
    if fields.pop("raise_as") == "session":
        raise SessionError(SessionFailure(**fields))
    raise RunSettingError(**fields)


def refusal_result(answer: Checked | None) -> RunError | None:
    """The error of a run the core refused as a failed result."""
    if answer is None or answer.refusal is None:
        return None
    fields = dict(answer.refusal)
    del fields["raise_as"]
    return RunError(**fields)


def check_now(core: _core.CoreLocation, run_id: str, frame: bytes, budget: object) -> Checked | RunError:
    """Ask a core of its own, and end it. A core that is missing, silent or
    wrong is an answer too: the run fails with it and no other core starts."""
    try:
        seconds, by_deadline = _deadline(budget), True
    except WireError:
        seconds, by_deadline = _core.WATCHDOG_SECONDS, False  # the core decides whether this raises
    if seconds > _core.WATCHDOG_SECONDS:
        seconds, by_deadline = _core.WATCHDOG_SECONDS, False
    path = _core._bundled_core() if core is _core._BundledCore.DEFAULT else core
    if not _core._runnable(path):
        return RunError("core_error", _core._cannot_run(path))
    try:
        process = _start(path)
    except (OSError, NotImplementedError):
        return RunError("core_error", _core._cannot_run(path))
    expired = threading.Event()

    def expire() -> None:
        expired.set()
        process.kill()

    timer = threading.Timer(seconds, expire)
    timer.daemon = True
    timer.start()
    try:
        answer = _ask(process, run_id, frame)
    except (OSError, ValueError, WireError) as error:
        cause = error.run_error() if isinstance(error, MissingCoreFeature) else None
        answer = cause or RunError("core_error", getattr(error, "message", _core._HANDSHAKE_FAILED))
    finally:
        timer.cancel()
        _end(process)
    if expired.is_set():
        return _interrupted("timeout") if by_deadline else RunError("core_error", _EXPIRED)
    return answer


def _start(path: os.PathLike) -> subprocess.Popen:
    options = {"start_new_session": True}
    if os.name == "nt":
        options = {"creationflags": _core._windows_creation_flags(
            _core._windows_has_console(), subprocess.CREATE_NEW_PROCESS_GROUP, subprocess.DETACHED_PROCESS)}
    return subprocess.Popen([str(path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            bufsize=0, **options)


def _lines(process: subprocess.Popen):
    """The core's frames until it closes its output."""
    reader = LineReader()
    while chunk := process.stdout.read(_CHUNK):
        yield from reader.feed(chunk)
    reader.finish()


def _ask(process: subprocess.Popen, run_id: str, frame: bytes) -> Checked | RunError:
    lines = _lines(process)
    hello = next(lines, None)
    if hello is None:
        return RunError("core_error", _core._HANDSHAKE_FAILED)
    InboundFrames().accept(hello)
    view = memoryview(frame)
    while view:
        view = view[process.stdin.write(view):]
    decoder = CheckFrames(run_id)
    line = next(lines, None)
    if line is None:
        return RunError("core_error", "The core exited without a result.")
    answer = decoder.accept(line)
    process.stdin.close()
    if next(lines, None) is not None or process.wait() != 0:
        return RunError("core_error", "The core sent an unexpected or out-of-order frame.")
    return answer


def _end(process: subprocess.Popen) -> None:
    """Close the pipes and reap; a core that will not die is reaped by a thread."""
    for pipe in (process.stdin, process.stdout):
        with contextlib.suppress(OSError):
            pipe.close()
    if process.poll() is None:
        process.kill()
        threading.Thread(target=process.wait, name="agent-subprocess-reap", daemon=True).start()
