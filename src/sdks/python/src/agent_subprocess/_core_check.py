"""The `check` stage of a `CoreTransport`: the core is asked, then the payload is encoded.

A request is written only after the core answered `checked` with no refusal, on
a payload encoded away from the loop and from the core's owner thread.
"""

import asyncio
import logging
import threading
import weakref
from contextvars import copy_context
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any

from ._core_decide import _INTERNAL, Decision
from ._core_operations import SessionOperation
from ._models import FeatureStatus, RunError, RunEvent
from ._protocol_tables import CHECK_RAISE_AS, ERROR_CODES, RUN_ONLY_ERROR_CODES, RUN_VALIDATION_MESSAGES
from ._wire import Field, Finished, Hello, WireError, parse_frame
from ._wire import _STATUS_ROW, _is_list, _status_row, _status_rows
from ._wire import _ClosedMembers, _bad_frame, _is_bool, _is_optional_object, _is_optional_str, _is_str, _one_of, _validate

if TYPE_CHECKING:
    from ._core_operations import RunOperation

_LOG = logging.getLogger("agent_subprocess")


class _ExactMembers(_ClosedMembers):
    """A closed table whose every member may come once."""

    def __init__(self, members: dict[str, Field]):
        super().__init__({name: replace(member, unique=True) for name, member in members.items()})


# The answer to a `check` frame. Closed at every level: nothing is passed over
# when the answer decides whether a request is written.
_REFUSAL = _ExactMembers({
    "raise_as": Field(_one_of(*CHECK_RAISE_AS)),
    "code": Field(_one_of(*(ERROR_CODES | RUN_ONLY_ERROR_CODES))),
    "message": Field(_is_str),
    **{name: Field(_is_optional_str) for name in ("reason", "tool", "remedy")},
})
_CHECKED = _ExactMembers({
    "type": Field(_is_str),
    "id": Field(_is_str),
    "refusal": Field(_is_optional_object, inner=_REFUSAL),
    "control_lane": Field(_is_bool),
})


@dataclass(frozen=True, slots=True)
class Checked:
    """The core's answer to a `check` frame, already checked."""

    refusal: dict[str, Any] | None
    control_lane: bool


class CheckFrames:
    """The decoder between `hello` and the request: one answer, to this request."""

    def __init__(self, request_id: str):
        self._request_id = request_id
        self._answered = False

    def accept(self, line: bytes | bytearray) -> Checked:
        frame = parse_frame(line, tables={"checked": _CHECKED})
        if self._answered or frame["type"] != "checked":
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, "checked", _CHECKED)
        if frame["id"] != self._request_id:
            raise _bad_frame("The core sent an invalid checked (id).")
        self._answered = True
        return Checked(frame["refusal"], frame["control_lane"])


# A status question is refused only as a wrong setting.
_STATUS_REFUSAL = _ExactMembers({**_REFUSAL, "raise_as": Field(_one_of("setting"))})
_STATUS = _ExactMembers({
    "type": Field(_is_str),
    "id": Field(_is_str),
    "refusal": Field(_is_optional_object, inner=_STATUS_REFUSAL),
    "features": Field(_is_list, inner=(_ExactMembers(_STATUS_ROW),)),
})


@dataclass(frozen=True, slots=True)
class Reported:
    """The core's answer to a `feature_status` frame, already checked."""

    refusal: dict[str, Any] | None
    features: tuple[FeatureStatus, ...]


class StatusFrames:
    """The decoder of the one answer to a `feature_status` frame."""

    def __init__(self, request_id: str):
        self._request_id = request_id

    def accept(self, line: bytes | bytearray) -> Reported:
        frame = parse_frame(line, tables={"status": _STATUS})
        if frame["type"] != "status":
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, "status", _STATUS)
        if frame["id"] != self._request_id:
            raise _bad_frame("The core sent an invalid status (id).")
        rows = [_status_row(row) for row in frame["features"]]
        if frame["refusal"] is None:
            return Reported(None, _status_rows(rows))
        if rows:  # a refusal answers instead of the rows
            raise _bad_frame("The core sent an invalid status (features).")
        return Reported(frame["refusal"], ())


def _encode_payload(transport: weakref.ref, operation: "RunOperation", host_cwd: str | OSError | None,
                    loop: asyncio.AbstractEventLoop) -> None:
    """Encode an allowed request away from the loop and the core's owner, so a slow
    or endless payload object delays neither the deadline nor a kill."""
    try:
        outcome: object = operation.payload(host_cwd)
    except WireError as error:
        outcome = error.run_error()
    except BaseException as error:
        _LOG.error("Encoding the request failed: %s.", type(error).__name__)
        outcome = RunError("core_error", _INTERNAL)
    owner = transport()
    if owner is not None and not loop.is_closed():
        try:
            loop.call_soon_threadsafe(owner._payload_encoded, outcome)
        except RuntimeError:
            pass  # the caller closed the loop meanwhile


