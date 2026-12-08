import _winapi
import ctypes
import msvcrt
import os
import subprocess
from ctypes import wintypes

_EXTENDED_LIMIT_INFORMATION = 9
_KILL_ON_JOB_CLOSE = 0x2000
_PROCESS_TERMINATE = 0x0001
_PROCESS_DUP_HANDLE = 0x0040
_PROCESS_SET_QUOTA = 0x0100

# Consume only the start message: a start byte and the handle of the status pipe.
# The provider inherits the remaining stdin, but not that pipe: its exit code is
# its own, so a failed launch is reported there.
_BOOTSTRAP = """
import errno
import msvcrt
import os
import subprocess
import sys

msvcrt.setmode(sys.stdin.fileno(), os.O_BINARY)
start = b''
while len(start) < 9:
    chunk = os.read(sys.stdin.fileno(), 9 - len(start))
    if not chunk:
        sys.exit(1)
    start += chunk
if start[:1] != b'\\x01':
    sys.exit(1)
status = msvcrt.open_osfhandle(int.from_bytes(start[1:], 'little'), 0)
try:
    result = subprocess.run(
        sys.argv[1:], executable=sys.argv[1], stdin=sys.stdin, stdout=sys.stdout,
        stderr=sys.stderr, creationflags=subprocess.CREATE_NO_WINDOW,
    )
except OSError as error:
    os.write(status, str(error.errno or errno.EIO).encode())
    sys.exit(1)
os.write(status, b'0')
sys.exit(result.returncode)
"""


class _BasicLimitInformation(ctypes.Structure):
    _fields_ = [
        ("per_process_user_time_limit", ctypes.c_longlong),
        ("per_job_user_time_limit", ctypes.c_longlong),
        ("limit_flags", wintypes.DWORD),
        ("minimum_working_set_size", ctypes.c_size_t),
        ("maximum_working_set_size", ctypes.c_size_t),
        ("active_process_limit", wintypes.DWORD),
        ("affinity", ctypes.c_size_t),
        ("priority_class", wintypes.DWORD),
        ("scheduling_class", wintypes.DWORD),
    ]


class _ExtendedLimitInformation(ctypes.Structure):
    _fields_ = [
        ("basic_limits", _BasicLimitInformation),
        ("io_counters", ctypes.c_ulonglong * 6),
        ("process_memory_limit", ctypes.c_size_t),
        ("job_memory_limit", ctypes.c_size_t),
        ("peak_process_memory_used", ctypes.c_size_t),
        ("peak_job_memory_used", ctypes.c_size_t),
    ]


_kernel = ctypes.WinDLL("kernel32", use_last_error=True)
_create_job = _kernel.CreateJobObjectW
_create_job.argtypes = (ctypes.c_void_p, wintypes.LPCWSTR)
_create_job.restype = wintypes.HANDLE
_set_job_information = _kernel.SetInformationJobObject
_set_job_information.argtypes = (
    wintypes.HANDLE,
    ctypes.c_int,
    ctypes.c_void_p,
    wintypes.DWORD,
)
_set_job_information.restype = wintypes.BOOL
_open_process = _kernel.OpenProcess
_open_process.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
_open_process.restype = wintypes.HANDLE
_assign_process = _kernel.AssignProcessToJobObject
_assign_process.argtypes = (wintypes.HANDLE, wintypes.HANDLE)
_assign_process.restype = wintypes.BOOL
_close_handle = _kernel.CloseHandle
_close_handle.argtypes = (wintypes.HANDLE,)
_close_handle.restype = wintypes.BOOL


class WindowsJob:
    """Own a non-inheritable kill-on-close job containing the provider tree."""

    def __init__(self, bootstrap_pid: int):
        self._job = _create_job(None, None)
        if not self._job:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            limits = _ExtendedLimitInformation()
            limits.basic_limits.limit_flags = _KILL_ON_JOB_CLOSE
            if not _set_job_information(
                self._job,
                _EXTENDED_LIMIT_INFORMATION,
                ctypes.byref(limits),
                ctypes.sizeof(limits),
            ):
                raise ctypes.WinError(ctypes.get_last_error())
            process = _open_process(
                _PROCESS_SET_QUOTA | _PROCESS_TERMINATE, False, bootstrap_pid
            )
            if not process:
                raise ctypes.WinError(ctypes.get_last_error())
            try:
                if not _assign_process(self._job, process):
                    raise ctypes.WinError(ctypes.get_last_error())
            finally:
                _close_handle(process)
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        """Close the job and terminate all processes belonging to it."""
        if self._job:
            _close_handle(self._job)
            self._job = None


class LaunchStatus:
    """A pipe on which only the bootstrap reports whether the CLI launched.

    Neither end is inheritable: the write end is duplicated into the waiting
    bootstrap, so no other launch of the host can hold the pipe open.
    """

    def __init__(self) -> None:
        self._read, self._write = os.pipe()

    def hand_over(self, bootstrap_pid: int) -> bytes:
        """Move the write end into the bootstrap and return the start message."""
        process = _winapi.OpenProcess(_PROCESS_DUP_HANDLE, False, bootstrap_pid)
        try:
            handle = _winapi.DuplicateHandle(
                _winapi.GetCurrentProcess(),
                msvcrt.get_osfhandle(self._write),
                process,
                0,
                False,
                _winapi.DUPLICATE_SAME_ACCESS,
            )
        finally:
            _winapi.CloseHandle(process)
        self._close_writer()
        return b"\x01" + handle.to_bytes(8, "little")

    def ready(self) -> bool:
        """True when ``check`` will not block: a report arrived or none can."""
        try:
            available, _ = _winapi.PeekNamedPipe(msvcrt.get_osfhandle(self._read))
        except BrokenPipeError:
            return True
        return available > 0

    def check(self) -> None:
        """Raise the OSError of a failed launch. Call once ``ready``."""
        errno = int(os.read(self._read, 16) or 0)
        if errno:
            raise OSError(errno, "The CLI could not be launched.")

    def _close_writer(self) -> None:
        if self._write is not None:
            os.close(self._write)
            self._write = None

    def close(self) -> None:
        self._close_writer()
        os.close(self._read)


def bootstrap_args(interpreter: str, command: list[str]) -> tuple[list[str], int]:
    """Build a console-free isolated Python launcher for the job."""
    return (
        [interpreter, "-I", "-S", "-c", _BOOTSTRAP, *command],
        subprocess.CREATE_NO_WINDOW,
    )
