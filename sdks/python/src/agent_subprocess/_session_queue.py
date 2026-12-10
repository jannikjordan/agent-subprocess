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
    offering their events. It passes whether this event settled a command
    and whether any results are still awaited. On backpressure it keeps
    the current frame and retries it before reading another. A
    consumer_stalled error tells it to close stdin and drain under the watchdog.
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
        self._closing = False
        self._close_id: str | None = None
        self._close_ack = False
        self._core_discarded = 0
        self._sdk_discarded = 0
        self._finished = False

    def begin_close(self, command_id: str) -> None:
        """Switch to close draining when the caller initiates close."""
        self._closing = True
        self._close_id = command_id

    def begin_cancel(self) -> None:
        """Drain on task cancellation without waiting for a close acknowledgement."""
        self._closing = self._close_ack = True

    def can_read(self, *, awaiting_result: bool = False) -> bool:
        """Whether the transport may read one more frame from stdout."""
        if self._finished:
            return False
        return (
            awaiting_result or self._closing
            or len(self._ready) < self._frames
            or any(map(_droppable, self._ready))
        )

    def offer(
        self, event: _Event, wire_bytes: int, *,
        awaiting_result: bool = False, settled_result: bool = False,
    ) -> bool:
        """Queue or account for an event, returning false for backpressure."""
        if self._finished:
            return False
        kind, data, turn_id = event["kind"], event["data"], event["turn_id"]
        closing = self._closing
        if closing:
            if kind == "command_result" and data["command_id"] == self._close_id:
                self._close_ack = True
            if kind == "notice" and data["reason"] == "events_discarded":
                self._core_discarded += data["count"]
                return True
        if _droppable(event) and turn_id in self._truncated:
            return True

        control = closing or awaiting_result or settled_result
        if len(self._ready) < self._frames or (
            control and self._reserve_fits(self._reserve, self._reserve_bytes, wire_bytes)
        ):
            self._append(event, wire_bytes)
            return True
        if (not control or not _droppable(event)) and self._offer_overflow(event, wire_bytes):
            return True
        if closing and (
            kind == "turn_finished" or (kind == "command_result" and data["command_id"] == self._close_id)
        ) and self._offer_close_control(event, wire_bytes):
            return True
        if self._close_ack or (closing and kind not in _PROTECTED):
            self._sdk_discarded += 1
            if kind == "turn_finished":
                self._truncated.discard(turn_id)
            return True
        if closing or awaiting_result:
            raise WireError("consumer_stalled", "The session consumer did not drain events.")
        return False

    def _reserve_fits(
        self, reserve: deque[tuple[_Event, int]], used_bytes: int, wire_bytes: int,
    ) -> bool:
        return len(reserve) < self._frames and used_bytes + wire_bytes <= self._reserve_limit

    def _append(self, event: _Event, wire_bytes: int) -> None:
        if len(self._ready) < self._frames:
            self._ready.append(event)
        else:
            self._reserve.append((event, wire_bytes))
            self._reserve_bytes += wire_bytes

    def _offer_close_control(self, event: _Event, wire_bytes: int) -> bool:
        # A burst of snapshots can fill the reserve before close reaches the
        # core. Keep the final outcomes by discarding the newest queued data.
        reserve = list(self._reserve)
        used, count = self._reserve_bytes, 0
        for index in reversed(range(len(reserve))):
            queued, size = reserve[index]
            if queued["kind"] in _PROTECTED or queued["kind"] == "turn_started":
                continue
            del reserve[index]
            used -= size
            count += 1
            if used + wire_bytes <= self._reserve_limit:
                self._reserve, self._reserve_bytes = deque(reserve), used
                self._sdk_discarded += count
                self._append(event, wire_bytes)
                return True
        return False

    def _refill(self, ready: deque[_Event], reserve: deque[tuple[_Event, int]]) -> int:
        moved_bytes = 0
        while reserve and len(ready) < self._frames:
            event, size = reserve.popleft()
            moved_bytes += size
            ready.append(event)
        return moved_bytes

    def _offer_overflow(self, event: _Event, wire_bytes: int) -> bool:
        first = next((queued for queued in self._ready if _droppable(queued)), None)
        if first is None:
            return False
        evict = not _droppable(event)
        turn_id = (first if evict else event)["turn_id"]
        if evict:
            # The first droppable frame is the gap. Suppress later updates
            # for its turn in both lanes before promoting any reserved frame.
            def keep(queued: _Event) -> bool:
                return queued["turn_id"] != turn_id or not _droppable(queued)

            ready = deque(filter(keep, self._ready))
            reserve = deque(entry for entry in self._reserve if keep(entry[0]))
            used_bytes = sum(size for _, size in reserve) - self._refill(ready, reserve)
            if len(ready) == self._frames and not self._reserve_fits(reserve, used_bytes, wire_bytes):
                return False
        # Older truncated turns each have a queued terminal. Only one turn
        # can still be open, even if the core keeps sending droppable frames.
        if turn_id not in self._truncated and len(self._truncated) >= 2 * self._frames + 1:
            raise _bad_frame("The core sent overlapping truncated turns.")
        self._truncated.add(turn_id)
        if evict:
            self._ready, self._reserve, self._reserve_bytes = ready, reserve, used_bytes
            self._append(event, wire_bytes)
        return True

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
            self._reserve_bytes -= self._refill(self._ready, self._reserve)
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
