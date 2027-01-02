"""The public client: every operation runs on one core process through `_transport`.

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
from collections.abc import AsyncIterator, Iterable, Mapping
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Literal

from . import _chats, _protocol_tables
from ._auth import AuthAction, AuthMethod, AuthResult, AuthSession
from ._run_tags import _RunTags, _snapshot_tags
from ._settings import snapshot
from ._run_check import await_check, check_frame_of, check_now, raise_refusal, refusal_result
from ._operations.requests import InventoryOperation, RunOperation
from ._transport.core_transport import WATCHDOG_SECONDS, CoreTransport
from ._transport.locate import CoreLocation, configured_core
from ._transport.handshake import missing_for
from ._api_key import ApiKeyAuth
from ._compact import CompactOperation, CompactResult, compact_request, settle_compact
from ._self_test import SelfTestFeature, SelfTestOperation, SelfTestReport
from ._models import (
    AppToolEvent, ToolInventory,
    EventKind, Prompt, Provider, ProviderInfo, RunError, RunEvent, RunRequest, RunResult, RunSettingError, RunUsage,
    SessionRequest, TaskReport,
)
from ._session_api import (
    AssistantSession, _ReceiptDispatcher, offer_session_event, refuse_manual_reply, reply_members,
)
from ._session_events import CommandResult, SessionError, SessionFailure, SessionEvent, public_event
from ._codec.providers import model_request
from ._codec.session import encode_command, offered_decision
from ._session_queue import SessionQueue
from ._protocol_tables import SESSION_QUEUE_FRAMES
from ._install import InstallOperation, InstallResult
from ._local_only import LocalOnlyStatus, read_status, wishes
from ._update import CliUpdateCheck, CliUpdateResult, UpdateOperation
from ._trust import TrustOperation, WorkspaceTrustError, WorkspaceTrustResult
from ._codec.errors import WireError
from ._codec.outbound import _deadline
from ._codec.results import Finished

_Executable = str | Path | tuple[str | Path, ...]


def _public_run_control(frame: dict) -> RunEvent | SessionEvent:
    """Preserve run delta types on the control lane."""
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
        _wishes: tuple[str, ...] = (),
    ):
        request = snapshot(request, RunRequest)  # the caller's object is not read again
        prompt = request.prompt
        if isinstance(prompt, Prompt):
            try:
                prompt = Prompt(prompt.content, images=prompt.images)
            except (TypeError, ValueError, AttributeError):
                raise RunSettingError("invalid_request", _protocol_tables.INPUT_MESSAGES["prompt_rejected"]) from None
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
            maxsize=_protocol_tables.BUFFERED_EVENTS + 2  # plus the truncation notice and the end
        )
        self._usage_events: deque[RunEvent] = deque()
        self._available = asyncio.Event()
        self._policy = request.approval_policy
        self._policy_tasks: set[asyncio.Task] = set()
        self._approvals: set[str] = set()
        # Stays empty for a one-shot run, which has no control lane.
        self._credited_queue = SessionQueue(self.run_id, self._provider)
        self._sequence = 0
        self._consumer = False
        self._overflow = False
        self._ordinary = 0
        self._usage_summary: RunUsage | None = None
        self._tool_inventory: ToolInventory | None = None
        # Published from the settlement itself, not from a task, so a
        # session nobody awaits still gets its result while the loop shuts down.
        self._result: asyncio.Future[Finished] = asyncio.get_running_loop().create_future()
        if isinstance(request.auth, ApiKeyAuth):
            auth = request.auth._resolved()  # asked once, before a core starts
            if auth is None:
                raise RunSettingError("invalid_request", _protocol_tables.INPUT_MESSAGES["api_key"])
            request = replace(request, auth=auth)
        operation = RunOperation(self.run_id, request, executable, tags_fit=tags_fit)
        # A client awaits the answer of the run's own core instead.
        answer = started = None
        try:
            if _ask_first:
                # One deadline covers the settings, this check and the run.
                started, since = asyncio.get_running_loop().time(), time.monotonic()
                answer = check_frame_of(operation)
                if not isinstance(answer, RunError):
                    answer = check_now(core, self.run_id, answer, request.deadline_seconds, since,
                                       lambda hello: missing_for(operation, hello))
            self._lane = False
            if isinstance(answer, RunError):
                refused = answer
            else:
                raise_refusal(answer)
                refused = refusal_result(answer)
        except BaseException:
            operation.forget_key()  # a traceback would keep the request
            raise
        if refused:
            operation.forget_key()
            self._settle(operation.failure(refused))
            return
        self._lane = answer is not None and answer.control_lane
        self._receipts = None
        self._transport = CoreTransport(
            core, operation, self._on_frame, on_settled=self._publish,
            session_sink=self._on_control, started=started, wishes=_wishes,
        )
        self._receipts = _ReceiptDispatcher(self._transport)

    def _settle(self, finished: Finished) -> None:
        """End a run that never gets a core of its own: the result and its event."""
        self._transport, self._receipts = _NoCore(), None
        self._publish(finished)

    async def _asked(self) -> None:
        """Wait for the core's answer, and raise if it refuses the run so. A
        caller cancelled meanwhile gets no handle, only its cancellation back."""
        answer = await await_check(self._transport, self._transport.checked)
        if answer is not None:  # else the run settled without an answer
            self._lane = answer.control_lane

    async def reply(self, request_id: str, decision: str, message: str | None = None,
                    answers: Mapping[str, str] | None = None, next_mode: str | None = None) -> CommandResult:
        """Reply to a pending configured run approval and await its receipt."""
        refuse_manual_reply(self._policy)
        return replace(await self._reply(request_id, decision, message, answers, next_mode), tags=self._tags)

    async def _reply(self, request_id, decision, message=None, answers=None, next_mode=None):
        if not self._lane or self._result.done():
            raise SessionError(SessionFailure("session_closing", "The run is closing or has closed."))
        command_id = uuid.uuid4().hex
        try:
            frame = encode_command("approval_reply", command_id, request_id=request_id, decision=decision,
                                   **reply_members(message, answers, next_mode))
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
        self._sequence += 1
        frame = {**frame, "_run_sequence": self._sequence}
        await offer_session_event(self._transport, self._credited_queue, self._receipts, frame, size)
        self._available.set()

    async def _apply_policy(self, data: dict) -> None:
        choice = offered_decision(data)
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
            control = self._credited_queue.peek()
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
                self._ordinary -= 1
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
        if kind != "usage" and not required and (self._overflow or self._ordinary >= _protocol_tables.BUFFERED_EVENTS):
            self._overflow = True
            return
        self._sequence += 1
        event = RunEvent(
            self.run_id, self._provider, self._sequence, kind, text, activity, result,
            report, usage_summary, tool_inventory=tool_inventory, app_tool=app_tool,
        )
        if kind == "usage":
            if len(self._usage_events) == _protocol_tables.BUFFERED_USAGE_EVENTS:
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

    def __init__(self, *, executables: Mapping[Provider, _Executable] | None = None,
                 local_only: bool = False, require_local_only: bool = False):
        """`local_only` keeps every operation of this client on this computer;
        `require_local_only` refuses them unless the host's policy does. No
        setting turns either off again."""
        self._wishes = wishes(local_only, require_local_only)
        self._executables = {}
        refusal = _protocol_tables.INPUT_MESSAGES["executables"]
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

    async def local_only_status(self) -> LocalOnlyStatus:
        """Read now whether local calls only is on for this client."""
        return await asyncio.to_thread(read_status, self._core, self._wishes)

    def _carry(self, operation) -> CoreTransport:
        """One core for an operation that has no event stream of its own."""
        # Named only when set, so that a client without an option builds it as before.
        options = {"wishes": self._wishes} if self._wishes else {}
        return CoreTransport(self._core, operation, lambda frame: None, **options)

    async def list_providers(
        self, *, include_usage: bool = False, deadline_seconds: float = 15,
        operation: Literal["run", "interactive", "auth"] | None = None, include_models: bool = False,
    ) -> tuple[ProviderInfo, ProviderInfo]:
        """Read provider snapshots without inference; operation opts into extra capability probes."""
        if operation is not None and operation not in tuple(_protocol_tables.INVENTORY_OPERATIONS):
            raise ValueError(_protocol_tables.INPUT_MESSAGES["inventory_operation"])
        if type(include_usage) is not bool:
            raise ValueError("include_usage must be a boolean.")
        try:
            _deadline(deadline_seconds)
        except WireError as error:
            raise ValueError(error.message) from None
        if type(include_models) is not bool:
            raise ValueError("include_models must be a boolean.")
        operation, include_models = model_request(operation, include_models)
        operation = InventoryOperation(include_usage, deadline_seconds, self._executables, operation, include_models)
        transport = self._carry(operation)
        finished = await transport.settled_result()
        codex, claude = finished.result  # type: ignore[misc]
        return codex, claude

    delete_chat, archive_chat = _chats.delete_chat, _chats.archive_chat

    async def compact(
        self, provider: Provider, session_id: str, *, cwd: str | Path, model: str | None = None,
        deadline_seconds: float = 300,
    ) -> CompactResult:
        """Shorten a persistent `prompt_only` chat, with every protection of such a run.

        Claude or Codex. It costs at least one model request of the plan. After a
        stop or a failure it is open whether the chat was shortened; it can be
        continued.
        """
        operation = CompactOperation(
            uuid.uuid4().hex, compact_request(provider, session_id, cwd, model, deadline_seconds),
            self._executables.get(provider), tags_fit=None,
        )
        return await settle_compact(self._carry(operation), operation)

    def _auth(self, provider: Provider, action: AuthAction, method: AuthMethod | None, seconds: float,
              include_identity: bool = False) -> AuthSession:
        if not isinstance(provider, str) or provider not in _protocol_tables.PROVIDERS:
            raise ValueError(_protocol_tables.INPUT_MESSAGES["auth_provider"])
        try:
            _deadline(seconds)
        except WireError as error:
            raise ValueError(error.message) from None
        return AuthSession(self._core, provider, action, method, seconds, self._executables.get(provider),
                           include_identity, self._wishes)

    @asynccontextmanager
    async def start_sign_in(
        self, provider: Provider, *, method: AuthMethod, deadline_seconds: float = 900,
    ) -> AsyncIterator[AuthSession]:
        """Start sign-in and cancel any pending attempt on context exit.

        Codex device-code sign-in must be enabled in ChatGPT Settings > Security
        (device code authorization). The library cannot enable it.
        """
        if not isinstance(method, str) or method not in _protocol_tables.AUTH_METHODS:
            raise ValueError(_protocol_tables.INPUT_MESSAGES["auth_method"])
        session = self._auth(provider, "sign_in", method, deadline_seconds)
        try:
            yield session
        finally:
            await session.cancel()

    async def _auth_once(self, provider: Provider, action: AuthAction, seconds: float,
                         include_identity: bool = False) -> AuthResult:
        session = self._auth(provider, action, None, seconds, include_identity)
        try:
            return await session.wait()
        finally:
            await session.cancel()

    async def auth_status(
        self, provider: Provider, *, include_identity: bool = False, deadline_seconds: float = 15,
    ) -> AuthResult:
        """Read account and subscription eligibility without refreshing credentials.

        `include_identity=True` also asks for `account_email` of a verified plan account.
        The address is personal data: it is in no `repr`, but your code must keep it safe.
        """
        if not isinstance(include_identity, bool):
            raise TypeError(_protocol_tables.INPUT_MESSAGES["include_identity"])
        return await self._auth_once(provider, "status", deadline_seconds, include_identity)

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

    async def self_test(
        self, provider: Provider, *, features: Iterable[SelfTestFeature], max_prompts: int,
        model: str | None = None, model_literal: bool = False, effort: str | None = None,
        deadline_seconds: float = 180,
    ) -> SelfTestReport:
        """Test with short fixed prompts whether `features` work here. They cost usage of
        the plan; none is sent if more than `max_prompts` are needed."""
        return await self._maintain(SelfTestOperation(
            provider, features, max_prompts, deadline_seconds, model, model_literal, effort,
            self._executables.get(provider),
        ))

    async def _maintain(self, operation: InstallOperation | UpdateOperation | SelfTestOperation | _chats.ChatOperation):
        """Run one operation without events and settle its core when cancelled."""
        transport = self._carry(operation)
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
        transport = self._carry(operation)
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

    def _launcher_of(self, provider: object) -> tuple[str, ...] | None:
        """The app's launcher of `provider`; none for one that is no text, which
        the core refuses."""
        return self._executables.get(provider) if isinstance(provider, str) else None

    @asynccontextmanager
    async def start(self, request: RunRequest) -> AsyncIterator[Session]:
        """Start one run and clean it up when leaving the context."""
        request = snapshot(request, RunRequest)
        session = Session(request, self._launcher_of(request.provider), _core=self._core, _ask_first=False,
                          _wishes=self._wishes)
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
        request = snapshot(request, SessionRequest)
        session = AssistantSession(self._core, request, self._launcher_of(request.provider), self._wishes)
        await session._open()
        return session
