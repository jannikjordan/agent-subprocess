"""Private event buffer for the interactive session transport."""

from collections import deque
from typing import Any

from ._models import Provider
from ._protocol_tables import (CONTROL_RESERVE_BYTES, DROPPABLE, MAX_COMPACTION_PLACES, PROTECTED_KINDS,
                               SESSION_QUEUE_FRAMES, EVENT_WINDOW_FRAMES, EVENT_WINDOW_BYTES, RECEIPT_FRAMES,
                               RECEIPT_BYTES)
from ._codec.errors import WireError, _bad_frame

_Event = dict[str, Any]
# A stream that can be truncated by itself: a turn, or one execution of a sub-agent in it.
_Stream = tuple[str | None, str | None, int | None]


def _stream(event: _Event) -> _Stream:
    data = event["data"]
    return (event["turn_id"], data.get("agent_id"), data.get("execution"))


def _ends(event: _Event) -> bool:
    """Whether nothing of the event's stream follows it."""
    return event["kind"] == "turn_finished" or (
        event["kind"] == "agent_update" and event["data"]["state"] != "running")


def _droppable(event: _Event) -> bool:
    kind = event["kind"]
    if event.get("type") == "event":
        return False
    return (kind, None) in DROPPABLE or (kind, event["data"].get("status")) in DROPPABLE


