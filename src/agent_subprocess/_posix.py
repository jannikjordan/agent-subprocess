"""POSIX process-group queries that never reap and never signal.

The process tree keeps its group leader unreaped until cleanup ends, so the
leader's PID, and with it the group ID, cannot be reused meanwhile. These
helpers observe the leader's exit with ``waitid(WNOWAIT)`` and list the
group's members from the process table, as the Rust core does.
"""

from __future__ import annotations

import ctypes
import os
import sys

_WAIT_FLAGS = os.WEXITED | os.WNOHANG | os.WNOWAIT if os.name != "nt" else 0


def _exit_code(code: int, status: int) -> int:
    # Same convention as subprocess: a negative code names the ending signal.
    return status if code == os.CLD_EXITED else -status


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
        exited zombie cannot add a member and does not count.
        """
        found = set()
        try:
            names = os.listdir("/proc")
        except OSError:
            return None
        for name in names:
            if not name.isdigit():
                continue
            try:
                with open(f"/proc/{name}/stat", "rb") as file:
                    stat = file.read()
            except (FileNotFoundError, ProcessLookupError):
                continue  # The process left during the scan.
            except PermissionError:
                # hidepid or a non-dumpable process: getpgid needs no /proc access.
                try:
                    if os.getpgid(int(name)) == pgid:
                        found.add(int(name))
                except ProcessLookupError:
                    pass
                continue
            except OSError:
                return None
            # The command name may contain any byte, so read after its last ")".
            fields = stat[stat.rfind(b")") + 1 :].split()
            if len(fields) < 18 or int(fields[2]) != pgid:
                continue
            exited = fields[0] in (b"Z", b"X", b"x") and int(fields[17]) <= 1
            if not exited:
                found.add(int(name))
        return found
