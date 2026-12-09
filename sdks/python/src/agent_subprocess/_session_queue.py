"""Private event buffer for the interactive session transport."""

from collections import deque
from typing import Any

from ._models import Provider
from ._protocol_tables import CONTROL_RESERVE_BYTES, DROPPABLE, SESSION_QUEUE_FRAMES
from ._wire import WireError, _bad_frame

_Event = dict[str, Any]
_PROTECTED = {"command_result", "turn_finished"}


def _droppable(event: _Event) -> bool:
    kind = event["kind"]
    return (kind, None) in DROPPABLE or (kind, event["data"].get("status")) in DROPPABLE


class SessionQueue:
    """Keep wire order while a consumer or an awaited command blocks.

    The transport passes already validated events and their wire sizes
    including the newline. It settles matching commands on receipt before
    offering their events, and passes whether a result was awaited as the
    frame was read. A consumer_stalled error tells it to close stdin and
    drain under the watchdog.
    """

    def __init__(
        self,
        session_ref: str,
        provider: Provider,
        *,
        frames: int = SESSION_QUEUE_FRAMES,
        reserve_bytes: int = CONTROL_RESERVE_BYTES,
    ):
        self._session_ref = session_ref
        self._provider = provider
        self._frames = frames
        self._reserve_limit = reserve_bytes
        self._ready: deque[_Event] = deque()
        self._reserve: deque[tuple[_Event, int]] = deque()
        self._reserve_bytes = 0
        self._truncated: set[str] = set()
        self._turn_notice: _Event | None = None
        self._close_id: str | None = None
        self._close_ack = False
        self._core_discarded = 0
        self._sdk_discarded = 0
        self._finished = False

    def begin_close(self, command_id: str) -> None:
        """Switch to close draining when the transport writes close."""
        self._close_id = command_id

    def can_read(self, *, awaiting_result: bool = False) -> bool:
        """Whether the transport may read one more frame from stdout."""
        if self._finished:
            return False
        return (
            awaiting_result or self._close_id is not None
            or len(self._ready) < self._frames
            or (not self._reserve and any(map(_droppable, self._ready)))
        )

    def offer(self, event: _Event, wire_bytes: int, *, awaiting_result: bool = False) -> bool:
        """Queue or account for an event, returning false for backpressure."""
        if not self.can_read(awaiting_result=awaiting_result):
            return False
        kind, data, turn_id = event["kind"], event["data"], event["turn_id"]
        closing = self._close_id is not None
        if closing:
            if kind == "command_result" and data["command_id"] == self._close_id:
                self._close_ack = True
            if kind == "notice" and data["reason"] == "events_discarded":
                self._core_discarded += data["count"]
                return True
        elif _droppable(event) and turn_id in self._truncated:
            return True

        if len(self._ready) < self._frames:
            self._ready.append(event)
        elif closing or awaiting_result:
            self._offer_control(event, wire_bytes)
        else:
            self._offer_overflow(event)
        return True

    def _offer_control(self, event: _Event, wire_bytes: int) -> None:
        if (
            len(self._reserve) < self._frames
            and self._reserve_bytes + wire_bytes <= self._reserve_limit
        ):
            self._reserve.append((event, wire_bytes))
            self._reserve_bytes += wire_bytes
        elif self._close_ack or (self._close_id is not None and event["kind"] not in _PROTECTED):
            self._sdk_discarded += 1
            if event["kind"] == "turn_finished":
                self._truncated.discard(event["turn_id"])
        else:
            raise WireError("consumer_stalled", "The session consumer did not drain events.")

    def _offer_overflow(self, event: _Event) -> None:
        dropped = event
        index = None
        if not _droppable(event):
            # can_read guaranteed a droppable event when the ordinary lane filled.
            index = next(index for index, queued in enumerate(self._ready) if _droppable(queued))
            dropped = self._ready[index]
        turn_id = dropped["turn_id"]
        # Older truncated turns each have a queued terminal. Only one turn
        # can still be open, even if the core keeps sending droppable frames.
        if turn_id not in self._truncated and len(self._truncated) >= 2 * self._frames + 1:
            raise _bad_frame("The core sent overlapping truncated turns.")
        self._truncated.add(turn_id)
        if index is not None:
            del self._ready[index]
            self._ready.append(event)

    def finish(self) -> None:
        """Seal the queue after transport settlement, preserving queued events."""
        self._finished = True

    def pop(self) -> _Event | None:
        """Take the next event, or None when no event is currently available."""
        if self._turn_notice is not None:
            notice, self._turn_notice = self._turn_notice, None
            return notice
        if self._ready:
            event = self._ready.popleft()
            if self._reserve:
                tail, size = self._reserve.popleft()
                self._reserve_bytes -= size
                self._ready.append(tail)
            if event["kind"] == "turn_finished" and event["turn_id"] in self._truncated:
                self._truncated.remove(event["turn_id"])
                self._turn_notice = self._notice("stream_truncated", event["turn_id"])
            return event
        if self._finished and (self._core_discarded or self._sdk_discarded):
            core, sdk = self._core_discarded, self._sdk_discarded
            self._core_discarded = self._sdk_discarded = 0
            return self._notice("events_discarded", None, count=core + sdk, core_count=core, sdk_count=sdk)
        return None

    def _notice(self, reason: str, turn_id: str | None, **data: int) -> _Event:
        return {
            "type": "session_event",
            "session_ref": self._session_ref,
            "provider": self._provider,
            "sequence": None,  # Local notices never consume a wire sequence number.
            "kind": "notice",
            "turn_id": turn_id,
            "data": {"reason": reason, **data},
        }
