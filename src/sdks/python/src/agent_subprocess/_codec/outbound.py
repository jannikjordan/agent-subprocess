"""The values of request frames and their bounded encoding."""

from __future__ import annotations

import json
import os
import re
import sys
from collections.abc import Sequence

from .. import _protocol_tables
from .._models import Provider, _ModelSelection
from .._protocol_tables import MAX_OUTBOUND_FRAME_BYTES
from .errors import WireError, _bad_request


CANCEL_FRAME = b'{"type":"cancel"}\n'

_PROVIDERS = _protocol_tables.INVENTORY_PROVIDERS
_RUN_ID = re.compile(_protocol_tables.WIRE_ID_PATTERN)


# Outbound ------------------------------------------------------------------


def _deadline(seconds: object) -> float:
    # The range test comes first and also rejects NaN and infinities; it
    # compares exactly, so an oversized int never reaches a float conversion.
    if type(seconds) not in (int, float) or not 0 < seconds <= sys.float_info.max:  # type: ignore[operator]
        raise _bad_request(_protocol_tables.RUN_VALIDATION_MESSAGES["deadline"])
    return seconds  # type: ignore[return-value]


def _path_text(value: object, what: str) -> str:
    try:
        text = os.fspath(value)  # type: ignore[call-overload]
    except Exception:  # __fspath__ is the caller's code, so anything can fail
        text = None
    if not isinstance(text, str):
        raise _bad_request(f"The {what} must be a path.")
    return text


def _working_directory(cwd: object) -> str:
    # An empty path means the caller's directory, which the core inherits.
    return _path_text(cwd, "working directory") or "."


def _argv(executable: object) -> list[str]:
    """One executable and its fixed launcher arguments, as the wire list."""
    items = (
        executable
        if isinstance(executable, Sequence) and not isinstance(executable, str)
        else (executable,)
    )
    argv = [_path_text(item, "executable") for item in items]
    if not argv or not argv[0]:
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["executable_path"])
    return argv


def _optional_text(value: object, what: str) -> str | None:
    if value is not None and not isinstance(value, str):
        raise _bad_request(f"The {what} must be text.")
    return value


def _provider(value: object, *, launch: bool = False) -> Provider:
    if not isinstance(value, str) or value not in _PROVIDERS:
        if launch:
            raise WireError("unsupported_setting", _protocol_tables.INPUT_MESSAGES["provider_launch"])
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["provider"])
    return value  # type: ignore[return-value]


def _model_fields(request: _ModelSelection) -> dict[str, str | None]:
    return {
        "model": _optional_text(request.model, "model"),
        "effort": _optional_text(request.effort, "effort"),
    }


def _encode(frame: dict[str, Any]) -> bytes:
    """Encode a whole frame, so a rejected one writes no byte."""
    text = json.dumps(frame, separators=(",", ":"), ensure_ascii=False)
    try:
        data = text.encode("utf-8")
    except UnicodeEncodeError:  # a lone surrogate, e.g. an undecodable path
        data = None
    if data is None:
        raise _bad_request("The request cannot be encoded as UTF-8 JSON.")
    return _outbound_line(data)


def _outbound_line(data: bytes) -> bytes:
    if len(data) + 1 > MAX_OUTBOUND_FRAME_BYTES:
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["frame_limit"])
    return data + b"\n"
