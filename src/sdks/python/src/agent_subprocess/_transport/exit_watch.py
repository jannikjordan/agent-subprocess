"""A wait for a POSIX child's exit."""

import os
import select


class _ExitWatch:
    """Waits for a POSIX child's exit, with a timeout, without reaping it.

    A pidfd on Linux, a kqueue exit filter on macOS (whose Python lacks
    `waitid` before 3.13). A child that already exited cannot be watched
    (`ESRCH`) and counts as exited. `open` returns None where no watch can
    be set up, and `wait` raises `OSError` when the watch fails: the owner
    then polls instead.
    """

    @classmethod
    def open(cls, pid: int) -> "_ExitWatch | None":
        try:
            if hasattr(os, "pidfd_open"):
                try:
                    return cls(pidfd=os.pidfd_open(pid))
                except ProcessLookupError:
                    return cls(exited=True)
            if hasattr(select, "kqueue"):
                queue = select.kqueue()
                watch = select.kevent(
                    pid,
                    filter=select.KQ_FILTER_PROC,
                    flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                    fflags=select.KQ_NOTE_EXIT,
                )
                try:
                    queue.control([watch], 0, 0)
                except ProcessLookupError:
                    queue.close()
                    return cls(exited=True)
                except BaseException:
                    queue.close()
                    raise
                return cls(queue=queue)
        except OSError:
            pass  # no pidfds or no descriptor to spare
        return None

    def __init__(self, pidfd: int | None = None, queue=None, exited: bool = False):
        self._exited = exited
        self._pidfd = pidfd
        self._queue = queue
        self._poll = None
        if pidfd is not None:
            # `poll`, as `select` rejects descriptors past FD_SETSIZE.
            self._poll = select.poll()
            self._poll.register(pidfd, select.POLLIN)

    def wait(self, timeout: float) -> bool:
        """True once the child exited; False after `timeout` seconds."""
        if not self._exited:
            if self._poll is not None:
                events = self._poll.poll(timeout * 1000)
                failed = any(flags & (select.POLLERR | select.POLLNVAL) for _, flags in events)
            elif self._queue is not None:
                events = self._queue.control(None, 1, timeout)
                failed = any(event.flags & select.KQ_EV_ERROR for event in events)
            else:
                return False
            if failed:
                raise OSError("the exit watch failed")  # not an exit: the owner polls instead
            self._exited = bool(events)
        return self._exited

    def close(self) -> None:
        if self._pidfd is not None:
            os.close(self._pidfd)
            self._pidfd = self._poll = None
        if self._queue is not None:
            self._queue.close()
            self._queue = None
