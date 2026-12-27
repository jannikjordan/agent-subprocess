"""The public client: every operation runs on one core process through `_core`.

The SDK keeps what docs/architecture/design.md assigns to it: the public types, the
caller's event queue with its 128-event bound and the merged
`stream_truncated` activity, cancellation and the operation's lifetime.
Providers, discovery, validation of prompts and workspaces, and process
cleanup belong to the core.
"""

import asyncio
import contextlib
import time
import uuid
from dataclasses import replace
from collections import deque
from collections.abc import AsyncIterator, Mapping
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Literal

from . import _protocol_tables
from ._auth import AuthAction, AuthMethod, AuthResult, AuthSession
from ._run_tags import _RunTags, _snapshot_tags
from ._run_rules import session_launch_config
from ._run_check import check_frame_of, check_now, raise_refusal, refusal_result
from ._core import WATCHDOG_SECONDS, CoreLocation, CoreTransport, InventoryOperation, RunOperation, configured_core
from ._models import (
    AppToolEvent,
    ToolInventory,
    EventKind, Prompt, Provider, ProviderInfo, RunError, RunEvent, RunRequest, RunResult, RunSettingError, RunUsage,
    SessionRequest, TaskReport,
)
from ._session_api import AssistantSession, _ReceiptDispatcher, offer_session_event
from ._session_events import CommandResult, SessionError, SessionFailure, SessionEvent, public_event
from ._session_wire import encode_command
from ._session_queue import CreditedSessionQueue
from ._protocol_tables import CONTROL_RESERVE_BYTES, SESSION_QUEUE_FRAMES
from ._install import InstallOperation, InstallResult
from ._update import CliUpdateCheck, CliUpdateResult, UpdateOperation
from ._trust import TrustOperation, WorkspaceTrustError, WorkspaceTrustResult
from ._wire import Finished, WireError, _deadline

_BUFFERED_EVENTS = 128
_BUFFERED_USAGE_EVENTS = 128
_Executable = str | Path | tuple[str | Path, ...]


def _public_run_control(frame: dict) -> RunEvent | SessionEvent:
    """Preserve run delta types through both credited and legacy delivery."""
    if frame["type"] == "event":
        return RunEvent(frame["session_ref"], frame["provider"], frame["sequence"], "answer_delta", frame["data"]["text"])
    return public_event(frame)


class _NoCore:
    """Stands for the transport of a run that ended before any core was started for it."""

    def cancel(self) -> None:
        pass

    def session_progress(self) -> None:
        pass


