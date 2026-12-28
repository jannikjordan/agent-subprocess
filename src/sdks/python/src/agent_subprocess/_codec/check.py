"""The decoders of the core's answers to `check` and `feature_status`."""

from dataclasses import dataclass
from typing import Any

from .. import _protocol_frames as frames
from .._models import FeatureStatus
from .errors import _bad_frame
from .frame_reader import _validate, parse_frame
from .providers import _status_row, _status_rows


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
        frame = parse_frame(line, tables={"checked": frames.CHECKED})
        if self._answered or frame["type"] != "checked":
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, "checked", frames.CHECKED)
        if frame["id"] != self._request_id:
            raise _bad_frame("The core sent an invalid checked (id).")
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
        frame = parse_frame(line, tables={"status": frames.STATUS})
        if frame["type"] != "status":
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, "status", frames.STATUS)
        if frame["id"] != self._request_id:
            raise _bad_frame("The core sent an invalid status (id).")
        rows = [_status_row(row) for row in frame["features"]]
        if frame["refusal"] is None:
            return Reported(None, _status_rows(rows))
        if rows:  # a refusal answers instead of the rows
            raise _bad_frame("The core sent an invalid status (features).")
        return Reported(frame["refusal"], ())
