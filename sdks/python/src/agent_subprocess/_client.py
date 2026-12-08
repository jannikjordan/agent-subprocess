"""The public client: every operation runs on one core process through `_core`.

The SDK keeps what docs/architecture.md assigns to it: the public types, the
caller's event queue with its 128-event bound and the merged
`stream_truncated` activity, cancellation and the operation's lifetime.
Providers, discovery, validation of prompts and workspaces, and process
cleanup belong to the core.
"""

import asyncio
import os
import uuid
from collections.abc import AsyncIterator, Mapping, Sequence
from contextlib import asynccontextmanager
from pathlib import Path

from ._core import CoreTransport, InventoryOperation, RunOperation, resolve_core
from ._models import EventKind, Provider, ProviderInfo, RunEvent, RunRequest, RunResult
from ._wire import Finished, WireError, _deadline

_BUFFERED_EVENTS = 128
_Executable = str | Path | tuple[str | Path, ...]


def _host_relative(executable: object) -> object:
    """Resolve a relative program against the host's directory, as before the core.

    `Client` accepts only absolute programs; a session built directly may
    still name one relative to the host process, which the core, whose
    path checks are absolute-only, could not resolve. The path is not
    required to exist: the core reports a missing one as `cli_missing`. A
    value that is not a path is left for the wire to reject.
    """
    if executable is None:
        return None
    items = (
        tuple(executable)
        if isinstance(executable, Sequence) and not isinstance(executable, str)
        else (executable,)
    )
    if not items:
        return executable
    try:
        program = os.fspath(items[0])  # type: ignore[call-overload]
    except Exception:  # __fspath__ is the caller's code, so anything can fail
        return executable
    if not isinstance(program, str) or not program or "\0" in program:
        return executable
    if not Path(program).is_absolute():
        try:
            program = str(Path(program).resolve())
        except (OSError, RuntimeError):
            program = os.path.abspath(program)
    return (program, *items[1:])


class Session:
    """A live run handle with one event iterator and one shared result."""

    def __init__(
        self,
        request: RunRequest,
        executable: str | tuple[str, ...] | None,
        *,
        _core: Path | None = None,
    ):
        # A client passes the core it resolved; a session built alone resolves its own.
        core = resolve_core() if _core is None else _core
        self.run_id = uuid.uuid4().hex
        self._provider = request.provider
        self._queue: asyncio.Queue[RunEvent] = asyncio.Queue(maxsize=_BUFFERED_EVENTS + 2)
        self._sequence = 0
        self._consumer = False
        self._overflow = False
        # Published from the settlement itself, not from a task, so a
        # session nobody awaits still gets its result while the loop shuts down.
        self._result: asyncio.Future[RunResult] = asyncio.get_running_loop().create_future()
        self._transport = CoreTransport(
            core,
            RunOperation(self.run_id, request, _host_relative(executable)),
            self._on_frame,
            on_settled=self._publish,
        )

    async def events(self) -> AsyncIterator[RunEvent]:
        """Read queued events, through the single terminal event."""
        if self._consumer:
            raise RuntimeError("A session supports one event iterator.")
        self._consumer = True
        while True:
            event = await self._queue.get()
            yield event
            if event.kind == "finished":
                return

    async def wait(self) -> RunResult:
        """Return the same result whether or not a stream is being consumed."""
        return await asyncio.shield(self._result)

    async def cancel(self) -> RunResult:
        """Request cancellation of an active run and wait for cleanup."""
        self._transport.cancel()
        return await self.wait()

    def _on_frame(self, frame: RunEvent | Finished) -> None:
        # The terminal frame is also the transport's result, which `_finish` awaits.
        if isinstance(frame, RunEvent):
            self._emit(frame.kind, frame.text, frame.activity)

    def _emit(
        self,
        kind: EventKind,
        text: str | None = None,
        activity: str | None = None,
        result: RunResult | None = None,
        *,
        required: bool = False,
    ) -> None:
        """Queue an event under the public sequence; past the bound only required ones."""
        if not required and (self._overflow or self._queue.qsize() >= _BUFFERED_EVENTS):
            self._overflow = True
            return
        self._sequence += 1
        self._queue.put_nowait(
            RunEvent(self.run_id, self._provider, self._sequence, kind, text, activity, result)
        )

    def _publish(self, finished: Finished) -> None:
        result = finished.result
        assert isinstance(result, RunResult)
        # The core's own overflow and the queue's merge into one activity.
        if self._overflow or finished.truncated:
            self._emit("activity", activity="stream_truncated", required=True)
        self._emit("finished", result=result, required=True)
        self._result.set_result(result)


class Client:
    """Launch local official provider CLIs with a shared session API."""

    def __init__(self, *, executables: Mapping[Provider, _Executable] | None = None):
        self._executables = {}
        for provider, executable in (executables or {}).items():
            argv = executable if isinstance(executable, tuple) else (executable,)
            if (
                provider not in ("codex", "claude")
                or not argv
                or any(
                    not isinstance(arg, (str, Path)) or "\0" in str(arg) for arg in argv
                )
                or not Path(argv[0]).is_absolute()
            ):
                raise ValueError(
                    "Use a trusted codex or claude command with an absolute executable path."
                )
            self._executables[provider] = tuple(map(str, argv))
        self._core = resolve_core()

    async def list_providers(
        self, *, include_usage: bool = False, deadline_seconds: float = 15
    ) -> tuple[ProviderInfo, ProviderInfo]:
        """Read installation and account snapshots for Codex and Claude without inference."""
        if type(include_usage) is not bool:
            raise ValueError("include_usage must be a boolean.")
        try:
            _deadline(deadline_seconds)
        except WireError as error:
            raise ValueError(error.message) from None
        operation = InventoryOperation(include_usage, deadline_seconds, self._executables)
        transport = CoreTransport(self._core, operation, lambda frame: None)
        try:
            finished = await transport.result()
        except asyncio.CancelledError:
            # The caller left: stop the core and let it settle before unwinding.
            transport.cancel()
            await transport.result()
            raise
        codex, claude = finished.result  # type: ignore[misc]
        return codex, claude

    @asynccontextmanager
    async def start(self, request: RunRequest) -> AsyncIterator[Session]:
        """Start one run and clean it up when leaving the context."""
        session = Session(request, self._executables.get(request.provider), _core=self._core)
        try:
            yield session
        finally:
            await session.cancel()

    async def run(self, request: RunRequest) -> RunResult:
        """Run a fresh session and wait for its terminal result."""
        async with self.start(request) as session:
            return await session.wait()