class Session:
    """A live run handle with one event iterator and one shared result."""

    def __init__(
        self,
        request: RunRequest,
        executable: str | tuple[str, ...] | None,
        *,
        _core: CoreLocation | None = None,
        _ask_first: bool = True,
    ):
        prompt = request.prompt
        if isinstance(prompt, Prompt):
            try:
                prompt = Prompt(prompt.content, images=prompt.images)
            except (TypeError, ValueError, AttributeError):
                raise RunSettingError("invalid_request", "The prompt or image attachments are invalid.") from None
            request = replace(request, prompt=prompt)
        try:
            self._tags, tags_fit = _snapshot_tags(request.tags), True
        except Exception:
            self._tags, tags_fit = None, False
        # A client passes its captured selection, including the bundled default.
        core = configured_core() if _core is None else _core
        self.run_id = uuid.uuid4().hex
        self._provider = request.provider
        self._queue: asyncio.Queue[RunEvent | SessionEvent] = asyncio.Queue(
            maxsize=_BUFFERED_EVENTS + _protocol_tables.EVENT_WINDOW_FRAMES + _protocol_tables.RECEIPT_FRAMES + 2
        )
        self._usage_events: deque[RunEvent] = deque()
        self._available = asyncio.Event()
        self._control_bytes = 0
        self._control_sizes: dict[int, int] = {}
        self._policy = request.approval_policy
        self._policy_tasks: set[asyncio.Task] = set()
        self._approvals: set[str] = set()
        self._credited_queue = None
        self._sequence = 0
        self._consumer = False
        self._overflow = False
        self._ordinary = 0
        self._usage_summary: RunUsage | None = None
        self._tool_inventory: ToolInventory | None = None
        # Published from the settlement itself, not from a task, so a
        # session nobody awaits still gets its result while the loop shuts down.
        self._result: asyncio.Future[Finished] = asyncio.get_running_loop().create_future()
        operation = RunOperation(self.run_id, request, executable, tags_fit=tags_fit)
        # A client awaits the answer of the run's own core instead.
        answer = started = None
        if _ask_first:
            # One deadline covers the settings, this check and the run.
            started, since = asyncio.get_running_loop().time(), time.monotonic()
            answer = check_frame_of(operation)
            if not isinstance(answer, RunError):
                answer = check_now(core, self.run_id, answer, request.deadline_seconds, since)
        self._lane = False
        if isinstance(answer, RunError):
            self._settle(operation.failure(answer))
            return
        raise_refusal(answer)
        if refused := refusal_result(answer):
            self._settle(operation.failure(refused))
            return
        self._lane = answer is not None and answer.control_lane
        self._receipts = None
        self._transport = CoreTransport(
            core, operation, self._on_frame, on_settled=self._publish,
            session_sink=self._on_control, session_negotiate=self._negotiate, started=started,
        )
        self._receipts = _ReceiptDispatcher(self._transport)

    def _settle(self, finished: Finished) -> None:
        """End a run that never gets a core of its own: the result and its event."""
        self._transport, self._receipts = _NoCore(), None
        self._publish(finished)

    async def _asked(self) -> None:
        """Wait for the core's answer, and raise if it refuses the run so. A
        caller cancelled meanwhile gets no handle, only its cancellation back."""
        try:
            await self._transport.checked()
        except asyncio.CancelledError:
            self._transport.cancel()
            # The transport settles on its own, within the watchdog, and
            # publishes the result as it does.
            settled = asyncio.ensure_future(self._transport.result())
            while not settled.done():
                with contextlib.suppress(asyncio.CancelledError):
                    await asyncio.shield(settled)
            raise
        answer = self._transport.answer
        if answer is None:
            return  # the run settled without an answer
        try:
            raise_refusal(answer)
        except Exception:
            await self._transport.let_go()
            raise
        self._lane = answer.control_lane

    def _negotiate(self, credited: bool) -> None:
        if credited:
            self._credited_queue = CreditedSessionQueue(self.run_id, self._provider)

    async def reply(self, request_id: str, decision: str, message: str | None = None,
                    answers: Mapping[str, str] | None = None, next_mode: str | None = None) -> CommandResult:
        """Reply to a pending configured run approval and await its receipt."""
        if self._policy is not None:
            raise SessionError(SessionFailure("invalid_request", "Manual replies are unavailable while approval_policy is active."))
        return replace(await self._reply(request_id, decision, message, answers, next_mode), tags=self._tags)

    async def _reply(self, request_id, decision, message=None, answers=None, next_mode=None):
        if not self._lane or self._result.done():
            raise SessionError(SessionFailure("session_closing", "The run is closing or has closed."))
        command_id = uuid.uuid4().hex
        try:
            frame = encode_command("approval_reply", command_id, request_id=request_id, decision=decision,
                **{key: value for key, value in {"message": message, "answers": answers if not isinstance(answers, Mapping) else dict(answers), "next_mode": next_mode}.items() if value is not None})
        except WireError as error:
            raise SessionError(SessionFailure(error.code, error.message)) from None
        assert self._receipts is not None
        pending = await self._receipts.register(command_id, frame)
        outcome = await asyncio.shield(pending)
        self._transport.session_progress()
        return AssistantSession._require_result(outcome)

    async def _on_control(self, frame: dict, size: int) -> None:
        assert self._receipts is not None
        if frame["type"] == "commands_done":
            assert self._credited_queue is not None
            self._credited_queue.commands_done()
            for task in self._policy_tasks:
                task.cancel()
            self._receipts.commands_done(SessionFailure(frame["error_code"], "The run has ended.") if frame["error_code"] else SessionFailure("session_closing", "The run has ended."))
            return
        event = _public_run_control(frame)
        if frame["kind"] == "approval_request":
            request_id = frame["data"]["request_id"]
            if request_id in self._approvals:
                raise WireError("protocol_error", "Duplicate run approval request.")
            self._approvals.add(request_id)
            if len(self._approvals) > SESSION_QUEUE_FRAMES or len(self._policy_tasks) >= SESSION_QUEUE_FRAMES:
                raise WireError("consumer_stalled", "The run approval reserve is exhausted.")
            if self._policy is not None and not self._receipts._barrier:
                task = asyncio.create_task(self._apply_policy(frame["data"]))
                self._policy_tasks.add(task)
                task.add_done_callback(self._policy_tasks.discard)
        elif frame["kind"] == "approval_resolved":
            self._approvals.discard(frame["data"]["request_id"])
        if isinstance(event, CommandResult):
            self._receipts.consume(event)
        if self._credited_queue is not None:
            self._sequence += 1
            frame = {**frame, "_run_sequence": self._sequence}
            await offer_session_event(self._transport, self._credited_queue, self._receipts, frame, size,
                awaiting_result=self._policy is not None or bool(self._receipts) or bool(self._approvals),
                settled_result=isinstance(event, CommandResult) or frame["kind"] == "approval_resolved")
            self._available.set()
            return
        elif len(self._control_sizes) >= SESSION_QUEUE_FRAMES or self._control_bytes + size > CONTROL_RESERVE_BYTES:
            raise WireError("consumer_stalled", "The run approval reserve is exhausted.")
        self._sequence += 1
        event = replace(event, sequence=self._sequence)
        self._control_sizes[id(event)] = size
        self._control_bytes += size
        self._queue.put_nowait(event)
        self._available.set()

    async def _apply_policy(self, data: dict) -> None:
        from ._approval_policy import decision
        choice = decision(self._policy, data)
        try:
            if choice is not None:
                result = await self._reply(data["request_id"], choice)
                if result.outcome != "rejected":
                    return
            self._transport.cancel()
        except SessionError:
            self._transport.cancel()

    async def events(self) -> AsyncIterator[RunEvent | SessionEvent]:
        """Read queued events, through the single terminal event."""
        if self._consumer:
            raise RuntimeError("A session supports one event iterator.")
        self._consumer = True
        public_sequence = 0
        while True:
            control = self._credited_queue.peek() if self._credited_queue is not None else None
            ordinary = self._queue._queue[0] if not self._queue.empty() else None
            usage = self._usage_events[0] if self._usage_events else None
            if usage is not None and (ordinary is None or usage.sequence < ordinary.sequence):
                ordinary = usage
            if control is not None and (ordinary is None or control.get("_run_sequence", self._sequence) <= ordinary.sequence):
                raw = self._credited_queue.pop()
                event = _public_run_control(raw)
                if self._credited_queue.consumed is not None:
                    through, self._credited_queue.consumed = self._credited_queue.consumed, None
                    self._receipts.acknowledge(self.run_id, through)
            elif ordinary is not None and ordinary is usage:
                event = self._usage_events.popleft()
            elif ordinary is not None:
                event = self._queue.get_nowait()
                size = self._control_sizes.pop(id(event), None)
                if size is None:
                    self._ordinary -= 1
                else:
                    self._control_bytes -= size
            else:
                self._available.clear()
                await self._available.wait()
                continue
            if event.sequence is not None:
                public_sequence += 1
                event = replace(event, sequence=public_sequence)
            self._transport.session_progress()
            yield replace(event, tags=self._tags) if self._tags is not None else event
            if event.kind == "finished":
                return

    async def wait(self) -> RunResult:
        """Return the terminal result shared by every waiter."""
        finished = await asyncio.shield(self._result)
        result = finished.result
        assert isinstance(result, RunResult)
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
            if frame.kind == "usage":
                self._usage_summary = frame.usage_summary
            if frame.tool_inventory is not None:
                self._tool_inventory = frame.tool_inventory
            self._emit(frame.kind, frame.text, frame.activity, report=frame.report,
                       usage_summary=frame.usage_summary, tool_inventory=frame.tool_inventory,
                       app_tool=frame.app_tool)

    def _emit(
        self,
        kind: EventKind,
        text: str | None = None,
        activity: str | None = None,
        result: RunResult | None = None,
        *,
        report: TaskReport | None = None,
        usage_summary: RunUsage | None = None,
        tool_inventory: ToolInventory | None = None,
        app_tool: AppToolEvent | None = None,
        required: bool = False,
    ) -> None:
        """Queue presentation and usage with independent bounds and one sequence."""
        if kind != "usage" and not required and (self._overflow or self._ordinary >= _BUFFERED_EVENTS):
            self._overflow = True
            return
        self._sequence += 1
        event = RunEvent(
            self.run_id, self._provider, self._sequence, kind, text, activity, result,
            report, usage_summary, tool_inventory=tool_inventory, app_tool=app_tool,
        )
        if kind == "usage":
            if len(self._usage_events) == _BUFFERED_USAGE_EVENTS:
                self._usage_events.pop()
            self._usage_events.append(event)
        else:
            self._ordinary += 1
            self._queue.put_nowait(event)
        self._available.set()

    def _publish(self, finished: Finished) -> None:
        result = finished.result
        assert isinstance(result, RunResult)
        summary = result.usage_summary
        if finished.synthesized and self._usage_summary != RunUsage():
            summary = self._usage_summary
        inventory = self._tool_inventory if finished.synthesized else result.tool_inventory
        result = replace(result, tags=self._tags, usage_summary=summary, tool_inventory=inventory)
        finished = replace(finished, result=result)
        if self._credited_queue is not None:
            self._credited_queue.finish()
        # The core's own overflow and the queue's merge into one activity.
        if self._overflow or finished.truncated:
            self._emit("activity", activity="stream_truncated", required=True)
        self._emit("finished", result=result, required=True)
        if self._receipts is not None:
            self._receipts.finish(SessionFailure("session_closing", "The run is closing or has closed."))
        self._approvals.clear()
        for task in self._policy_tasks:
            task.cancel()
        self._result.set_result(finished)


