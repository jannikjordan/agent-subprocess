"""One interactive session handle for all provider adapters."""

import asyncio
import json
from collections import deque
from collections.abc import AsyncIterator, Mapping
from typing import Any
from uuid import uuid4

from ._core import CoreLocation, CoreTransport, SessionOperation
from ._models import SessionRequest
from ._protocol_tables import CONTROL_RESERVE_BYTES, SESSION_QUEUE_FRAMES
from ._session_events import (
    CommandResult,
    SessionError,
    SessionEvent,
    SessionFailure,
    SessionFinished,
    SessionResult,
    public_event,
)
from ._session_queue import SessionQueue, CreditedSessionQueue
from ._session_wire import check_permission_modes, encode_command, mode_acknowledgement
from ._wire import Finished, WireError, _bad_frame

_CLOSING = SessionFailure("session_closing", "The session is closing or has closed.")
_Outcome = CommandResult | SessionFailure


class _ReceiptDispatcher:
    """Register bounded commands and serialize writes independently of receipts."""

    def __init__(self, transport: CoreTransport):
        self._transport = transport
        self._pending: dict[str, asyncio.Future[_Outcome]] = {}
        self._sizes: dict[str, int] = {}
        self._bytes = 0
        self._queued: deque[tuple[str, bytes]] = deque()
        self._sent: set[str] = set()
        self._writer: asyncio.Task[None] | None = None
        self._failure: SessionFailure | None = None
        self._closing = False
        self._capacity = asyncio.Event()
        self._credit: bytes | None = None
        self._barrier = False
        self._close_ids: set[str] = set()

    def __bool__(self) -> bool:
        return bool(self._pending)

    @property
    def stopped(self) -> bool:
        """Whether receipt loss has ended dispatch and public buffering must drain."""
        return self._failure is not None

    async def register(
        self, command_id: str, frame: bytes, *, closing: bool = False,
    ) -> asyncio.Future[_Outcome]:
        """Await admission outside the reader, then register before scheduling I/O."""
        pending: asyncio.Future[_Outcome] = asyncio.get_running_loop().create_future()
        if len(frame) > CONTROL_RESERVE_BYTES:
            pending.set_result(SessionFailure("invalid_request", "The session command is too large."))
            return pending
        while True:
            failure = self._failure or (_CLOSING if self._closing and not closing else None)
            if failure is not None:
                pending.set_result(failure)
                return pending
            if len(self._pending) < SESSION_QUEUE_FRAMES and self._bytes + len(frame) <= CONTROL_RESERVE_BYTES:
                break
            self._capacity.clear()
            await self._capacity.wait()
        self._pending[command_id] = pending
        self._sizes[command_id] = len(frame)
        self._bytes += len(frame)
        if closing:
            self._close_ids.add(command_id)
        self._queued.append((command_id, frame))
        self._transport.flow_changed()
        if self._writer is None:
            self._writer = asyncio.create_task(self._write_commands())
        return pending

    def acknowledge(self, session_ref: str, through: int) -> None:
        """Coalesce consumption into a single unsent acknowledgement."""
        if self._barrier or self._failure is not None:
            return
        self._credit = json.dumps({"type":"event_credit", "session_ref":session_ref, "through":through},
                                  separators=(",", ":")).encode() + b"\n"
        if self._writer is None:
            self._writer = asyncio.create_task(self._write_commands())

    def commands_done(self, failure: SessionFailure) -> None:
        """Retire unadmitted waiters and pending credit after the barrier."""
        self._barrier = True
        self._credit = None
        self.finish(failure)

    async def _write_commands(self) -> None:
        try:
            while self._queued or self._credit is not None:
                if not await self._transport.session_writable():
                    await self._transport.result()
                    return
                if self._failure is not None:
                    return
                if self._credit is not None:
                    credit, self._credit = self._credit, None
                    self._transport.write_frame(credit)
                if self._queued:
                    command_id, frame = self._queued.popleft()
                    self._sent.add(command_id)
                    record = getattr(self._transport, "session_command_sent", None)
                    if record is not None:
                        record(command_id, command_id in self._close_ids)
                    self._transport.write_frame(frame)
        except (OSError, RuntimeError, WireError) as failure:
            error = failure if isinstance(failure, WireError) else WireError("core_error", "The session command could not be written.")
            self.finish(SessionFailure(error.code, error.message))
            self._transport.session_failed(error)
        finally:
            self._writer = None

    def discard_queued(self, failure: SessionFailure) -> None:
        """Withdraw commands which have not reached the writer when close wins."""
        self._closing = True
        self._capacity.set()
        while self._queued:
            command_id, _ = self._queued.popleft()
            self._bytes -= self._sizes.pop(command_id)
            self._pending.pop(command_id).set_result(failure)

    def consume(self, result: CommandResult) -> None:
        """Settle a receipt before its public event can encounter backpressure."""
        command_id = result.command_id
        if command_id not in self._sent:
            raise _bad_frame("The core sent a command result without a submitted command.")
        self._sent.remove(command_id)
        self._bytes -= self._sizes.pop(command_id)
        self._pending.pop(command_id).set_result(result)
        self._capacity.set()

    def finish(self, failure: SessionFailure) -> None:
        """Release all reservations and settle even abandoned receipt waiters."""
        self._failure = failure
        self._capacity.set()
        for pending in self._pending.values():
            pending.set_result(failure)
        self._pending.clear()
        self._sizes.clear()
        self._sent.clear()
        self._queued.clear()
        self._bytes = 0
        if self._writer is not None and self._writer is not asyncio.current_task():
            self._writer.cancel()


