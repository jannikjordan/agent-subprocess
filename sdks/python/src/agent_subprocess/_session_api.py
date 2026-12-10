"""One interactive session handle for all provider adapters."""

import asyncio
from collections.abc import AsyncIterator, Mapping
from pathlib import Path
from typing import Any
from uuid import uuid4

from ._core import CoreTransport, SessionOperation
from ._models import SessionRequest
from ._session_events import (
    CommandResult,
    SessionError,
    SessionEvent,
    SessionFailure,
    SessionFinished,
    SessionResult,
    public_event,
)
from ._session_queue import SessionQueue
from ._session_wire import check_permission_modes, encode_command, mode_acknowledgement
from ._wire import Finished, WireError, _bad_frame

_CLOSING = SessionFailure("session_closing", "The session is closing or has closed.")
_Outcome = CommandResult | SessionFailure


class AssistantSession:
    """An interactive session with one ordered event stream and many turns."""

    def __init__(
        self, core: Path, request: SessionRequest, executable: tuple[str, ...] | None,
    ):
        self._ref = uuid4().hex
        self._provider = request.provider
        self._features: tuple[str, ...] = ()
        self._queue = SessionQueue(self._ref, self._provider)
        self._available = asyncio.Event()
        self._consumer = False
        self._pending: dict[str, asyncio.Future[_Outcome]] = {}
        self._close: asyncio.Task[_Outcome] | None = None
        self._finished: SessionResult | None = None
        self._transport = CoreTransport(
            core, SessionOperation(self._ref, request, executable), lambda frame: None,
            on_settled=self._settle, session_sink=self._on_frame,
            session_can_read=lambda: self._queue.can_read(awaiting_result=bool(self._pending)),
        )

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
                self._transport.flow_changed()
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
        if self._close is None:
            self._check_open()
            command_id = uuid4().hex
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
        if not await self._transport.session_writable():
            await self._transport.result()
            assert self._finished is not None
            return self._finished.error or _CLOSING
        if self._close is not None and not closing:
            return _CLOSING
        # The writable check, registration and write run together on this loop.
        pending: asyncio.Future[_Outcome] = asyncio.get_running_loop().create_future()
        self._pending[command_id] = pending
        self._transport.flow_changed()
        self._transport.write_frame(frame)
        return await asyncio.shield(pending)

    async def _on_frame(self, frame: dict[str, Any], size: int) -> None:
        settled = frame["kind"] == "command_result"
        if settled:
            result = public_event(frame)
            assert isinstance(result, CommandResult)
            pending = self._pending.pop(result.command_id, None)
            if pending is None:
                raise _bad_frame("The core sent a command result without a pending command.")
            pending.set_result(result)

        def offer() -> bool:
            if self._transport.session_cancelled:
                self._queue.begin_cancel()
            if self._queue.offer(frame, size, awaiting_result=bool(self._pending), settled_result=settled):
                self._available.set()
                return True
            return False

        try:
            await self._transport.session_offer(offer)
        except WireError as error:
            self._fail_pending(SessionFailure(error.code, error.message))
            raise

    def _fail_pending(self, failure: SessionFailure) -> None:
        for pending in self._pending.values():
            pending.set_result(failure)
        self._pending.clear()

    def _settle(self, finished: Finished) -> None:
        result = finished.result
        assert isinstance(result, SessionResult)
        self._finished = result
        self._fail_pending(result.error or _CLOSING)
        self._queue.finish()
        self._available.set()