class Client:
    """Launch local official provider CLIs with a shared session API."""

    def __init__(self, *, executables: Mapping[Provider, _Executable] | None = None):
        self._executables = {}
        refusal = "Use a trusted codex or claude command with an absolute executable path."
        try:
            overrides = [(provider, executable) for provider, executable in (executables or {}).items()]
        except Exception:  # the caller's object; its own text stays out
            raise ValueError(refusal) from None
        for provider, executable in overrides:
            argv = executable if isinstance(executable, tuple) else (executable,)
            if (
                provider not in _protocol_tables.PROVIDERS
                or not argv
                or any(
                    not isinstance(arg, (str, Path)) or "\0" in str(arg) for arg in argv
                )
                or not Path(argv[0]).is_absolute()
            ):
                raise ValueError(refusal)
            self._executables[provider] = tuple(map(str, argv))
        self._core = configured_core()

    async def list_providers(
        self, *, include_usage: bool = False, deadline_seconds: float = 15,
        operation: Literal["run", "interactive", "auth"] | None = None, include_models: bool = False,
    ) -> tuple[ProviderInfo, ProviderInfo]:
        """Read provider snapshots without inference; operation opts into extra capability probes."""
        if operation is not None and operation not in ("run", "interactive", "auth"):
            raise ValueError("operation must be run, interactive or auth.")
        if type(include_usage) is not bool:
            raise ValueError("include_usage must be a boolean.")
        try:
            _deadline(deadline_seconds)
        except WireError as error:
            raise ValueError(error.message) from None
        if type(include_models) is not bool:
            raise ValueError("include_models must be a boolean.")
        include_models = include_models and operation in (None, "run")
        if include_models:
            operation = "run"
        operation = InventoryOperation(include_usage, deadline_seconds, self._executables, operation, include_models)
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

    def _auth(self, provider: Provider, action: AuthAction, method: AuthMethod | None, seconds: float) -> AuthSession:
        if not isinstance(provider, str) or provider not in _protocol_tables.PROVIDERS:
            raise ValueError("provider must be codex or claude.")
        try:
            _deadline(seconds)
        except WireError as error:
            raise ValueError(error.message) from None
        return AuthSession(self._core, provider, action, method, seconds, self._executables.get(provider))

    @asynccontextmanager
    async def start_sign_in(
        self, provider: Provider, *, method: AuthMethod, deadline_seconds: float = 900,
    ) -> AsyncIterator[AuthSession]:
        """Start sign-in and cancel any pending attempt on context exit.

        Codex device-code sign-in must be enabled in ChatGPT Settings > Security
        (device code authorization). The library cannot enable it.
        """
        if not isinstance(method, str) or method not in _protocol_tables.AUTH_METHODS:
            raise ValueError("method must be browser, device, gui or terminal.")
        session = self._auth(provider, "sign_in", method, deadline_seconds)
        try:
            yield session
        finally:
            await session.cancel()

    async def _auth_once(self, provider: Provider, action: AuthAction, seconds: float) -> AuthResult:
        session = self._auth(provider, action, None, seconds)
        try:
            return await session.wait()
        finally:
            await session.cancel()

    async def auth_status(self, provider: Provider, *, deadline_seconds: float = 15) -> AuthResult:
        """Read account and subscription eligibility without refreshing credentials."""
        return await self._auth_once(provider, "status", deadline_seconds)

    async def sign_out(self, provider: Provider, *, deadline_seconds: float = 30) -> AuthResult:
        """Sign out through the installed CLI and verify the resulting snapshot."""
        return await self._auth_once(provider, "sign_out", deadline_seconds)

    async def install_cli(self, provider: Provider, *, deadline_seconds: float = 600) -> InstallResult:
        """Run the official installer after the user has opted in."""
        return await self._maintain(InstallOperation(provider, deadline_seconds, provider in self._executables))

    async def check_cli_update(self, provider: Provider, *, deadline_seconds: float = 30) -> CliUpdateCheck:
        """Read the installed and the available version of the official CLI install."""
        return await self._maintain(UpdateOperation(provider, "check", deadline_seconds, provider in self._executables))

    async def update_cli(self, provider: Provider, *, deadline_seconds: float = 600) -> CliUpdateResult:
        """Run the official CLI's own update after the user has opted in."""
        return await self._maintain(UpdateOperation(provider, "update", deadline_seconds, provider in self._executables))

    async def _maintain(self, operation: InstallOperation | UpdateOperation):
        """Run one installer or update operation and settle its core when cancelled."""
        transport = CoreTransport(self._core, operation, lambda frame: None)
        try:
            return (await transport.result()).result
        except asyncio.CancelledError:
            transport.cancel()
            await transport.closed()
            raise

    async def inspect_workspace_trust(
        self, provider: Provider, folder: str | Path, *, maintenance_window: bool,
        deadline_seconds: float = 15,
    ) -> WorkspaceTrustResult:
        """Read native workspace trust under a host-enforced maintenance window."""
        return await self._workspace_trust(provider, folder, "inspect", maintenance_window, deadline_seconds)

    async def grant_workspace_trust(
        self, provider: Provider, folder: str | Path, *, maintenance_window: bool,
        dry_run: bool = False, consent: bool = False, preview_token: str | None = None,
        deadline_seconds: float = 15,
    ) -> WorkspaceTrustResult:
        """Preview or apply a grant of native workspace trust."""
        return await self._workspace_trust(provider, folder, "grant", maintenance_window,
                                           deadline_seconds, dry_run, consent, preview_token)

    async def revoke_workspace_trust(
        self, provider: Provider, folder: str | Path, *, maintenance_window: bool,
        dry_run: bool = False, consent: bool = False, preview_token: str | None = None,
        deadline_seconds: float = 15,
    ) -> WorkspaceTrustResult:
        """Preview or apply removal of the exact native workspace trust grant."""
        return await self._workspace_trust(provider, folder, "revoke", maintenance_window,
                                           deadline_seconds, dry_run, consent, preview_token)

    async def _workspace_trust(
        self, provider, folder, action, maintenance_window, deadline, dry_run=False,
        consent=False, preview_token=None,
    ) -> WorkspaceTrustResult:
        operation = TrustOperation(provider, folder, action, deadline, maintenance_window,
                                   dry_run, consent, preview_token, self._executables.get(provider))
        transport = CoreTransport(self._core, operation, lambda frame: None)
        cancel_by = None
        loop = asyncio.get_running_loop()
        while True:
            try:
                result = (await transport.result()).result
                break
            except asyncio.CancelledError:
                if cancel_by is None:
                    cancel_by = loop.time() + WATCHDOG_SECONDS
                transport.cancel()
        assert isinstance(result, WorkspaceTrustResult)
        if cancel_by is not None:
            async with asyncio.timeout_at(cancel_by) as timeout:
                while not timeout.expired():
                    try:
                        await transport.closed()
                        break
                    except asyncio.CancelledError:
                        continue
            # The transport keeps draining after cancellation. A lost frame cannot
            # prove that the core's provider children have stopped.
            result = replace(result, outcome="error", code="cancelled",
                             reason="workspace_trust_cancelled", message="Workspace trust operation cancelled.")
        if result.outcome == "error":
            raise WorkspaceTrustError(result)
        return result

    @asynccontextmanager
    async def start(self, request: RunRequest) -> AsyncIterator[Session]:
        """Start one run and clean it up when leaving the context."""
        session = Session(request, self._executables.get(request.provider), _core=self._core, _ask_first=False)
        await session._asked()
        try:
            yield session
        finally:
            await session.cancel()

    async def run(self, request: RunRequest) -> RunResult:
        """Run one request, fresh or resumed, and wait for its terminal result."""
        async with self.start(request) as session:
            return await session.wait()

    async def open_session(self, request: SessionRequest) -> AssistantSession:
        """Open the interactive transport and report readiness on its event stream.

        Invalid app_tools selections and missing workspace consent raise
        RunSettingError before launch.
        Worker and provider refusals arrive on the event stream.
        """
        session_launch_config(request)
        session = AssistantSession(self._core, request, self._executables.get(request.provider))
        await session._open()
        return session
