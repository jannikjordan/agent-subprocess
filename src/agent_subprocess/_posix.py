"""POSIX process-group queries that never reap and never signal.

The process tree keeps its group leader unreaped until cleanup ends, so the
leader's PID, and with it the group ID, cannot be reused meanwhile. These
helpers observe the leader's exit with ``waitid(WNOWAIT)`` and list the
group's members from the process table, as the Rust core does. Only macOS
and Linux can list members; elsewhere the answer is always unknown.
"""

from __future__ import annotations

import ctypes
import functools
import os
import sys

_WAIT_FLAGS = os.WEXITED | os.WNOHANG | os.WNOWAIT


def _exit_code(code: int, status: int) -> int:
    # Same convention as subprocess: a negative code names the ending signal.
    # macOS waitid reports the full exit() argument; waitpid and Linux keep
    # only its low byte.
    return status & 0xFF if code == os.CLD_EXITED else -status


@functools.cache
def processes_visible() -> bool:
    """True once this process has shown it can list the members of its own group.

    A scan of another PID namespace's process table would find no member of
    any group and so confirm every group as gone.
    """
    own = os.getpid()
    if sys.platform == "linux" and not _own_proc_namespace(own):
        return False
    found = members(os.getpgrp())
    return found is not None and own in found


def _own_proc_namespace(own: int) -> bool:
    """True when ``/proc`` belongs to this process's PID namespace."""
    try:
        if os.readlink("/proc/self") != str(own):
            return False
        with open("/proc/self/status", encoding="utf-8", errors="replace") as file:
            status = file.read()
    except OSError:
        return False
    return status_in_own_namespace(status, own)


def status_in_own_namespace(status: str, own: int) -> bool:
    """True unless the ``NStgid`` line of a status file names another namespace.

    Its first entry is the PID in the namespace that mounted this procfs,
    followed by one entry per nested namespace (proc_pid_status(5), Linux
    4.1 and later); older kernels have no such line.
    """
    for line in status.splitlines():
        if line.startswith("NStgid:"):
            return line.split()[1:] == [str(own)]
    return True


def parse_stat(stat: bytes) -> tuple[int, bool] | None:
    """Return the group and whether the process has fully exited, from a stat line.

    The command name may contain any byte, so the fields are read after its
    last ``)``. A zombie with a live thread has not fully exited.
    """
    fields = stat[stat.rfind(b")") + 1 :].split()
    try:
        state, group, threads = fields[0], int(fields[2]), int(fields[17])
    except (IndexError, ValueError):
        return None
    return group, state in (b"Z", b"X", b"x") and threads <= 1


if sys.platform == "darwin":
    _libc = ctypes.CDLL(None, use_errno=True)
    _PROC_PGRP_ONLY = 2  # libproc.h: list the processes of one group

    class _SigInfo(ctypes.Structure):
        # sys/signal.h; os.waitid is missing on macOS before Python 3.13.
        _fields_ = [
            ("si_signo", ctypes.c_int),
            ("si_errno", ctypes.c_int),
            ("si_code", ctypes.c_int),
            ("si_pid", ctypes.c_int),
            ("si_uid", ctypes.c_uint),
            ("si_status", ctypes.c_int),
            ("si_addr", ctypes.c_void_p),
            ("si_value", ctypes.c_void_p),
            ("si_band", ctypes.c_long),
            ("pad", ctypes.c_ulong * 7),
        ]

    def exit_code(pid: int) -> int | None:
        """Return the exit code of child ``pid`` once it exited, without reaping it."""
        info = _SigInfo()
        if _libc.waitid(os.P_PID, pid, ctypes.byref(info), _WAIT_FLAGS) != 0:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
        if info.si_pid != pid:
            return None
        return _exit_code(info.si_code, info.si_status)

    def members(pgid: int) -> set[int] | None:
        """Return every process of group ``pgid``, zombies included, or None if unknown.

        A dying member may still finish a fork, so zombies count here.
        """
        capacity = 64
        while True:
            pids = (ctypes.c_int * capacity)()
            filled = _libc.proc_listpids(
                _PROC_PGRP_ONLY, pgid, pids, ctypes.sizeof(pids)
            )
            # libproc answers 0 both for an error and for no process.
            if filled <= 0:
                return None
            count = filled // ctypes.sizeof(ctypes.c_int)
            if count < capacity:
                return set(pids[:count])
            capacity *= 2  # The answer may be cut short; ask again with more room.

else:

    def exit_code(pid: int) -> int | None:
        """Return the exit code of child ``pid`` once it exited, without reaping it."""
        found = os.waitid(os.P_PID, pid, _WAIT_FLAGS)
        if found is None:
            return None
        return _exit_code(found.si_code, found.si_status)

    def members(pgid: int) -> set[int] | None:
        """Return the live processes of group ``pgid``, or None if unknown.

        Linux delivers a group signal atomically with respect to fork, so an
        exited zombie cannot add a member and does not count. Any process
        table that cannot be read completely is unknown.
        """
        if sys.platform != "linux":
            return None
        found = set()
        try:
            names = os.listdir("/proc")
            for name in names:
                if name.isdigit() and _linux_member(int(name), pgid):
                    found.add(int(name))
        except (OSError, ValueError):
            return None
        return found

    def _linux_member(pid: int, pgid: int) -> bool:
        """True when ``pid`` is a member of ``pgid`` that may still run."""
        try:
            with open(f"/proc/{pid}/stat", "rb") as file:
                stat = file.read()
        except (FileNotFoundError, ProcessLookupError):
            return False  # The process left during the scan.
        except PermissionError:
            # hidepid or a non-dumpable process: getpgid needs no /proc access.
            try:
                return os.getpgid(pid) == pgid
            except ProcessLookupError:
                return False
        parsed = parse_stat(stat)
        if parsed is None:
            raise ValueError("unreadable process status")
        group, exited = parsed
        return group == pgid and not exited