async def offer_session_event(transport, queue, receipts, frame, size, *, awaiting_result=False, settled_result=False):
    """Share cancellation-aware admission and counted terminal draining."""
    def offer():
        if transport.session_cancelled or (receipts.stopped and not receipts._barrier):
            queue.begin_cancel()
        return queue.offer(frame, size, awaiting_result=awaiting_result, settled_result=settled_result)
    await transport.session_offer(offer)


class AssistantSession:
    """An interactive session with one ordered event stream and many turns."""

    def __init__(
        self, core: CoreLocation, request: SessionRequest, executable: tuple[str, ...] | None,
    ):
        from ._models import RunSettingError
        from ._run_rules import native_tool_failure, native_tool_selection

        try:
            tools = native_tool_selection(request.native_tools)
        except RunSettingError as error:
            raise SessionError(SessionFailure(error.code, error.message, error.reason, error.tool, error.remedy)) from None
        if tools:
            failed = native_tool_failure(request.provider, tools[0], configured=True, resume=False)
            assert failed is not None
            raise SessionError(SessionFailure(*failed))
        from ._approval_policy import check
        failed = check(request.approval_policy, operation="interactive", provider=request.provider,
                       mode=request.approval_mode, retention="resume" if request.resume_session_id else request.session)
        if failed:
            raise SessionError(SessionFailure(*failed))
        self._policy = request.approval_policy
        self._policy_tasks: set[asyncio.Task] = set()
        self._ref = uuid4().hex
        self._provider = request.provider
        self._features: tuple[str, ...] = ()
        self._queue = SessionQueue(self._ref, self._provider)
        self._available = asyncio.Event()
        self._consumer = False
        self._approvals: set[str] = set()
        self._close: asyncio.Task[_Outcome] | None = None
        self._finished: SessionResult | None = None
        self._transport = CoreTransport(
            core, SessionOperation(self._ref, request, executable), lambda frame: None,
            on_settled=self._settle, session_sink=self._on_frame,
            session_negotiate=self._negotiate,
            session_can_read=lambda: self._queue.can_read(awaiting_result=self._policy is not None or bool(self._receipts) or bool(self._approvals)),
        )
        self._receipts = _ReceiptDispatcher(self._transport)

    def _negotiate(self, credited: bool) -> None:
        if credited:
            self._queue = CreditedSessionQueue(self._ref, self._provider)

    async def _open(self) -> None:
        try:
            hello = await self._transport.session_opened()
        except asyncio.CancelledError:
            self._transport.cancel()
            await self._transport.result()
            raise
        if hello is not None:
            self._features = hello.features

    async def events(self) -> AsyncIterator[SessionEvent]:
        """Read the session stream through its one terminal event."""
        if self._consumer:
            raise RuntimeError("An assistant session supports one event iterator.")
        self._consumer = True
        while True:
            frame = self._queue.pop()
            if frame is not None:
                self._transport.session_progress()
                if isinstance(self._queue, CreditedSessionQueue) and self._queue.consumed is not None:
                    through, self._queue.consumed = self._queue.consumed, None
                    self._receipts.acknowledge(self._ref, through)
                yield public_event(frame)
            elif self._finished is not None:
                yield SessionFinished(
                    session_ref=self._ref, provider=self._provider, sequence=None,
                    turn_id=None, result=self._finished,
                )
                return
            else:
                self._available.clear()
                await self._available.wait()

    async def send(self, text: str) -> CommandResult:
        """Submit a message for a new turn."""
        return await self._command("send", text=text)

    async def reply(
        self, request_id: str, decision: str, message: str | None = None,
        answers: Mapping[str, str] | None = None, next_mode: str | None = None,
    ) -> CommandResult:
        """Reply to the core-issued ID of a pending human approval."""
        if self._policy is not None:
            raise SessionError(SessionFailure("invalid_request", "Manual replies are unavailable while approval_policy is active."))
        return await self._command("approval_reply", request_id=request_id, decision=decision, **{
            key: value for key, value in {
                "message": message,
                "answers": answers if not isinstance(answers, Mapping) else dict(answers),
                "next_mode": next_mode,
            }.items() if value is not None
        })

    async def interrupt(self) -> CommandResult:
        """Request interruption and await the core's acknowledgement."""
        return await self._command("interrupt")

    async def set_approval_mode(
        self, mode: str, *, acknowledge_unrestricted: bool = False,
    ) -> CommandResult:
        """Request a mode switch between turns, with fresh consent for full access."""
        self._check_open()
        try:
            acknowledgement = mode_acknowledgement(mode, acknowledge_unrestricted)
        except WireError as error:
            raise SessionError(SessionFailure(error.code, error.message)) from None
        return await self._command("set_mode", approval_mode=mode, **acknowledgement)

    async def set_title(self, title: str) -> CommandResult:
        """Request a change to the native session's title."""
        return await self._command("set_title", title=title)

    async def close(self) -> CommandResult:
        """Close the session, await cleanup and return the core's command result."""
        if self._close is not None and self._finished is not None:
            raise SessionError(_CLOSING)
        if self._close is None and isinstance(self._queue, CreditedSessionQueue) and self._receipts._barrier:
            self._queue.begin_cancel()
            self._transport.start_session_close()
            await self._transport.result()
            raise SessionError(self._finished.error if self._finished and self._finished.error else _CLOSING)
        if self._close is None:
            self._check_open()
            command_id = uuid4().hex
            self._receipts.discard_queued(_CLOSING)
            self._queue.begin_close(command_id)
            self._transport.start_session_close()
            self._close = asyncio.create_task(self._finish_close(command_id))
        return self._require_result(await asyncio.shield(self._close))

    async def __aenter__(self) -> "AssistantSession":
        """Return the opened session."""
        return self

    async def __aexit__(self, exc_type, exc_value, traceback) -> None:
        """Close the session on scope exit and drain it on task cancellation."""
        try:
            if isinstance(exc_value, asyncio.CancelledError):
                await self._cancel_and_settle()
            elif self._finished is None:
                await self.close()
        except asyncio.CancelledError:
            await self._cancel_and_settle()
            raise
        except SessionError:
            if exc_value is None:
                raise

    async def _cancel_and_settle(self) -> None:
        self._transport.cancel()
        while self._finished is None:
            try:
                await self._transport.result()
            except asyncio.CancelledError:
                continue

    def _check_open(self) -> None:
        if self._close is not None:
            raise SessionError(_CLOSING)
        if self._finished is not None:
            raise SessionError(self._finished.error or _CLOSING)
        if self._receipts.stopped:
            raise SessionError(self._receipts._failure or _CLOSING)

    @staticmethod
    def _require_result(outcome: _Outcome) -> CommandResult:
        if isinstance(outcome, SessionFailure):
            raise SessionError(outcome)
        return outcome

    async def _command(self, kind: str, **data: Any) -> CommandResult:
        self._check_open()
        command_id = uuid4().hex
        try:
            frame = encode_command(kind, command_id, **data)
            if kind == "set_mode":
                check_permission_modes(data["approval_mode"], self._features)
        except WireError as error:
            raise SessionError(SessionFailure(error.code, error.message)) from None
        return self._require_result(await self._submit(command_id, frame))

    async def _finish_close(self, command_id: str) -> _Outcome:
        outcome = await self._submit(command_id, encode_command("close", command_id), closing=True)
        await self._transport.result()
        return outcome

    async def _submit(self, command_id: str, frame: bytes, *, closing: bool = False) -> _Outcome:
        if self._close is not None and not closing:
            return _CLOSING
        pending = await self._receipts.register(command_id, frame, closing=closing)
        outcome = await asyncio.shield(pending)
        self._transport.session_progress()
        return outcome

    async def _on_frame(self, frame: dict[str, Any], size: int) -> None:
        if frame["type"] == "commands_done":
            assert isinstance(self._queue, CreditedSessionQueue)
            self._queue.commands_done()
            self._fail_pending(SessionFailure(frame["error_code"], "The session has ended.") if frame["error_code"] else _CLOSING)
            self._receipts.commands_done(self._receipts._failure or _CLOSING)
            return
        kind = frame["kind"]
        if kind == "approval_request":
            self._approvals.add(frame["data"]["request_id"])
            if len(self._approvals) > SESSION_QUEUE_FRAMES:
                raise WireError("consumer_stalled", "The session approval reserve is exhausted.")
            if self._policy is not None and not self._receipts._barrier:
                if len(self._policy_tasks) >= SESSION_QUEUE_FRAMES:
                    raise WireError("consumer_stalled", "The session policy reserve is exhausted.")
                task = asyncio.create_task(self._apply_policy(frame["data"]))
                self._policy_tasks.add(task)
                task.add_done_callback(self._policy_tasks.discard)
        elif kind == "approval_resolved":
            self._approvals.discard(frame["data"]["request_id"])
        settled = kind == "command_result"
        if settled:
            result = public_event(frame)
            assert isinstance(result, CommandResult)
            self._receipts.consume(result)

        try:
            await offer_session_event(self._transport, self._queue, self._receipts, frame, size,
                awaiting_result=self._policy is not None or bool(self._receipts) or bool(self._approvals),
                settled_result=settled or kind == "approval_resolved")
            self._available.set()
        except WireError as error:
            self._fail_pending(SessionFailure(error.code, error.message))
            raise

    async def _apply_policy(self, data: dict) -> None:
        from ._approval_policy import decision
        choice = decision(self._policy, data)
        try:
            if choice is not None:
                result = await self._command("approval_reply", request_id=data["request_id"], decision=choice)
                if result.outcome != "rejected":
                    return
            result = await self.interrupt()
            if result.outcome == "rejected":
                self._transport.cancel()
        except SessionError:
            self._transport.cancel()

    def _fail_pending(self, failure: SessionFailure) -> None:
        self._receipts.finish(failure)
        for task in self._policy_tasks:
            task.cancel()

    def _settle(self, finished: Finished) -> None:
        result = finished.result
        assert isinstance(result, SessionResult)
        self._finished = result
        self._approvals.clear()
        self._fail_pending(result.error or _CLOSING)
        self._queue.finish()
        self._available.set()
