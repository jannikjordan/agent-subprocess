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
OLD_CORE_WITHOUT_LOCAL_ONLY = (
    "The core is older than this SDK and has no local calls only. Update the core or remove the option."
)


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
        frame = parse_frame(line, tables={"local_only": frames.LOCAL_ONLY})
        if frame["type"] != "local_only":
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, "local_only", frames.LOCAL_ONLY)
        if frame["id"] != self._request_id:
            raise _bad_frame("The core sent an invalid local_only (id).")
        return LocalOnlyAnswer(frame["on"], frame["source"], frame["error"], tuple(frame["functions"]))
