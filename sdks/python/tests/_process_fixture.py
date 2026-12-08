"""Check process exit by acquiring a lock the fixture process held."""

import os
from pathlib import Path
from typing import BinaryIO


def lock_byte(stream: BinaryIO) -> None:
    """Acquire a nonblocking lock released when the owning process exits."""
    if os.name == "nt":
        import msvcrt

        msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl

        fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)


def lock_held(path: Path) -> bool:
    """True while another process holds the lock on `path`; a probe that wins lets go at once."""
    try:
        with path.open("r+b") as stream:
            try:
                lock_byte(stream)
            except OSError:
                return True
            if os.name == "nt":
                import msvcrt

                # Windows releases a lock left at close only eventually.
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
    except FileNotFoundError:
        return False
    return False
