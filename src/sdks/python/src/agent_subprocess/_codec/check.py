"""The decoders of the core's answers to `check`, `feature_status` and
`local_only_status`."""

from dataclasses import dataclass
from typing import Any

from .. import _protocol_frames as frames
from .._models import FeatureStatus
from .errors import _bad_frame
from .frame_reader import _validate, parse_frame
from .providers import _status_row, _status_rows

#: The `hello` feature of the client's "local only" options and question.
LOCAL_ONLY_FEATURE = "local_only"
#: What an SDK says of a core that cannot take them.


def _answer(line: bytes | bytearray, kind: str, shape: dict, request_id: str, again: bool = False) -> dict:
    """The one answer of this kind to the request with this ID."""
    frame = parse_frame(line, tables={kind: shape})
    if again or frame["type"] != kind:
        raise _bad_frame("The core sent an unexpected or out-of-order frame.")
    _validate(frame, kind, shape)
    if frame["id"] != request_id:
        raise _bad_frame(f"The core sent an invalid {kind} (id).")
    return frame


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
        frame = _answer(line, "checked", frames.CHECKED, self._request_id, again=self._answered)
        self._answered = True
        return Checked(frame["refusal"], frame["control_lane"])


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
        frame = _answer(line, "status", frames.STATUS, self._request_id)
        rows = [_status_row(row) for row in frame["features"]]
        if frame["refusal"] is None:
            return Reported(None, _status_rows(rows))
        if rows:  # a refusal answers instead of the rows
            raise _bad_frame("The core sent an invalid status (features).")
        return Reported(frame["refusal"], ())


@dataclass(frozen=True, slots=True)
class LocalOnlyAnswer:
    """The core's answer to a `local_only_status` frame, already checked."""

    on: bool
    source: str | None
    error: dict[str, Any] | None
    functions: tuple[dict[str, Any], ...]


class LocalOnlyFrames:
    """The decoder of the one answer to a `local_only_status` frame."""

    def __init__(self, request_id: str):
        self._request_id = request_id

    def accept(self, line: bytes | bytearray) -> LocalOnlyAnswer:
        frame = _answer(line, "local_only", frames.LOCAL_ONLY, self._request_id)
        return LocalOnlyAnswer(frame["on"], frame["source"], frame["error"], tuple(frame["functions"]))
