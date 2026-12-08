"""Protocol 1 frame codec: strict, bounded, and free of I/O.

Outbound functions turn public models into complete request frames before
anything is written. Inbound classes turn bytes from the core into public
models and check order and identity. Every failure is a `WireError` whose
code is the public error code the SDK reports: `invalid_request` for a
request that cannot be represented, `core_error` for anything the core sent.

Frame contents can hold prompts and answers. Messages never quote them, and
every `WireError` is raised outside the `except` block that caught the
underlying exception, so no traceback or exception chain carries them.
"""

import json
import math
import os
import re
import sys
from collections.abc import Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from ._models import (
    Prompt,
    Provider,
    ProviderInfo,
    RateLimitWindow,
    RunError,
    RunEvent,
    RunRequest,
    RunResult,
)

PROTOCOL_VERSION = 1
MAX_OUTBOUND_FRAME_BYTES = 8 * 1024 * 1024
MAX_INBOUND_FRAME_BYTES = 32 * 1024 * 1024
CANCEL_FRAME = b'{"type":"cancel"}\n'

_PROVIDERS = ("codex", "claude")
_RUN_ID = re.compile(r"[A-Za-z0-9._:-]{1,128}")
_CORE_VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?")
_RFC_3339 = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?"
    r"(?:[Zz]|[+-][0-9]{2}:[0-9]{2})"
)
_ERROR_CODES = frozenset(
    {
        "cli_missing", "invalid_request", "unsupported_setting",
        "permission_denied", "auth_required", "subscription_required",
        "auth_check_failed", "quota_exceeded", "provider_error",
        "protocol_error", "timeout", "cancelled", "core_error",
    }
)  # fmt: skip
_EVENT_KINDS = ("started", "activity", "answer_delta", "answer_snapshot")
_RUN_STATUSES = ("succeeded", "failed", "timed_out", "cancelled")
# How the core derives a status from the error code (docs/protocol.md).
_STATUS_OF_CODE = {"timeout": "timed_out", "cancelled": "cancelled"}
_AUTH_STATUSES = ("signed_in", "signed_out", "subscription_required", "unknown")
_USAGE_STATUSES = ("not_requested", "available", "unavailable")
_LIMIT_KINDS = ("session", "weekly")
# Reserved for the SDK: the core reports its own overflow in `finished`.
_SDK_ACTIVITY = "stream_truncated"


