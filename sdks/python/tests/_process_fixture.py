"""Process fixtures: lock probes, handles held by identity, and cleanup.

`lock_held` checks a fixture process's exit through a lock it held.
`ProcessHandle` holds a process by identity rather than by PID, and
`end_all` ends what a test left behind, reporting every failure.
"""

import errno
import os
import select
import signal
import subprocess
import sys
import time
import unittest
from contextlib import contextmanager
from pathlib import Path
from typing import BinaryIO

from _repository import RUNNER

# How long a process may take to exit once the test let it go or killed it.
RELEASE_BOUND = RUNNER["close_bound_seconds"]


def lock_byte(stream: BinaryIO) -> None:
    """Acquire a nonblocking lock released when the owning process exits."""
    if os.name == "nt":
        import msvcrt

        msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl

        fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)


def unlock_byte(stream: BinaryIO) -> None:
    """Release explicitly so Windows need not wait for handle cleanup at close."""
    stream.seek(0)
    if os.name == "nt":
        import msvcrt

        msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
    else:
        import fcntl

        fcntl.flock(stream, fcntl.LOCK_UN)


@contextmanager
def locked_byte(stream: BinaryIO, bound: float = RELEASE_BOUND):
    """Hold the cross-process lock, with bounded acquisition and explicit release."""
    deadline = time.monotonic() + bound
    while True:
        stream.seek(0)
        try:
            lock_byte(stream)
            break
        except OSError as error:
            if error.errno not in (errno.EACCES, errno.EAGAIN):
                raise
            if time.monotonic() >= deadline:
                raise TimeoutError("The fixture lock remained busy.") from None
            time.sleep(0.001)
    try:
        yield stream
    finally:
        unlock_byte(stream)


def lock_held(path: Path) -> bool:
    """True while another process holds the lock on `path`; a probe that wins lets go at once."""
    try:
        with path.open("r+b") as stream:
            try:
                lock_byte(stream)
            except OSError:
                return True
            unlock_byte(stream)
    except FileNotFoundError:
        return False
    return False


class ProcessHandle:
    """One process, held by identity rather than by PID.

    `exited` reports an observed exit; a wait the OS refuses raises
    `OSError`. `kill` signals only through the identity the handle holds (a
    pidfd on Linux, the process handle on Windows). macOS offers no signal by
    identity, so there `kill` leaves the process alone: the test ends it
    through the host it owns, whose death the core answers by exiting.
    """

    def __init__(self, pid: int):
        self.pid = pid
        self._exited = False
        if sys.platform == "win32":
            import ctypes
            from ctypes import wintypes

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
            kernel32.OpenProcess.restype = wintypes.HANDLE
            kernel32.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
            kernel32.WaitForSingleObject.restype = wintypes.DWORD
            kernel32.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
            kernel32.TerminateProcess.restype = wintypes.BOOL
            kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
            kernel32.CloseHandle.restype = wintypes.BOOL
            self._kernel32, self._ctypes = kernel32, ctypes
            synchronize_and_terminate = 0x00100000 | 0x0001
            self._handle = kernel32.OpenProcess(synchronize_and_terminate, False, pid)
            if not self._handle:
                raise ctypes.WinError(ctypes.get_last_error())
        elif hasattr(os, "pidfd_open"):
            self._pidfd = os.pidfd_open(pid)
        elif hasattr(select, "kqueue"):
            self._queue = select.kqueue()
            watch = select.kevent(
                pid,
                filter=select.KQ_FILTER_PROC,
                flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                fflags=select.KQ_NOTE_EXIT,
            )
            self._queue.control([watch], 0, 0)
        else:
            raise unittest.SkipTest("this host offers no process handles")

    def exited(self) -> bool:
        if self._exited:
            return True
        if sys.platform == "win32":
            wait_object_0, wait_timeout = 0, 0x102
            state = self._kernel32.WaitForSingleObject(self._handle, 0)
            if state not in (wait_object_0, wait_timeout):
                raise OSError(f"waiting for process {self.pid} failed ({state:#x})")
            self._exited = state == wait_object_0
        elif hasattr(self, "_pidfd"):
            self._exited = bool(select.select([self._pidfd], [], [], 0)[0])
        else:
            self._exited = bool(self._queue.control(None, 1, 0))
        return self._exited

    def kill(self) -> None:
        """End the process through the held identity; a refusal raises unless it already exited."""
        if self.exited():
            return
        if sys.platform == "win32":
            if not self._kernel32.TerminateProcess(self._handle, 1) and not self.exited():
                raise self._ctypes.WinError(self._ctypes.get_last_error())
        elif hasattr(self, "_pidfd"):
            signal.pidfd_send_signal(self._pidfd, signal.SIGKILL)

    def close(self) -> None:
        """Release the held identity; a failed close raises."""
        if sys.platform == "win32":
            if not self._kernel32.CloseHandle(self._handle):
                raise self._ctypes.WinError(self._ctypes.get_last_error())
        elif hasattr(self, "_pidfd"):
            os.close(self._pidfd)
        else:
            self._queue.close()


def eventually(condition, bound: float) -> bool:
    give_up = time.monotonic() + bound
    while not condition():
        if time.monotonic() > give_up:
            return False
        time.sleep(0.05)
    return True


def end_all(host, handles: dict[str, ProcessHandle]) -> bool:
    """End what a test left, safest owner first; True if all ended on their own.

    The host is the test's own child, so killing it is safe; the core
    answers its death by stopping the provider tree and exiting. Only a
    process still running after that bound is killed, through its handle,
    and its exit confirmed before the handle is closed. Every step runs
    even when an earlier one fails, the host's included, and the failures
    (refused kills, failed waits and closes, processes that outlive their
    kill) are raised together once all handles were processed.
    """
    failures: list[Exception] = []

    def attempt(step, *args):
        try:
            return step(*args)
        except (OSError, subprocess.TimeoutExpired) as error:
            failures.append(error)
            return None

    attempt(host.kill)
    attempt(host.wait, RELEASE_BOUND)
    ended = attempt(eventually, lambda: all(handle.exited() for handle in handles.values()), RELEASE_BOUND)
    for name, handle in handles.items():
        attempt(handle.kill)
        if attempt(eventually, handle.exited, RELEASE_BOUND) is False:
            failures.append(RuntimeError(f"{name} (PID {handle.pid}) still runs after its kill"))
        attempt(handle.close)
    if failures:
        raise ExceptionGroup("ending the fixture's processes failed", failures)
    return bool(ended)