class CheckStage:
    """The stage between `hello` and the request, for a `CoreTransport`."""

    def _init_check(self, holding: bool) -> None:
        # The request is not written while the stage holds it: until the answer
        # and the payload are there.
        self._holding = holding
        # Unlike the stage, this ends only with the write: a request can still
        # turn out too large for its frame after the answer.
        self._unsent = holding
        self._undated = False
        self._hello: Hello | None = None
        self._hello_line = b""
        # What the core wrote, and how much of it were the hello and the answer.
        self._heard = self._answer_ends = 0
        self._host_cwd: str | OSError | None = None
        self._answered: asyncio.Future[None] = self._loop.create_future()
        #: The answer of the core to the check, once it came.
        self.answer: Checked | None = None

    def _undated_check(self) -> float:
        """The time of a check whose deadline cannot be used. The core decides
        whether that raises; no request follows either way."""
        self._undated = True
        return self._watchdog_seconds

    def _ask(self, hello: Hello, budget: float) -> None:
        """Write the check, and read what follows with its own decoder."""
        if isinstance(self._operation, SessionOperation) and self._stdin_closed():
            self._failed_session_open()
            return
        self._hello = hello
        self._inbound = CheckFrames(self._operation.request_id)
        self._send_request(budget)

    def _unwanted(self, decision: Decision) -> bool:
        """Whether the core waits for a request that will never come."""
        return (self._holding and self._greeted
                and (decision.deadline_passed or self._facts.cancelled_at is not None))

    async def _routed_delta(self, frame: object, size: int) -> bool:
        """Send the answer text of a run on the control lane through its session sink."""
        if not (isinstance(frame, RunEvent) and frame.kind == "answer_delta" and self._lane):
            return False
        assert self._session_sink is not None
        self._evaluate()
        if not self._settled.done():
            await self._session_sink({"type": "event", "session_ref": frame.run_id, "provider": frame.provider,
                                      "sequence": frame.sequence, "turn_id": None, "kind": frame.kind,
                                      "data": {"text": frame.text}}, size)
        return True

    async def checked(self) -> None:
        """Wait for the answer to the check, or for the operation to settle without one."""
        await asyncio.wait((self._answered, self._settled), return_when=asyncio.FIRST_COMPLETED)

    async def let_go(self) -> None:
        """Wait until the transport is done with its core: every handle closed
        and the core reaped, unless the OS refused the kill."""
        await asyncio.shield(self._unpiped)

    @property
    def _lane(self) -> bool:
        """Whether an allowed run uses the control lane for approvals and commands."""
        if self.answer is not None:
            return self.answer.control_lane
        return False

    def _feed(self, data: bytes) -> None:
        """Take what the core wrote."""
        self._heard += len(data)
        self._stdout.feed_data(data)

    def _on_checked(self, answer: Checked, line: bytes | bytearray) -> None:
        """Act on the answer while the caller still waits for it."""
        self._answer_ends = len(self._hello_line) + len(line) + 2
        self._evaluate()
        if self._settled.done() or self._stdin_closed():
            return  # cancelled or late: the answer changes nothing
        self.answer = answer
        self._answered.set_result(None)
        if answer.refusal is not None:
            refusal = dict(answer.refusal)
            del refusal["raise_as"]
            self._conclude(self._operation.failure(RunError(**refusal)))
        elif self._undated:
            message = RUN_VALIDATION_MESSAGES["deadline"]
            self._conclude(self._operation.failure(RunError("invalid_request", message)))
        else:
            threading.Thread(
                target=copy_context().run,
                args=(_encode_payload, weakref.ref(self), self._operation, self._host_cwd, self._loop),
                name="agent-subprocess-payload", daemon=True,
            ).start()

    def _payload_encoded(self, outcome: object) -> None:
        """Write the encoded request, unless the operation gave up meanwhile."""
        if self._settled.done() or self._stdin_closed():
            return
        budget = self._evaluate().budget
        if budget is None:
            return  # late or cancelled: the decision already gives the core up
        if self._heard > self._answer_ends:  # a core waits for the request in silence
            self._frame_error(_bad_frame("The core sent an unexpected or out-of-order frame."))
            return
        if isinstance(outcome, RunError):
            self._conclude(self._operation.failure(outcome))
            return
        assert isinstance(outcome, tuple) and self._hello is not None
        self._request, self._inbound = outcome
        try:
            # What the request asks for is compared with the same hello again.
            self._inbound.accept(self._hello_line)
        except WireError as error:
            self._fail_handshake(error.run_error())
            return
        self._holding = False
        self._write_request(self._hello, budget)
        if self._facts.cancelled_at is not None:
            self.cancel()

    def _conclude(self, finished: Finished) -> None:
        """Settle as with a `finished` frame and close stdin."""
        self._facts.finished = finished
        self._evaluate()
        if self._settled.done() and self._settled.result() is finished:
            # The result is final; stdin goes, and the watchdog guards the rest.
            self._give_up_stdin()
            self._evaluate()
            self._sink(finished)