class SessionQueue:
    """Keep wire order while a consumer or an awaited command blocks.

    The transport passes already validated events and their wire sizes
    including the newline. It settles matching commands on receipt before
    offering their events. It passes whether this event settled a command
    and whether any results are still awaited. On backpressure it keeps
    the current frame and retries it before reading another. A
    consumer_stalled error tells it to close stdin and drain under the watchdog.
    A settled receipt must fail on exhausted control capacity, even when it
    removed the last waiter, so it cannot block later control frames.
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
        self._truncated: set[_Stream] = set()
        self._turn_notice: _Event | None = None
        self._closing = False
        self._close_id: str | None = None
        self._close_ack = False
        self._core_discarded = 0
        self._sdk_discarded = 0
        self._finished = False
        # Compaction frames of a drain, outside the other bounds.
        self._lane: deque[_Event] = deque()

    def _draining(self) -> bool:
        return self._closing

    def _takes_lane(self, event: _Event) -> bool:
        """While draining, a compaction frame waits in a small lane of its own,
        as large as the core's places, so neither a full queue nor a second
        start stops the drain."""
        if event["kind"] != "compaction" or not self._draining():
            return False
        if len(self._lane) >= MAX_COMPACTION_PLACES:
            raise WireError("consumer_stalled", "The session consumer did not drain events.")
        self._lane.append(event)
        return True

    def _drop_reading(self) -> bool:
        """Discard a waiting context reading, which is optional."""
        for queued in self._ready:
            if queued["kind"] == "context":
                self._ready.remove(queued)
                self._reserve_bytes -= self._refill(self._ready, self._reserve)
                break
        else:
            entry = next((entry for entry in self._reserve if entry[0]["kind"] == "context"), None)
            if entry is None:
                return False
            self._reserve.remove(entry)
            self._reserve_bytes -= entry[1]
        self._sdk_discarded += 1
        return True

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
        if _droppable(event) and _stream(event) in self._truncated:
            return True
        if self._takes_lane(event):
            return True

        control = closing or awaiting_result or settled_result
        while (closing and not _droppable(event) and kind != "context" and len(self._ready) >= self._frames
               and not self._reserve_fits(self._reserve, self._reserve_bytes, wire_bytes) and self._drop_reading()):
            pass
        if len(self._ready) < self._frames or (
            control and not _droppable(event) and self._reserve_fits(self._reserve, self._reserve_bytes, wire_bytes)
        ):
            self._append(event, wire_bytes)
            return True
        if self._offer_overflow(event, wire_bytes):
            return True
        if closing and kind == "session" and self._make_room(wire_bytes):
            self._append(event, wire_bytes)
            return True
        # An identity report is never discarded: it arrives, or the delivery fails.
        # A context reading is optional and never a reason to fail.
        if (kind == "context" and control) or (
                kind != "session" and (self._close_ack or (closing and kind not in PROTECTED_KINDS))):
            self._sdk_discarded += 1
            if _ends(event):
                self._truncated.discard(_stream(event))
            return True
        if control:
            raise WireError("consumer_stalled", "The session consumer did not drain events.")
        return False

    def _reserve_fits(
        self, reserve: deque[tuple[_Event, int]], used_bytes: int, wire_bytes: int,
    ) -> bool:
        return len(reserve) < self._frames and used_bytes + wire_bytes <= self._reserve_limit

    def _make_room(self, wire_bytes: int) -> bool:
        """While draining, discard the newest events that may be lost."""
        def full() -> bool:
            return (len(self._ready) >= self._frames
                    and not self._reserve_fits(self._reserve, self._reserve_bytes, wire_bytes))

        while full():
            for index in range(len(self._reserve) - 1, -1, -1):
                queued, size = self._reserve[index]
                if queued["kind"] not in PROTECTED_KINDS:
                    del self._reserve[index]
                    self._reserve_bytes -= size
                    break
            else:
                for index in range(len(self._ready) - 1, -1, -1):
                    if self._ready[index]["kind"] not in PROTECTED_KINDS:
                        del self._ready[index]
                        self._reserve_bytes -= self._refill(self._ready, self._reserve)
                        break
                else:
                    return False
            self._sdk_discarded += 1
        return True

    def _append(self, event: _Event, wire_bytes: int) -> None:
        if len(self._ready) < self._frames:
            self._ready.append(event)
        else:
            self._reserve.append((event, wire_bytes))
            self._reserve_bytes += wire_bytes

    def _refill(self, ready: deque[_Event], reserve: deque[tuple[_Event, int]]) -> int:
        moved_bytes = 0
        while reserve and len(ready) < self._frames:
            event, size = reserve.popleft()
            moved_bytes += size
            ready.append(event)
        return moved_bytes

    def _offer_overflow(self, event: _Event, wire_bytes: int) -> bool:
        first = next((queued for queued in self._ready if _droppable(queued)), None)
        evict = not _droppable(event)
        if first is None and evict:
            return False
        stream = _stream(first if evict else event)
        if evict:
            # The first droppable frame is the gap. Suppress later updates
            # for its turn in both lanes before promoting any reserved frame.
            def keep(queued: _Event) -> bool:
                return _stream(queued) != stream or not _droppable(queued)

            ready = deque(filter(keep, self._ready))
            reserve = deque(entry for entry in self._reserve if keep(entry[0]))
            used_bytes = sum(size for _, size in reserve) - self._refill(ready, reserve)
            if len(ready) == self._frames and not self._reserve_fits(reserve, used_bytes, wire_bytes):
                return False
        # Older truncated turns each have a queued terminal. Only one turn
        # can still be open, even if the core keeps sending droppable frames.
        if stream not in self._truncated and len(self._truncated) >= 2 * self._frames + 1:
            raise _bad_frame("The core sent overlapping truncated turns.")
        self._truncated.add(stream)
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
        if self._lane and (not self._ready or self._lane[0]["sequence"] < self._ready[0]["sequence"]):
            return self._lane.popleft()
        if self._ready:
            event = self._ready.popleft()
            self._reserve_bytes -= self._refill(self._ready, self._reserve)
            self._note_truncation(event)
            return event
        if self._finished and (self._core_discarded or self._sdk_discarded):
            core, sdk = self._core_discarded, self._sdk_discarded
            self._core_discarded = self._sdk_discarded = 0
            return self._notice("events_discarded", None, count=core + sdk, core_count=core, sdk_count=sdk)
        return None

    def _note_truncation(self, event: _Event) -> None:
        """Queue the notice of a truncated stream behind its end."""
        stream = _stream(event)
        if not _ends(event) or stream not in self._truncated:
            return
        self._truncated.remove(stream)
        turn_id, agent_id, execution = stream
        agent = {} if agent_id is None else {"agent_id": agent_id, "execution": execution}
        self._turn_notice = self._notice("stream_truncated", turn_id, **agent)

    def _notice(self, reason: str, turn_id: str | None, **data: Any) -> _Event:
        return {
            "type": "session_event",
            "session_ref": self._session_ref,
            "provider": self._provider,
            "sequence": None,  # Local notices never consume a wire sequence number.
            "kind": "notice",
            "turn_id": turn_id,
            "data": {"reason": reason, **data},
        }


class CreditedSessionQueue(SessionQueue):
    """One byte-bounded FIFO plus an independently bounded receipt lane."""

    def __init__(self, session_ref: str, provider: Provider, *, frames: int = EVENT_WINDOW_FRAMES,
                 window_bytes: int = EVENT_WINDOW_BYTES):
        super().__init__(session_ref, provider, frames=frames)
        self._window_bytes = window_bytes
        self._fifo: deque[tuple[_Event, int]] = deque()
        self._receipts: deque[_Event] = deque()
        self._used = 0
        self._receipt_count = 0
        self._terminal_drain = False
        self.consumed: int | None = None

    def can_read(self, *, awaiting_result: bool = False) -> bool:
        """Receipt decoding never depends on public event consumption."""
        return not self._finished

    def commands_done(self) -> None:
        """Allow bounded reader backpressure after every receipt has settled."""
        self._terminal_drain = True
        if self._closing:
            self._close_ack = True

    def _draining(self) -> bool:
        return self._closing or self._terminal_drain

    def _drop_reading(self) -> bool:
        entry = next((entry for entry in self._fifo if entry[0]["kind"] == "context"), None)
        if entry is None:
            return False
        self._fifo.remove(entry)
        self._used -= entry[1]
        self._sdk_discarded += 1
        return True

    def _fits(self, size: int) -> bool:
        return len(self._fifo) < self._frames and self._used + size <= self._window_bytes

    def _truncate(self, stream: _Stream) -> None:
        if stream not in self._truncated and len(self._truncated) >= self._frames + 1:
            raise _bad_frame("The core sent overlapping truncated turns.")
        self._truncated.add(stream)
        self._fifo = deque((event, size) for event, size in self._fifo
                           if not (_droppable(event) and _stream(event) == stream))
        self._used = sum(size for _, size in self._fifo)

    def offer(self, event: _Event, wire_bytes: int, *, awaiting_result: bool = False,
              settled_result: bool = False) -> bool:
        """Accept reserved lossless arrivals and evict optional updates first."""
        kind, data, turn_id = event["kind"], event["data"], event["turn_id"]
        if kind == "command_result":
            if self._receipt_count >= RECEIPT_FRAMES or wire_bytes > RECEIPT_BYTES:
                raise _bad_frame("The command receipt reserve is exhausted.")
            self._receipt_count += 1
            self._receipts.append(event)
            if data["command_id"] == self._close_id:
                self._close_ack = True
            return True
        if self._closing and kind == "notice" and data["reason"] == "events_discarded":
            self._core_discarded += data["count"]
            return True
        if _droppable(event) and _stream(event) in self._truncated:
            return True
        if not self._fits(wire_bytes) and _droppable(event):
            self._truncate(_stream(event))
            return True
        if self._takes_lane(event):
            return True
        while not self._fits(wire_bytes):
            if kind == "context" and self._draining():
                self._sdk_discarded += 1
                return True
            if self._draining() and self._drop_reading():
                continue
            victim = next((frame for frame, _ in self._fifo if _droppable(frame)), None)
            if victim is None:
                if self._closing and kind in PROTECTED_KINDS:
                    discard = next((index for index in range(len(self._fifo) - 1, -1, -1)
                                    if self._fifo[index][0]["kind"] not in PROTECTED_KINDS), None)
                    if discard is not None:
                        _, size = self._fifo[discard]
                        del self._fifo[discard]
                        self._used -= size
                        self._sdk_discarded += 1
                        continue
                if kind != "session" and (self._close_ack or (self._closing and kind not in PROTECTED_KINDS)):
                    self._sdk_discarded += 1
                    if _ends(event):
                        self._truncated.discard(_stream(event))
                    return True
                if not self._terminal_drain and not self._closing:
                    raise _bad_frame("The core exceeded its negotiated event window.")
                raise WireError("consumer_stalled", "The session consumer did not drain events.")
            self._truncate(_stream(victim))
        self._fifo.append((event, wire_bytes))
        self._used += wire_bytes
        return True

    def _delivered(self, event: _Event) -> _Event:
        """Return the credit of a delivered event."""
        if not self._terminal_drain and not _droppable(event):
            self.consumed = event["sequence"]
        return event

    def peek(self) -> _Event | None:
        """Inspect the next delivery without returning credit or retiring accounting."""
        if self._turn_notice is not None:
            return self._turn_notice
        heads = [lane[0] for lane in (self._receipts, self._lane) if lane]
        heads += [self._fifo[0][0]] if self._fifo else []
        if heads:
            return min(heads, key=lambda event: event["sequence"])
        if self._finished and (self._core_discarded or self._sdk_discarded):
            return self._notice("events_discarded", None, count=self._core_discarded+self._sdk_discarded,
                core_count=self._core_discarded, sdk_count=self._sdk_discarded)
        return None

    def pop(self) -> _Event | None:
        """Merge lane heads by wire sequence and return credit only on delivery."""
        if self._turn_notice is not None:
            notice, self._turn_notice = self._turn_notice, None
            return notice
        head = self.peek()
        if self._receipts and head is self._receipts[0]:
            return self._receipts.popleft()
        if self._lane and head is self._lane[0]:
            return self._delivered(self._lane.popleft())
        if self._fifo:
            event, size = self._fifo.popleft()
            self._used -= size
            self._note_truncation(event)
            return self._delivered(event)
        return super().pop()
