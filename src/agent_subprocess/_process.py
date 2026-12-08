from __future__ import annotations

import asyncio
import os
import signal
import subprocess
import sys
import threading
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from typing import IO, TYPE_CHECKING, TypeVar

from . import _posix
from ._providers import Failure, child_environment

if TYPE_CHECKING:
    from ._windows import WindowsJob

_T = TypeVar("_T")
_MAX_RECORD = 1_048_576
_STDERR_SAMPLE = 65_536
# Time a process tree gets between the polite and the forced stop.
_GRACE = 0.25
# Exit and membership checks poll; after the backoff they poll less often.
_POLL = 0.01
_SLOW_POLL = 0.1
_BACKOFF_AFTER = 2.0


async def _poll(check: Callable[[], bool], limit: float | None = None) -> bool:
    """Call ``check`` every few milliseconds until it holds or ``limit`` seconds pass."""
    loop = asyncio.get_running_loop()
    started = loop.time()
    while not check():
        elapsed = loop.time() - started
        if limit is not None and elapsed >= limit:
            return False
        await asyncio.sleep(_POLL if elapsed < _BACKOFF_AFTER else _SLOW_POLL)
    return True


class _PosixTree:
    """Own a provider process group until it has left the system.

    The leader is observed with ``waitid(WNOWAIT)`` and reaped only in
    ``release``, so its PID, and with it the group ID, cannot be reused while
    the group is signalled. Whether members remain is read from the process
    table rather than from ``killpg``: macOS answers EPERM for a group whose
    only member is a zombie.
    """

    def __init__(self, popen: subprocess.Popen[bytes]) -> None:
        self._popen = popen
        self.pid = popen.pid
        self._code: int | None = None
        self._reaped = False
        self._transports: list[asyncio.BaseTransport] = []

    @classmethod
    async def open(cls, command: list[str], cwd: Path) -> _PosixTree:
        """Start ``command`` as the leader of a new process group."""
        popen = subprocess.Popen(
            command,
            cwd=cwd,
            env=child_environment(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
            start_new_session=True,
        )
        tree = cls(popen)
        try:
            await tree._connect()
        except BaseException:
            await tree.release()
            raise
        return tree

    async def _connect(self) -> None:
        loop = asyncio.get_running_loop()
        self.stdout = await self._reader(self._popen.stdout)
        self.stderr = await self._reader(self._popen.stderr)
        transport, protocol = await loop.connect_write_pipe(
            lambda: asyncio.StreamReaderProtocol(asyncio.StreamReader()),
            self._popen.stdin,
        )
        self._transports.append(transport)
        self.stdin = asyncio.StreamWriter(transport, protocol, None, loop)

    async def _reader(self, pipe: IO[bytes] | None) -> asyncio.StreamReader:
        reader = asyncio.StreamReader(limit=_MAX_RECORD)
        transport, _ = await asyncio.get_running_loop().connect_read_pipe(
            lambda: asyncio.StreamReaderProtocol(reader), pipe
        )
        self._transports.append(transport)
        return reader

    def start(self, prompt: bytes) -> bytes:
        """Return the input to send first. A process group needs no handshake."""
        return prompt

    def exit_code(self) -> int | None:
        """Return the leader's exit code once it has exited, without reaping it."""
        if self._code is None:
            try:
                self._code = _posix.exit_code(self.pid)
            except ChildProcessError:
                # Another reaper took the leader (for example with SIGCHLD set
                # to SIG_IGN), so the group ID is no longer pinned. Report it
                # as asyncio reports an unknown child. Popen must not wait on
                # the PID either, since it may name another process by now.
                self._reaped = True
                self._code = self._popen.returncode = 255
        return self._code

    async def wait(self) -> int:
        """Wait for the leader's exit code without reaping it."""
        await _poll(lambda: self.exit_code() is not None)
        assert self._code is not None
        return self._code

    def gone(self) -> bool:
        """True when the leader has exited and the group lists no other member."""
        if self.exit_code() is None:
            return False
        if self._reaped:
            return True
        found = _posix.members(self.pid)
        return found is not None and found <= {self.pid}

    async def settle(self, limit: float) -> bool:
        """Wait at most ``limit`` seconds for the group to be gone."""
        return await _poll(self.gone, limit)

    async def stop(self, *, force: bool = False) -> bool:
        """Signal the group. Returns True when a member may still be running."""
        if self.gone():
            return False
        try:
            os.killpg(self.pid, signal.SIGKILL if force else signal.SIGTERM)
        except ProcessLookupError:
            return False  # Another reaper took the leader after the check.
        except PermissionError:
            # macOS also refuses a group whose remaining members are exiting
            # zombies. Only a member that outlasts the grace was denied.
            if await self.settle(_GRACE):
                return False
            raise
        return True

    async def release(self) -> None:
        """Close the pipes, then reap the leader while its group ID is still pinned."""
        for transport in self._transports:
            transport.close()
        if self._reaped:
            return
        if self.exit_code() is None:
            with suppress(OSError):
                os.killpg(self.pid, signal.SIGKILL)
            await _poll(lambda: self.exit_code() is not None, _GRACE)
        self._reaped = True
        if self._code is not None:
            self._popen.wait()
        else:
            # The leader outlived its SIGKILL grace; reap it whenever it ends.
            threading.Thread(target=self._popen.wait, daemon=True).start()


class _ProcessProtocol(asyncio.subprocess.SubprocessStreamProtocol):
    def __init__(self) -> None:
        loop = asyncio.get_running_loop()
        super().__init__(limit=_MAX_RECORD, loop=loop)
        self.exited: asyncio.Future[int] = loop.create_future()

    def connection_made(self, transport: asyncio.SubprocessTransport) -> None:
        super().connection_made(transport)
        self.process = transport

    def process_exited(self) -> None:
        super().process_exited()
        code = self.process.get_returncode()
        assert code is not None
        self.exited.set_result(code)


class _WindowsTree:
    """Own a provider tree in a kill-on-close job object.

    A process handle keeps the exit status until it is closed, so asyncio's
    process transport cannot lose it, and closing the job ends every member.
    """

    def __init__(self, protocol: _ProcessProtocol) -> None:
        self._protocol = protocol
        self.stdin = protocol.stdin
        self.stdout = protocol.stdout
        self.stderr = protocol.stderr
        self._job: WindowsJob | None = None

    @classmethod
    async def open(cls, command: list[str], cwd: Path) -> _WindowsTree:
        """Start the job bootstrap, which waits for its start byte."""
        loop = asyncio.get_running_loop()
        if not isinstance(loop, asyncio.ProactorEventLoop):
            raise Failure(
                "unsupported_setting", "Windows requires a Proactor event loop."
            )
        # A Windows venv redirector could spawn the handshake process before job assignment.
        interpreter = getattr(sys, "_base_executable", None) or sys.executable
        if not Path(interpreter).is_absolute():
            raise Failure(
                "unsupported_setting", "Windows requires an absolute Python executable."
            )
        from ._windows import bootstrap_args

        command, creationflags = bootstrap_args(interpreter, command)
        _, protocol = await loop.subprocess_exec(
            _ProcessProtocol,
            *command,
            cwd=cwd,
            env=child_environment(),
            creationflags=creationflags,
        )
        return cls(protocol)

    def start(self, prompt: bytes) -> bytes:
        """Assign the bootstrap to the job and return the input that launches the CLI."""
        from ._windows import WindowsJob

        try:
            self._job = WindowsJob(self._protocol.process.get_pid())
        except OSError:
            raise Failure(
                "provider_error", "Windows could not contain the provider process."
            ) from None
        return b"\x01" + prompt

    async def wait(self) -> int:
        """Wait for the bootstrap's exit code."""
        return await asyncio.shield(self._protocol.exited)

    async def settle(self, limit: float) -> bool:
        """Wait at most ``limit`` seconds for the bootstrap to exit."""
        done, _ = await asyncio.wait((self._protocol.exited,), timeout=limit)
        return bool(done)

    async def stop(self, *, force: bool = False) -> bool:
        """End the whole tree at once. Returns False: there is nothing to escalate."""
        if self._job is not None:
            self._job.close()
        elif not self._protocol.exited.done():
            # An unassigned bootstrap never received permission to launch.
            with suppress(ProcessLookupError):
                self._protocol.process.kill()
        return False

    async def release(self) -> None:
        """Close the process transport and give it the grace to report the exit."""
        self._protocol.process.close()
        await self.settle(_GRACE)


_AnyTree = _PosixTree | _WindowsTree
_Tree = _WindowsTree if os.name == "nt" else _PosixTree


async def _before_stop(
    task: asyncio.Task[_T], stop: asyncio.Future[None], deadline: float
) -> _T:
    remaining = max(0, deadline - asyncio.get_running_loop().time())
    done, _ = await asyncio.wait(
        (task, stop), timeout=remaining, return_when=asyncio.FIRST_COMPLETED
    )
    if task in done:
        return task.result()
    if stop in done:
        raise Failure("cancelled", "The run was cancelled.")
    raise Failure("timeout", "The run exceeded its deadline.")


async def _write_input(
    stream: asyncio.StreamWriter, data: bytes, *, close: bool = False
) -> None:
    try:
        stream.write(data)
        await stream.drain()
    except (BrokenPipeError, ConnectionResetError):
        pass  # A startup failure may close stdin before reporting its cause.
    finally:
        if close:
            stream.close()


async def _read_stdout(
    stream: asyncio.StreamReader,
    on_record: Callable[[bytes], bytes | None],
    replies: asyncio.StreamWriter | None,
) -> None:
    while True:
        try:
            record = await stream.readline()
        except ValueError:
            raise Failure(
                "protocol_error", "The CLI sent a record larger than 1 MiB."
            ) from None
        if not record:
            return
        if len(record) > _MAX_RECORD:
            raise Failure("protocol_error", "The CLI sent a record larger than 1 MiB.")
        if record.strip():
            response = on_record(record)
            if replies is not None and response is not None:
                if response:
                    await _write_input(replies, response)
                else:
                    replies.close()


async def _read_stderr(stream: asyncio.StreamReader) -> str:
    sample = bytearray()
    while chunk := await stream.read(16_384):
        sample.extend(chunk[: max(0, _STDERR_SAMPLE - len(sample))])
    return sample.decode("utf-8", errors="replace")


async def _interact(
    tree: _AnyTree,
    prompt: bytes,
    on_record: Callable[[bytes], bytes | None],
    interactive: bool,
) -> tuple[int, str]:
    assert (
        tree.stdin is not None and tree.stdout is not None and tree.stderr is not None
    )
    tasks = (
        asyncio.create_task(_write_input(tree.stdin, prompt, close=not interactive)),
        asyncio.create_task(
            _read_stdout(tree.stdout, on_record, tree.stdin if interactive else None)
        ),
        asyncio.create_task(_read_stderr(tree.stderr)),
    )
    pipes = asyncio.gather(*tasks)
    exited = asyncio.create_task(tree.wait())
    try:
        done, _ = await asyncio.wait(
            (pipes, exited), return_when=asyncio.FIRST_COMPLETED
        )
        if pipes not in done:
            # A child can hold a stream open after the CLI process exits.
            if not await _finish_pipes(tree, pipes):
                raise Failure(
                    "protocol_error", "The CLI left an output stream open after exit."
                )
        await pipes
        return await tree.wait(), tasks[2].result()
    finally:
        for task in (*tasks, exited):
            task.cancel()
        await asyncio.gather(pipes, exited, *tasks, return_exceptions=True)


async def _finish_pipes(tree: _AnyTree, pipes: asyncio.Future) -> bool:
    for force in (False, True):
        await tree.stop(force=force)
        done, _ = await asyncio.wait((pipes,), timeout=_GRACE)
        if done:
            return True
    return False


async def _cleanup(tree: _AnyTree, worker: asyncio.Task | None) -> None:
    try:
        if await tree.stop():
            await tree.settle(_GRACE)
            if await tree.stop(force=True):
                await tree.settle(_GRACE)
    finally:
        if worker is not None:
            worker.cancel()
            await asyncio.gather(worker, return_exceptions=True)
        await tree.release()


async def run_child(
    command: list[str],
    cwd: Path,
    prompt: bytes,
    on_record: Callable[[bytes], bytes | None],
    stop: asyncio.Future[None],
    deadline: float,
    on_started: Callable[[], None] | None = None,
    *,
    interactive: bool = False,
) -> tuple[int, str]:
    """Run a managed process. Interactive callbacks return bytes to send or empty bytes for EOF."""
    if stop.done():
        raise Failure("cancelled", "The run was cancelled.")
    loop = asyncio.get_running_loop()
    if loop.time() >= deadline:
        raise Failure("timeout", "The run exceeded its deadline.")
    spawn = asyncio.create_task(_Tree.open(command, cwd))
    tree = None
    worker = None
    try:
        tree = await _before_stop(spawn, stop, deadline)
        if stop.done():
            raise Failure("cancelled", "The run was cancelled.")
        prompt = tree.start(prompt)
        if loop.time() >= deadline:
            raise Failure("timeout", "The run exceeded its deadline.")
        if on_started is not None:
            on_started()
        worker = asyncio.create_task(_interact(tree, prompt, on_record, interactive))
        return await _before_stop(worker, stop, deadline)
    finally:
        if tree is None:
            # A timeout can race the OS creating the process. Keep a handle so it can be reaped.
            with suppress(OSError, Failure):
                tree = await asyncio.shield(spawn)
        if tree is not None:
            await _cleanup(tree, worker)
