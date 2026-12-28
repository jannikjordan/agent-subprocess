"""Start and end a process with everything it leaves behind: a POSIX group or a Windows job."""

import ctypes
import errno
import os
import select
import signal
import subprocess
import sys
import time
from contextlib import suppress

# Windows process creation flag: start suspended until the job holds it.
CREATE_SUSPENDED = 0x4
# How long ending a process, or its group, may take.
END_SECONDS = 5


def reap(process: subprocess.Popen) -> None:
    """Wait a bounded time for a killed process, killing it directly if it lingers.

    Raises `subprocess.TimeoutExpired` when even that does not end it.
    """
    try:
        process.wait(timeout=END_SECONDS)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=END_SECONDS)


def await_exit(process: subprocess.Popen, timeout: float) -> bool:
    """Whether `process` ended within `timeout`; POSIX leaves it unreaped, keeping its group number."""
    if os.name == "nt":
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return False
        return True
    # macOS has `os.waitid` only from Python 3.13.
    if sys.platform == "darwin":
        event = select.kevent(process.pid, select.KQ_FILTER_PROC, select.KQ_EV_ADD, select.KQ_NOTE_EXIT)
        queue = select.kqueue()
        try:
            events = queue.control([event], 1, timeout)
            # A registration that failed comes back as an event too.
            if events and events[0].flags & select.KQ_EV_ERROR and events[0].data != errno.ESRCH:
                raise OSError(events[0].data, f"cannot watch process {process.pid}")
            return bool(events)
        except ProcessLookupError:  # It had ended already.
            return True
        finally:
            queue.close()
    deadline = time.monotonic() + timeout
    while os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.01)
    return True


def group_kill(process: subprocess.Popen) -> None:
    """Kill the POSIX process group `process` leads; a process that left the group is not covered.

    Call it before `process` is reaped, or the number may name another group.
    macOS answers EPERM for a group of only ended, unreaped processes. After it,
    the group counts as killed only without a living member, else `OSError` names them.
    """
    deadline = time.monotonic() + END_SECONDS
    try:
        os.killpg(process.pid, signal.SIGKILL)
        return
    except ProcessLookupError:
        return
    except PermissionError as error:
        if sys.platform != "darwin":
            raise
        refusal = error
    while living := living_members(process.pid, deadline - time.monotonic()):
        with suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGKILL)
        time.sleep(0.02)
        if time.monotonic() > deadline - 0.1:
            message = f"cannot end process group {process.pid}: {', '.join(living)}"
            raise PermissionError(refusal.errno, message) from refusal


def living_members(group: int, timeout: float) -> list[str]:
    """The processes of `group` that have not ended, as "pid command"."""
    listing = subprocess.run(
        ["/bin/ps", "-A", "-o", "pid=,pgid=,stat=,comm="],
        capture_output=True, text=True, errors="replace", check=True, timeout=timeout,
    ).stdout  # fmt: skip
    living = []
    for line in listing.splitlines():
        try:
            pid, pgid, state, *name = line.split(maxsplit=3)
            member = int(pgid) == group and not state.startswith("Z")
        except ValueError:
            raise OSError(f"cannot read the ps line {line!r}") from None
        if member:
            living.append(" ".join([pid, *name]))
    return living


def windows_job(process: subprocess.Popen):
    """Put a suspended Windows process into a new job object, then resume it.

    The process starts suspended so no descendant can escape the job. Returns
    the function that kills everything in the job and closes it. On any
    failure the process is killed and reaped, the job closed and `OSError`
    raised.
    """
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.restype = ctypes.c_void_p
    kernel32.AssignProcessToJobObject.argtypes = (ctypes.c_void_p, ctypes.c_void_p)
    kernel32.TerminateJobObject.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    kernel32.CloseHandle.argtypes = (ctypes.c_void_p,)
    ntdll = ctypes.WinDLL("ntdll")
    ntdll.NtResumeProcess.argtypes = (ctypes.c_void_p,)
    ntdll.NtResumeProcess.restype = ctypes.c_long

    def fail(action: str, code: int):
        process.kill()
        reap(process)
        raise OSError(code, f"cannot {action}")

    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        fail("create a job object", ctypes.get_last_error())
    if not kernel32.AssignProcessToJobObject(job, int(process._handle)):
        error = ctypes.get_last_error()
        kernel32.CloseHandle(job)
        fail("put the core into a job object", error)
    if status := ntdll.NtResumeProcess(int(process._handle)):
        kernel32.TerminateJobObject(job, 1)
        kernel32.CloseHandle(job)
        fail("resume the core", status)

    def kill() -> None:
        error = None if kernel32.TerminateJobObject(job, 1) else ctypes.get_last_error()
        kernel32.CloseHandle(job)
        if error is not None:  # Descendants may live on: the caller must hear of it.
            fail("terminate the job object", error)

    return kill
