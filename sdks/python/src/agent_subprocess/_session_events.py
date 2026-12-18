"""Public interactive session events and outcomes."""

from dataclasses import dataclass, field
from typing import Any, Literal

from ._models import Provider, _restore_slots


@dataclass(frozen=True, slots=True)
class SessionFailure:
    """An interactive failure with an optional protocol reason."""

    code: str
    message: str = field(repr=False)
    reason: str | None = None
    tool: str | None = None
    remedy: str | None = None

    __setstate__ = _restore_slots


class SessionError(Exception):
    """A session command that could not receive a core command result."""

    def __init__(self, failure: SessionFailure):
        """Expose the failure without putting its message in exception text."""
        super().__init__(failure.code)
        self.failure = failure

    @property
    def code(self) -> str:
        """Return the stable error code."""
        return self.failure.code

    @property
    def reason(self) -> str | None:
        """Return the optional error reason."""
        return self.failure.reason

    @property
    def tool(self) -> str | None:
        """Return the native tool or setting involved in the refusal."""
        return self.failure.tool

    @property
    def remedy(self) -> str | None:
        """Return how the caller can address the refusal."""
        return self.failure.remedy


@dataclass(frozen=True, slots=True)
class SessionResult:
    """The terminal status and any native session ID available for resume."""

    session_ref: str = field(repr=False)
    provider: Provider
    status: str
    error: SessionFailure | None
    native_session_id: str | None = field(repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionEvent:
    """Common event metadata. Local notices and the terminal event have no sequence."""

    session_ref: str = field(repr=False)
    provider: Provider
    sequence: int | None
    turn_id: str | None = field(repr=False)
    kind: str


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionState(SessionEvent):
    """The session's native identity and last reported settings."""

    kind: Literal["session"] = field(default="session", init=False)
    state: str
    approval_mode: str
    native_session_id: str | None = field(repr=False)
    model: str | None = field(repr=False)
    cwd: str = field(repr=False)
    title: str | None = field(repr=False)
    title_source: str


@dataclass(frozen=True, slots=True, kw_only=True)
class TurnStarted(SessionEvent):
    """A turn dispatched for the identified send command."""

    kind: Literal["turn_started"] = field(default="turn_started", init=False)
    command_id: str = field(repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class AnswerDelta(SessionEvent):
    """An incremental update to the current answer."""

    kind: Literal["answer_delta"] = field(default="answer_delta", init=False)
    text: str = field(repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class AnswerSnapshot(SessionEvent):
    """The accumulated answer at a completed message boundary."""

    kind: Literal["answer_snapshot"] = field(default="answer_snapshot", init=False)
    text: str = field(repr=False)
    truncated: bool = False


@dataclass(frozen=True, slots=True, kw_only=True)
class ToolCall(SessionEvent):
    """A tool call's progress and any available action or execution details."""

    kind: Literal["tool_call"] = field(default="tool_call", init=False)
    call_id: str = field(repr=False)
    tool: str = field(repr=False)
    category: str
    status: str
    input: Any = field(default=None, repr=False)
    paths: tuple[str, ...] = field(default=(), repr=False)
    command: str | None = field(default=None, repr=False)
    cwd: str | None = field(default=None, repr=False)
    output: str | None = field(default=None, repr=False)
    exit_code: int | None = None
    diff: str | None = field(default=None, repr=False)
    parent_call_id: str | None = field(default=None, repr=False)
    truncated: bool = False


@dataclass(frozen=True, slots=True, kw_only=True)
class ApprovalRequest(SessionEvent):
    """A pending human decision and the structured action it would authorize."""

    kind: Literal["approval_request"] = field(default="approval_request", init=False)
    request_id: str = field(repr=False)
    approval_kind: str
    decisions: tuple[str, ...]
    preview_complete: bool
    action: dict[str, Any] = field(repr=False)
    call_id: str | None = field(default=None, repr=False)
    truncated: bool = False


@dataclass(frozen=True, slots=True, kw_only=True)
class ApprovalResolved(SessionEvent):
    """A request that has left the set of pending human decisions."""

    kind: Literal["approval_resolved"] = field(default="approval_resolved", init=False)
    request_id: str = field(repr=False)
    reason: str
    decision: str | None


@dataclass(frozen=True, slots=True, kw_only=True)
class ApprovalReviewStarted(SessionEvent):
    """An automated approval review in progress."""

    kind: Literal["approval_review_started"] = field(default="approval_review_started", init=False)
    review_id: str = field(repr=False)
    call_id: str | None = field(default=None, repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class ApprovalReviewCompleted(SessionEvent):
    """The verdict of an automated approval review."""

    kind: Literal["approval_review_completed"] = field(default="approval_review_completed", init=False)
    review_id: str = field(repr=False)
    call_id: str | None = field(default=None, repr=False)
    status: str


@dataclass(frozen=True, slots=True, kw_only=True)
class PlanUpdate(SessionEvent):
    """The current plan entries and their statuses."""

    kind: Literal["plan"] = field(default="plan", init=False)
    entries: tuple[dict[str, str], ...] = field(repr=False)
    truncated: bool = False


@dataclass(frozen=True, slots=True, kw_only=True)
class UsageUpdate(SessionEvent):
    """The token counters the provider reported."""

    kind: Literal["usage"] = field(default="usage", init=False)
    usage: dict[str, int] | None = field(repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class TitleChanged(SessionEvent):
    """A session title and where it came from."""

    kind: Literal["title"] = field(default="title", init=False)
    title: str | None = field(repr=False)
    title_source: str


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionNotice(SessionEvent):
    """A stream, compatibility or cleanup notice, with counts when applicable."""

    kind: Literal["notice"] = field(default="notice", init=False)
    reason: str
    count: int | None = None
    method: str | None = field(default=None, repr=False)
    core_count: int | None = None
    sdk_count: int | None = None
    message: str | None = field(default=None, repr=False)


@dataclass(frozen=True, slots=True, kw_only=True)
class CommandResult(SessionEvent):
    """The core's acceptance or rejection of one SDK command."""

    kind: Literal["command_result"] = field(default="command_result", init=False)
    command_id: str = field(repr=False)
    outcome: str
    error: SessionFailure | None


@dataclass(frozen=True, slots=True, kw_only=True)
class TurnFinished(SessionEvent):
    """The outcome of one turn, with the selected mode on plan acceptance."""

    kind: Literal["turn_finished"] = field(default="turn_finished", init=False)
    outcome: str
    error: SessionFailure | None
    next_mode: str | None = None


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionFinished(SessionEvent):
    """The final event carrying the settled session outcome."""

    kind: Literal["finished"] = field(default="finished", init=False)
    result: SessionResult


_EVENT_TYPES: dict[str, type[SessionEvent]] = {
    cls.__dataclass_fields__["kind"].default: cls for cls in (
        SessionState, TurnStarted, AnswerDelta, AnswerSnapshot, ToolCall, ApprovalRequest,
        ApprovalResolved, ApprovalReviewStarted, ApprovalReviewCompleted, PlanUpdate,
        UsageUpdate, TitleChanged, SessionNotice, CommandResult, TurnFinished,
    )
}


def public_event(frame: dict[str, Any]) -> SessionEvent:
    """Build the public type from a validated event or a local queue notice."""
    kind = frame["kind"]
    data = frame["data"].copy()
    if data.get("error") is not None:
        data["error"] = SessionFailure(**data["error"])
    for key in ("paths", "decisions", "entries"):
        if key in data:
            data[key] = tuple(data[key])
    if kind == "approval_request":
        data["approval_kind"] = data.pop("kind")
    return _EVENT_TYPES[kind](
        session_ref=frame["session_ref"], provider=frame["provider"],
        sequence=frame["sequence"], turn_id=frame["turn_id"], **data,
    )
