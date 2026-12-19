"""Launch Windows test workers without access to the runner's console."""

import subprocess
import sys


_DETACH = """
import ctypes

kernel = ctypes.WinDLL("kernel32", use_last_error=True)
if not kernel.FreeConsole():
    raise ctypes.WinError(ctypes.get_last_error())
pid = ctypes.c_uint32()
assert not kernel.GetConsoleProcessList(ctypes.byref(pid), 1), "worker still has a console"
kernel.GetConsoleWindow.restype = ctypes.c_void_p
assert not kernel.GetConsoleWindow(), "worker still has a console window"
"""


def run_consoleless_worker(script: str, *args: str, timeout: float = 20) -> subprocess.CompletedProcess[bytes]:
    """Run a detached worker with only redirected standard handles."""
    return subprocess.run(
        [sys.executable, "-c", _DETACH + "\n" + script, *args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        close_fds=True,
        creationflags=subprocess.DETACHED_PROCESS,
        timeout=timeout,
    )
