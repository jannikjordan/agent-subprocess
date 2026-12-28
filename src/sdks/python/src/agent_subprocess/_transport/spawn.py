"""The start of the core with its three pipes."""

import logging
import os
import subprocess
from collections.abc import Callable
from pathlib import Path

if os.name == "nt":
    from asyncio import windows_utils


# A terminal Ctrl-C reaches only the host, whose cancellation closes the run.
_NEW_GROUP = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    if os.name == "nt"
    else {"start_new_session": True}
)


_LOG = logging.getLogger("agent_subprocess")


def _windows_has_console() -> bool:
    """Check attachment to the caller's Windows console."""
    import ctypes

    pid = ctypes.c_uint32()
    return ctypes.windll.kernel32.GetConsoleProcessList(ctypes.byref(pid), 1) != 0


def _windows_creation_flags(has_console: bool, new_group: int, detached: int) -> int:
    """Inherit an existing console or start the core without a console."""
    return new_group if has_console else new_group | detached


def _spawn_core(core: Path, *, inherit_terminal: bool = False) -> tuple[subprocess.Popen, tuple]:
    """Start the core with three pipes; return it and the SDK's pipe ends."""
    if os.name == "nt":
        flags = _windows_creation_flags(
            _windows_has_console(), subprocess.CREATE_NEW_PROCESS_GROUP, subprocess.DETACHED_PROCESS,
        )
        return _spawn_overlapped([str(core)], bufsize=0, creationflags=flags)
    group = _NEW_GROUP
    if inherit_terminal:
        # Keep the caller's session and terminal. A separate process group
        # keeps core shutdown signals scoped to the core.
        group = {"process_group": 0}
    popen = subprocess.Popen(
        [str(core)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        **group,
    )
    return popen, (popen.stdin, popen.stdout, popen.stderr)


def _spawn_overlapped(argv: list[str], **options) -> tuple[subprocess.Popen, tuple]:
    """Windows: start `argv` with overlapped parent ends, as the proactor needs.

    Every handle is owned from its creation, so a pipe or launch that fails
    part way closes all that were made before it.
    """
    import msvcrt
    import _winapi

    owned: list[int] = []  # raw handles to close on failure
    parents = []
    child_fds: list[int] = []
    try:
        for fd in (0, 1, 2):
            # The SDK writes stdin and reads stdout and stderr.
            pair = windows_utils.pipe(overlapped=(False, True) if fd == 0 else (True, False), duplex=fd == 0)
            owned.extend(pair)
            child, parent = pair if fd == 0 else pair[::-1]
            child_fds.append(msvcrt.open_osfhandle(child, os.O_RDONLY if fd == 0 else 0))
            owned.remove(child)  # the descriptor owns it now
            parents.append(windows_utils.PipeHandle(parent))
            owned.remove(parent)  # the wrapper owns it now
        pipes = tuple(parents)
        popen = subprocess.Popen(argv, stdin=child_fds[0], stdout=child_fds[1], stderr=child_fds[2], **options)
    except BaseException:
        for parent in parents:
            _close_resource(parent.close)
        for handle in owned:
            _close_resource(_winapi.CloseHandle, handle)
        raise
    finally:
        for descriptor in child_fds:
            # A close error must not discard a successfully created child.
            _close_resource(os.close, descriptor)
    return popen, pipes


def _close_resource(close: Callable, *args) -> None:
    """Give each resource its own close attempt during cleanup."""
    try:
        close(*args)
    except Exception as error:
        _LOG.debug("A core handle close failed: %s.", type(error).__name__)


def _pipe_closed(pipe) -> bool:
    return pipe.handle is None if os.name == "nt" else pipe.closed