class WireError(Exception):
    """A frame that cannot be sent or must not be believed."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def _bad_request(message: str) -> WireError:
    return WireError("invalid_request", message)


def _bad_frame(message: str) -> WireError:
    return WireError("core_error", message)


# Outbound ------------------------------------------------------------------


def _deadline(seconds: object) -> float:
    # The range test comes first and also rejects NaN and infinities; it
    # compares exactly, so an oversized int never reaches a float conversion.
    if type(seconds) not in (int, float) or not 0 < seconds <= sys.float_info.max:  # type: ignore[operator]
        raise _bad_request(
            "The deadline must be a finite number of seconds above zero."
        )
    return seconds  # type: ignore[return-value]


def _path_text(value: object, what: str) -> str:
    try:
        text = os.fspath(value)  # type: ignore[call-overload]
    except TypeError:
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
        raise _bad_request("The executable override needs a nonempty path.")
    return argv


def _optional_text(value: object, what: str) -> str | None:
    if value is not None and not isinstance(value, str):
        raise _bad_request(f"The {what} must be text.")
    return value


def _provider(value: object) -> Provider:
    if value not in _PROVIDERS or not isinstance(value, str):
        raise _bad_request("The provider must be codex or claude.")
    return value  # type: ignore[return-value]


def _encode(frame: dict[str, Any]) -> bytes:
    """Encode a whole frame, so a rejected one writes no byte."""
    text = json.dumps(frame, separators=(",", ":"), ensure_ascii=False)
    try:
        data = text.encode("utf-8")
    except UnicodeEncodeError:  # a lone surrogate, e.g. an undecodable path
        data = None
    if data is None:
        raise _bad_request("The request cannot be encoded as UTF-8 JSON.")
    if len(data) + 1 > MAX_OUTBOUND_FRAME_BYTES:
        raise _bad_request("The request exceeds the 8 MiB frame limit.")
    return data + b"\n"


def encode_run(run_id: str, request: RunRequest, executable: object = None) -> bytes:
    """Encode the `run` frame, with its trailing newline.

    `executable` is a path or a path with launcher arguments. Prompt
    semantics, the workspace and provider settings are the core's to judge.
    """
    prompt = request.prompt
    if not isinstance(prompt, Prompt) or not isinstance(prompt.content, str):
        raise _bad_request("Supply a Prompt with text for the provider.")
    if not isinstance(run_id, str) or not _RUN_ID.fullmatch(run_id):
        raise _bad_request("The run ID must be 1 to 128 safe characters.")
    if not isinstance(request.permissions, str):
        raise _bad_request("The permissions must be text.")
    frame: dict[str, Any] = {
        "type": "run",
        "run_id": run_id,
        "provider": _provider(request.provider),
        "cwd": _working_directory(request.cwd),
        "prompt": prompt.content,
        "model": _optional_text(request.model, "model"),
        "effort": _optional_text(request.effort, "effort"),
        "permissions": request.permissions,
        "deadline_seconds": _deadline(request.deadline_seconds),
    }
    if executable is not None:
        frame["executable"] = _argv(executable)
    return _encode(frame)


def encode_list_providers(
    include_usage: bool,
    deadline_seconds: float,
    executables: Mapping[Provider, object] | None = None,
) -> bytes:
    """Encode the `list_providers` frame, with its trailing newline."""
    if not isinstance(include_usage, bool):
        raise _bad_request("The usage option must be true or false.")
    frame: dict[str, Any] = {
        "type": "list_providers",
        "include_usage": include_usage,
        "deadline_seconds": _deadline(deadline_seconds),
    }
    if executables:
        frame["executables"] = {
            _provider(provider): _argv(argv) for provider, argv in executables.items()
        }
    return _encode(frame)


# Inbound bytes -------------------------------------------------------------


class LineReader:
    """Splits core output into frames without buffering past the 32 MiB cap.

    Feed it each chunk as it is read. It holds at most one unfinished frame
    under the cap plus the chunk being split. A bytearray grows by one eighth
    beyond its length, so the allocator's slack is the only excess.
    """

    def __init__(self) -> None:
        self._buffer = bytearray()
        self._discarding = False

    def feed(self, chunk: bytes) -> Iterator[bytearray]:
        """Yield each complete line without its newline.

        The caller owns each yielded line, which is not copied again. A frame
        over the cap raises `WireError` before any of its bytes beyond the
        cap are buffered. After a raise, or after the caller rejects a line,
        call `discard`: the rest of the chunk is then dropped.
        """
        view = memoryview(chunk)
        start = 0
        while start < len(view) and not self._discarding:
            end = chunk.find(b"\n", start)
            stop = len(view) if end < 0 else end
            # The final newline counts, so an unfinished frame is checked too.
            if len(self._buffer) + (stop - start) + 1 > MAX_INBOUND_FRAME_BYTES:
                self.discard()
                raise _bad_frame("The core sent a frame over the 32 MiB limit.")
            self._buffer += view[start:stop]
            if end < 0:
                return
            line, self._buffer = self._buffer, bytearray()
            start = end + 1
            yield line

    def finish(self) -> None:
        """Check the stream at EOF: a final frame must end with a newline."""
        pending = bool(self._buffer)
        self.discard()
        if pending:
            raise _bad_frame("The core ended its output inside a frame.")

    def discard(self) -> None:
        """Drop the buffer and every later byte, but keep accepting reads."""
        self._discarding = True
        self._buffer = bytearray()


# JSON syntax ---------------------------------------------------------------
#
# A frame's known members are decoded into Python values. Every other member
# is checked for JSON syntax only, without building it, so an unknown field
# with deep nesting or an out-of-range number cannot fail a frame. This
# matches the Rust codec (`core/crates/core/src/protocol.rs`).


class _Syntax(Exception):
    """Internal: the text is not the JSON the frame needs."""


_STRING = r'"(?:[^"\\\x00-\x1f]++|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*+"'
_NUMBER = r"-?(?:0|[1-9][0-9]*+)(?:\.[0-9]++)?(?:[eE][+-]?[0-9]++)?"
_TOKEN = re.compile(
    rf"[ \t\n\r]*(?:({_STRING})|({_NUMBER}|true|false|null)|([\[\]{{}},:]))"
)
_WHITESPACE = re.compile(r"[ \t\n\r]*")


def _skip_space(text: str, pos: int) -> int:
    return _WHITESPACE.match(text, pos).end()  # type: ignore[union-attr]


def _reject_constant(name: str) -> None:
    raise ValueError(f"{name} is not JSON")


_DECODER = json.JSONDecoder(parse_constant=_reject_constant)


def _skip_value(text: str, pos: int) -> int:
    """Return the end of the JSON value at `pos` after checking its syntax."""
    stack: list[str] = []  # the open containers, "{" or "["
    state = "value"
    while True:
        match = _TOKEN.match(text, pos)
        if match is None:
            raise _Syntax
        pos = match.end()
        kind = match.lastindex  # 1 string, 2 number or literal, 3 punctuation
        punct = match.group(3) or ""
        if state == "colon":
            if punct != ":":
                raise _Syntax
            state = "value"
        elif state in ("key", "object_start") and kind == 1:
            state = "colon"
        elif state == "after" and punct == ",":
            state = "key" if stack[-1] == "{" else "value"
        elif state in ("value", "array_start") and punct in ("[", "{"):
            stack.append(punct)
            state = "array_start" if punct == "[" else "object_start"
        elif state in ("value", "array_start") and kind in (1, 2):
            if not stack:
                return pos
            state = "after"
        elif _closes(punct, state, stack):
            stack.pop()
            if not stack:
                return pos
            state = "after"
        else:
            raise _Syntax


def _closes(punct: str, state: str, stack: list[str]) -> bool:
    """Whether `punct` closes the open container in this state."""
    if punct == "]":
        return state in ("array_start", "after") and stack[-1] == "["
    if punct == "}":
        return state in ("object_start", "after") and stack[-1] == "{"
    return False


def _check_text(value: Any) -> None:
    """Reject lone surrogates, which no UTF-8 consumer can encode."""
    if isinstance(value, str):
        value.encode("utf-8")
    elif isinstance(value, dict):
        for key, item in value.items():
            _check_text(key)
            _check_text(item)
    elif isinstance(value, list):
        for item in value:
            _check_text(item)


# A member spec: None decodes the value as it is, a dict names the known
# members of an object, a one-item list does so for each item of an array.
Spec = dict[str, Any] | list[Any] | None


def _value(text: str, pos: int, spec: Spec) -> tuple[Any, int]:
    pos = _skip_space(text, pos)
    if isinstance(spec, dict) and text.startswith("{", pos):
        return _members(text, pos, spec)
    if isinstance(spec, list) and text.startswith("[", pos):
        return _items(text, pos, spec[0])
    value, end = _DECODER.raw_decode(text, pos)
    _check_text(value)
    return value, end


def _expect(text: str, pos: int, *tokens: str) -> tuple[str, int]:
    """Skip whitespace and consume one of `tokens`."""
    pos = _skip_space(text, pos)
    for token in tokens:
        if text.startswith(token, pos):
            return token, pos + 1
    raise _Syntax


def _members(text: str, pos: int, fields: dict[str, Spec]) -> tuple[dict, int]:
    members: dict[str, Any] = {}
    _, pos = _expect(text, pos, "{")
    if _at(text, pos, "}"):
        return members, _expect(text, pos, "}")[1]
    while True:
        pos = _skip_space(text, pos)
        if not text.startswith('"', pos):
            raise _Syntax
        key, pos = _DECODER.raw_decode(text, pos)
        _, pos = _expect(text, pos, ":")
        if key in fields:
            members[key], pos = _value(text, pos, fields[key])
        else:
            pos = _skip_value(text, pos)
        token, pos = _expect(text, pos, ",", "}")
        if token == "}":
            return members, pos


def _items(text: str, pos: int, spec: Spec) -> tuple[list, int]:
    items: list[Any] = []
    _, pos = _expect(text, pos, "[")
    if _at(text, pos, "]"):
        return items, _expect(text, pos, "]")[1]
    while True:
        item, pos = _value(text, pos, spec)
        items.append(item)
        token, pos = _expect(text, pos, ",", "]")
        if token == "]":
            return items, pos


def _at(text: str, pos: int, token: str) -> bool:
    return text.startswith(token, _skip_space(text, pos))


def _read(text: str, fields: dict[str, Spec]) -> dict[str, Any] | None:
    """Decode the known members of the JSON object in `text`, or None."""
    try:
        members, end = _members(text, _skip_space(text, 0), fields)
        if _skip_space(text, end) != len(text):
            return None
    except (_Syntax, ValueError, RecursionError):
        return None
    return members


_ERROR: Spec = {"code": None, "message": None}
_FRAMES: dict[str, dict[str, Spec]] = {
    "hello": {"type": None, "protocol": None, "core_version": None},
    "event": dict.fromkeys(
        ("type", "run_id", "provider", "sequence", "kind", "text", "activity")
    ),
    "finished": {
        "type": None,
        "truncated": None,
        "result": {
            **dict.fromkeys(
                (
                    "run_id", "provider", "status", "text", "native_session_id",
                    "actual_model", "usage",
                )
            ),
            "error": _ERROR,
        },
        "providers": [
            {
                **dict.fromkeys(
                    (
                        "provider", "executable", "version", "compatible",
                        "auth_status", "plan", "usage_status",
                    )
                ),
                "error": _ERROR,
                "limits": [
                    dict.fromkeys(
                        ("kind", "used_percent", "resets_at", "window_minutes")
                    )
                ],
            }
        ],
    },
}  # fmt: skip


def parse_frame(line: bytes | bytearray) -> dict[str, Any]:
    """Decode one line: strict UTF-8 JSON object with a string `type`.

    The result holds the members the frame's type knows. A type this SDK
    does not receive comes back with its `type` alone, for the caller to
    reject as out of order.
    """
    try:
        text: str | None = line.decode("utf-8")
    except UnicodeDecodeError:
        text = None
    header = None if text is None else _read(text, {"type": None})
    if header is None or not isinstance(header.get("type"), str):
        raise _bad_frame("The core sent a frame that is not a typed UTF-8 JSON object.")
    fields = _FRAMES.get(header["type"])
    frame = header if fields is None else _read(text, fields)  # type: ignore[arg-type]
    if frame is None:
        raise _bad_frame("The core sent a frame that is not a typed UTF-8 JSON object.")
    return frame


# Field checks --------------------------------------------------------------

Check = Callable[[object], bool]


def _is_optional_str(value: object) -> bool:
    return value is None or isinstance(value, str)


def _is_bool(value: object) -> bool:
    return isinstance(value, bool)


def _one_of(*choices: str) -> Check:
    return lambda value: isinstance(value, str) and value in choices


def _matches(pattern: re.Pattern[str]) -> Check:
    return lambda value: isinstance(value, str) and bool(pattern.fullmatch(value))


def _is_number(value: object) -> bool:
    return type(value) in (int, float) and math.isfinite(value)  # type: ignore[arg-type]


def _is_integral(minimum: int) -> Check:
    """A mathematical integer, as JSON Schema counts them: 1.0 is one."""
    return (
        lambda value: (
            _is_number(value)
            and value == int(value)  # type: ignore[call-overload]
            and value >= minimum
        )  # type: ignore[operator]
    )


def _is_percent(value: object) -> bool:
    return _is_number(value) and 0 <= value <= 100  # type: ignore[operator]


def _is_error(value: object) -> bool:
    return (
        isinstance(value, dict)
        and isinstance(value.get("code"), str)
        and value["code"] in _ERROR_CODES
        and isinstance(value.get("message"), str)
        and value["message"] != ""
    )


def _is_optional_error(value: object) -> bool:
    return value is None or _is_error(value)


def _is_usage(value: object) -> bool:
    return value is None or (
        isinstance(value, dict)
        and all(_is_integral(0)(count) for count in value.values())
    )


def _is_list_of(check: Check) -> Check:
    return lambda value: isinstance(value, list) and all(map(check, value))


def _object(
    frame: Mapping[str, Any],
    label: str,
    required: dict[str, Check],
    optional: dict[str, Check] | None = None,
) -> None:
    """Require `required` fields and type-check present `optional` ones."""
    for name, check in required.items():
        if name not in frame or not check(frame[name]):
            raise _bad_frame(f"The core sent an invalid {label} ({name}).")
    for name, check in (optional or {}).items():
        if name in frame and not check(frame[name]):
            raise _bad_frame(f"The core sent an invalid {label} ({name}).")


# Inbound frames to public models -------------------------------------------


@dataclass(frozen=True, slots=True)
class Hello:
    """The first frame of every core, already checked."""

    protocol: int
    core_version: str


@dataclass(frozen=True, slots=True)
class Finished:
    """The last frame: a run result or the inventory, per the operation.

    `truncated` is the core's own writer overflow and only a run reports it.
    """

    result: RunResult | tuple[ProviderInfo, ...]
    truncated: bool = False


def _run_error(raw: dict[str, str] | None) -> RunError | None:
    return None if raw is None else RunError(raw["code"], raw["message"])


def _timestamp(raw: str | None) -> datetime | None:
    """Parse an RFC 3339 time into aware UTC."""
    if raw is None:
        return None
    moment = None
    if _RFC_3339.fullmatch(raw):
        try:
            moment = datetime.fromisoformat(raw.upper()).astimezone(timezone.utc)
        except (ValueError, OverflowError):  # a date out of range in UTC
            moment = None
    if moment is None:
        raise _bad_frame("The core sent an invalid reset time.")
    return moment


def _run_result(raw: Any, run_id: str, provider: Provider) -> RunResult:
    _object(
        raw, "result",
        {
            "run_id": _matches(_RUN_ID), "provider": _one_of(*_PROVIDERS),
            "status": _one_of(*_RUN_STATUSES), "text": _is_optional_str,
            "error": _is_optional_error,
        },
        {
            "native_session_id": _is_optional_str, "actual_model": _is_optional_str,
            "usage": _is_usage,
        },
    )  # fmt: skip
    if raw["run_id"] != run_id or raw["provider"] != provider:
        raise _bad_frame("The core answered for a different run.")
    # The schema ties the text to success and the error to every other
    # status, and the status follows the error code.
    error = raw["error"]
    expected = (
        "succeeded" if error is None else _STATUS_OF_CODE.get(error["code"], "failed")
    )
    if raw["status"] != expected or (error is None) != (raw["text"] is not None):
        raise _bad_frame("The core sent a result that contradicts its status.")
    usage = raw.get("usage")
    return RunResult(
        run_id=run_id,
        provider=provider,
        status=raw["status"],
        text=raw["text"],
        error=_run_error(error),
        native_session_id=raw.get("native_session_id"),
        actual_model=raw.get("actual_model"),
        usage=None if usage is None else {key: int(n) for key, n in usage.items()},
    )


def _rate_limit(raw: Any) -> RateLimitWindow:
    _object(
        raw, "rate limit",
        {
            "kind": _one_of(*_LIMIT_KINDS), "used_percent": _is_percent,
            "resets_at": _is_optional_str, "window_minutes": _is_integral(1),
        },
    )  # fmt: skip
    return RateLimitWindow(
        kind=raw["kind"],
        used_percent=float(raw["used_percent"]),
        resets_at=_timestamp(raw["resets_at"]),
        window_minutes=int(raw["window_minutes"]),
    )


def _provider_info(raw: Any, provider: Provider) -> ProviderInfo:
    _object(
        raw, "provider entry",
        {
            "provider": _one_of(provider), "executable": _is_optional_str,
            "version": _is_optional_str, "compatible": _is_bool,
            "auth_status": _one_of(*_AUTH_STATUSES), "plan": _is_optional_str,
            "limits": _is_list_of(lambda item: isinstance(item, dict)),
            "usage_status": _one_of(*_USAGE_STATUSES), "error": _is_optional_error,
        },
    )  # fmt: skip
    executable = raw["executable"]
    return ProviderInfo(
        provider=provider,
        executable=None if executable is None else Path(executable),
        version=raw["version"],
        compatible=raw["compatible"],
        auth_status=raw["auth_status"],
        plan=raw["plan"],
        limits=tuple(map(_rate_limit, raw["limits"])),
        usage_status=raw["usage_status"],
        error=_run_error(raw["error"]),
    )


def _inventory(raw: Any) -> tuple[ProviderInfo, ...]:
    entries = raw.get("providers")
    if not isinstance(entries, list) or len(entries) != len(_PROVIDERS):
        raise _bad_frame("The core must report codex and claude, in that order.")
    return tuple(map(_provider_info, entries, _PROVIDERS))


class InboundFrames:
    """Checks the frames of one operation, in order, and converts them.

    Pass the run's ID and provider for a run, nothing for an inventory.
    `accept` takes each line from `LineReader` and returns `Hello`, then a
    `RunEvent` per event (still numbered by the wire), then `Finished`. After
    `Finished` it rejects every frame; the caller ignores them.
    """

    def __init__(self, run_id: str | None = None, provider: Provider | None = None):
        self._run = None if run_id is None or provider is None else (run_id, provider)
        self._greeted = False
        self._finished = False
        self._last_sequence = 0

    def accept(self, line: bytes | bytearray) -> Hello | RunEvent | Finished:
        frame = parse_frame(line)
        kind = frame["type"]
        expected = ("event", "finished") if self._greeted else ("hello",)
        if self._finished or kind not in expected:
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        handler = {"hello": self._hello, "event": self._event, "finished": self._finish}
        return handler[kind](frame)

    def _hello(self, frame: dict[str, Any]) -> Hello:
        _object(
            frame, "hello",
            {
                "protocol": lambda value: type(value) is int,
                "core_version": _matches(_CORE_VERSION),
            },
        )  # fmt: skip
        if frame["protocol"] != PROTOCOL_VERSION:
            raise _bad_frame("The core speaks an unsupported protocol version.")
        self._greeted = True
        return Hello(frame["protocol"], frame["core_version"])

    def _event(self, frame: dict[str, Any]) -> RunEvent:
        if self._run is None:
            raise _bad_frame("The core sent an event for an inventory.")
        run_id, provider = self._run
        _object(
            frame, "event",
            {
                "run_id": _matches(_RUN_ID), "provider": _one_of(*_PROVIDERS),
                "sequence": _is_integral(1), "kind": _one_of(*_EVENT_KINDS),
            },
            {"text": _is_optional_str, "activity": _is_optional_str},
        )  # fmt: skip
        if frame["run_id"] != run_id or frame["provider"] != provider:
            raise _bad_frame("The core sent an event for a different run.")
        sequence = int(frame["sequence"])
        if sequence != self._last_sequence + 1:
            raise _bad_frame("The core skipped or repeated an event sequence.")
        text, activity = frame.get("text"), frame.get("activity")
        if frame["kind"] in ("answer_delta", "answer_snapshot") and text is None:
            raise _bad_frame("The core sent an answer event without text.")
        # Only the SDK may name truncation, so the core must not.
        if activity in (_SDK_ACTIVITY, "") or (
            frame["kind"] == "activity" and activity is None
        ):
            raise _bad_frame("The core sent an invalid activity event.")
        self._last_sequence = sequence
        return RunEvent(run_id, provider, sequence, frame["kind"], text, activity)

    def _finish(self, frame: dict[str, Any]) -> Finished:
        # The result and the inventory exclude each other, per operation.
        if "providers" in frame and "result" in frame:
            raise _bad_frame("The core sent a result together with an inventory.")
        if self._run is not None:
            _object(frame, "finished", {"result": lambda item: isinstance(item, dict)},
                    {"truncated": _is_bool})  # fmt: skip
            finished = Finished(
                _run_result(frame["result"], *self._run), frame.get("truncated") is True
            )
        else:
            finished = Finished(_inventory(frame))
        self._finished = True
        return finished
