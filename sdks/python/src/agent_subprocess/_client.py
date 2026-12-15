"""The public client: every operation runs on one core process through `_core`.

The SDK keeps what docs/architecture.md assigns to it: the public types, the
caller's event queue with its 128-event bound and the merged
`stream_truncated` activity, cancellation and the operation's lifetime.
Providers, discovery, validation of prompts and workspaces, and process
cleanup belong to the core.
"""

import asyncio
import uuid
from collections.abc import AsyncIterator, Mapping
from contextlib import asynccontextmanager
from pathlib import Path

from . import _protocol_tables
from ._core import CoreLocation, CoreTransport, InventoryOperation, RunOperation, configured_core
from ._models import (
    EventKind, Provider, ProviderInfo, RunEvent, RunRequest, RunResult, RunSettingError,
    SessionRequest, TaskReport,
)
from ._session_api import AssistantSession
from ._wire import Finished, WireError, _deadline

_BUFFERED_EVENTS = 128
# Opt-ins whose refusal before launch raises RunSettingError from `wait`.
_SETTING_OPT_INS = frozenset({"output_schema", "reports"})
_Executable = str | Path | tuple[str | Path, ...]


class Session:
    """A live run handle with one event iterator and one shared result."""

    def __init__(
        self,
        request: RunRequest,
        executable: str | tuple[str, ...] | None,
        *,
        _core: CoreLocation | None = None,
    ):
        # A client passes its captured selection, including the bundled default.
        core = configured_core() if _core is None else _core
        self.run_id = uuid.uuid4().hex
        self._provider = request.provider
        self._queue: asyncio.Queue[RunEvent] = asyncio.Queue(maxsize=_BUFFERED_EVENTS + 2)
        self._sequence = 0
        self._consumer = False
        self._overflow = False
        # Published from the settlement itself, not from a task, so a
        # session nobody awaits still gets its result while the loop shuts down.
        self._result: asyncio.Future[Finished] = asyncio.get_running_loop().create_future()
        self._transport = CoreTransport(
            core,
            RunOperation(self.run_id, request, executable),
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
        """Return the terminal result, or raise on a refused schema or reports setting."""
        finished = await asyncio.shield(self._result)
        result = finished.result
        assert isinstance(result, RunResult)
        refusable = finished.opt_ins & _SETTING_OPT_INS
        if refusable and result.error and result.error.code == "unsupported_setting":
            raise RunSettingError(result.error.code, result.error.message)
        return result

    async def cancel(self) -> RunResult:
        """Request cancellation of an active run and wait for cleanup."""
        self._transport.cancel()
        result = (await asyncio.shield(self._result)).result
        assert isinstance(result, RunResult)
        return result

    def _on_frame(self, frame: RunEvent | Finished) -> None:
        # The terminal frame is also the transport's result, which `_finish` awaits.
        if isinstance(frame, RunEvent):
            self._emit(frame.kind, frame.text, frame.activity, report=frame.report)

    def _emit(
        self,
        kind: EventKind,
        text: str | None = None,
        activity: str | None = None,
        result: RunResult | None = None,
        *,
        report: TaskReport | None = None,
        required: bool = False,
    ) -> None:
        """Queue an event under the public sequence; past the bound only required ones."""
        if not required and (self._overflow or self._queue.qsize() >= _BUFFERED_EVENTS):
            self._overflow = True
            return
        self._sequence += 1
        self._queue.put_nowait(
            RunEvent(
                self.run_id, self._provider, self._sequence, kind, text, activity, result,
                report,
            )
        )

    def _publish(self, finished: Finished) -> None:
        result = finished.result
        assert isinstance(result, RunResult)
        # The core's own overflow and the queue's merge into one activity.
        if self._overflow or finished.truncated:
            self._emit("activity", activity="stream_truncated", required=True)
        self._emit("finished", result=result, required=True)
        self._result.set_result(finished)


class Client:
    """Launch local official provider CLIs with a shared session API."""

    def __init__(self, *, executables: Mapping[Provider, _Executable] | None = None):
        self._executables = {}
        for provider, executable in (executables or {}).items():
            argv = executable if isinstance(executable, tuple) else (executable,)
            if (
                provider not in _protocol_tables.PROVIDERS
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
        self._core = configured_core()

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
        """Run one request, fresh or resumed, and wait for its terminal result."""
        async with self.start(request) as session:
            return await session.wait()

    async def open_session(self, request: SessionRequest) -> AssistantSession:
        """Open interactive transport; readiness or refusal arrives on its event stream."""
        session = AssistantSession(self._core, request, self._executables.get(request.provider))
        await session._open()
        return session
