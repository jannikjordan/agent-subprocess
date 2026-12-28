"""Start and end a process with everything it leaves behind: a POSIX group or a Windows job."""

import ctypes
import os
import signal
import subprocess
import sys
import time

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


def group_kill(process: subprocess.Popen) -> None:
    """Kill the POSIX process group `process` leads.

    macOS answers EPERM for a group that holds only ended processes nobody has
    reaped yet. That counts as killed once no living member is left. Raises
    `PermissionError`, naming the members, when living ones stay past the deadline.
    """
    deadline = time.monotonic() + END_SECONDS
    while True:
        try:
            os.killpg(process.pid, signal.SIGKILL)
            return
        except ProcessLookupError:
            return
        except PermissionError as error:
            if sys.platform != "darwin":
                raise
            living = living_members(process.pid)
            if not living:
                return
            if time.monotonic() >= deadline:
                message = f"cannot end process group {process.pid}: {', '.join(living)}"
                raise PermissionError(error.errno, message) from error
        time.sleep(0.02)


def living_members(group: int) -> list[str]:
    """The processes of `group` that have not ended, as "pid command"."""
    listing = subprocess.run(
        ["/bin/ps", "-A", "-o", "pid=,pgid=,stat=,comm="],
        capture_output=True, text=True, errors="replace", check=True, timeout=END_SECONDS,
    ).stdout  # fmt: skip
    rows = (line.split(maxsplit=3) for line in listing.splitlines())
    return [f"{pid} {name}" for pid, pgid, state, name in rows if int(pgid) == group and not state.startswith("Z")]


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
