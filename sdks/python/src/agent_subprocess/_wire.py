"""Protocol 1 frame codec: strict, bounded, and free of I/O.

Outbound functions turn public models into complete request frames before
anything is written. Inbound classes turn bytes from the core into public
models and check order and identity. Every failure is a `WireError` whose
code is the public error code the SDK reports: `invalid_request` for a
request that cannot be represented, `core_error` for anything the core sent.
Messages never quote frame contents, which can hold prompts or answers.
"""

import json
import math
import os
import re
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
_ERROR_CODES = frozenset(
    {
        "cli_missing",
        "invalid_request",
        "unsupported_setting",
        "permission_denied",
        "auth_required",
        "subscription_required",
        "auth_check_failed",
        "quota_exceeded",
        "provider_error",
        "protocol_error",
        "timeout",
        "cancelled",
        "core_error",
    }
)
_EVENT_KINDS = ("started", "activity", "answer_delta", "answer_snapshot")
_RUN_STATUSES = ("succeeded", "failed", "timed_out", "cancelled")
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
    if type(seconds) not in (int, float) or not math.isfinite(seconds) or seconds <= 0:
        raise _bad_request(
            "The deadline must be a finite number of seconds above zero."
        )
    return seconds  # type: ignore[return-value]


def _working_directory(cwd: object) -> str:
    try:
        path = os.fspath(cwd)  # type: ignore[call-overload]
    except TypeError:
        path = None
    if not isinstance(path, str):
        raise _bad_request("The working directory must be a path.")
    # An empty path means the caller's directory, which the core inherits.
    return path or "."


def _encode(frame: dict[str, Any]) -> bytes:
    """Encode a whole frame, so a rejected one writes no byte."""
    try:
        data = json.dumps(
            frame, separators=(",", ":"), ensure_ascii=False, allow_nan=False
        ).encode("utf-8")
    except (TypeError, ValueError) as error:
        # Lone surrogates from undecodable paths or text fail strict UTF-8.
        raise _bad_request("The request cannot be encoded as UTF-8 JSON.") from error
    if len(data) + 1 > MAX_OUTBOUND_FRAME_BYTES:
        raise _bad_request("The request exceeds the 8 MiB frame limit.")
    return data + b"\n"


def encode_run(
    run_id: str, request: RunRequest, executable: Sequence[str] | None = None
) -> bytes:
    """Encode the `run` frame, with its trailing newline."""
    prompt = request.prompt
    if not isinstance(prompt, Prompt) or not isinstance(prompt.content, str):
        raise _bad_request("Supply a Prompt with text for the provider.")
    frame: dict[str, Any] = {
        "type": "run",
        "run_id": run_id,
        "provider": request.provider,
        "cwd": _working_directory(request.cwd),
        "prompt": prompt.content,
        "model": request.model,
        "effort": request.effort,
        "permissions": request.permissions,
        "deadline_seconds": _deadline(request.deadline_seconds),
    }
    if executable is not None:
        frame["executable"] = list(executable)
    return _encode(frame)


def encode_list_providers(
    include_usage: bool,
    deadline_seconds: float,
    executables: Mapping[Provider, Sequence[str]] | None = None,
) -> bytes:
    """Encode the `list_providers` frame, with its trailing newline."""
    frame: dict[str, Any] = {
        "type": "list_providers",
        "include_usage": include_usage,
        "deadline_seconds": _deadline(deadline_seconds),
    }
    if executables:
        frame["executables"] = {
            provider: list(argv) for provider, argv in executables.items()
        }
    return _encode(frame)


# Inbound bytes -------------------------------------------------------------


class LineReader:
    """Splits core output into frames without buffering past the 32 MiB cap.

    Feed it each chunk as it is read. It holds at most one unfinished frame,
    which stays under the cap, plus the chunk being split.
    """

    def __init__(self) -> None:
        self._buffer = bytearray()
        self._discarding = False

    def feed(self, chunk: bytes) -> Iterator[bytes]:
        """Yield each complete line without its newline.

        Raises `WireError` at the first frame over the cap. Lines before it
        are yielded first, and the reader then discards all later input.
        """
        if self._discarding:
            return
        self._buffer += chunk
        start = 0
        try:
            while (end := self._buffer.find(b"\n", start)) >= 0:
                if end - start + 1 > MAX_INBOUND_FRAME_BYTES:
                    raise self._oversized()
                line = bytes(self._buffer[start:end])
                start = end + 1
                yield line
        finally:
            del self._buffer[:start]
        if len(self._buffer) + 1 > MAX_INBOUND_FRAME_BYTES:
            raise self._oversized()

    def finish(self) -> None:
        """Check the stream at EOF: a final frame must end with a newline."""
        if self._buffer:
            self.discard()
            raise _bad_frame("The core ended its output inside a frame.")

    def discard(self) -> None:
        """Drop the buffer and every later byte, but keep accepting reads."""
        self._discarding = True
        self._buffer.clear()

    def _oversized(self) -> WireError:
        self.discard()
        return _bad_frame("The core sent a frame over the 32 MiB limit.")


def parse_frame(line: bytes) -> dict[str, Any]:
    """Decode one line as a strict UTF-8 JSON object with a string `type`."""
    try:
        frame = json.loads(line.decode("utf-8"), parse_constant=_reject_constant)
    except (UnicodeDecodeError, ValueError, RecursionError) as error:
        raise _bad_frame("The core sent a frame that is not UTF-8 JSON.") from error
    if not isinstance(frame, dict) or not isinstance(frame.get("type"), str):
        raise _bad_frame("The core sent a frame that is not a typed object.")
    return frame


def _reject_constant(name: str) -> None:
    raise ValueError(f"{name} is not JSON")


# Field checks --------------------------------------------------------------

Check = Callable[[object], bool]


def _is_str(value: object) -> bool:
    return isinstance(value, str)


def _is_optional_str(value: object) -> bool:
    return value is None or isinstance(value, str)


def _is_bool(value: object) -> bool:
    return isinstance(value, bool)


def _one_of(*choices: str) -> Check:
    return lambda value: isinstance(value, str) and value in choices


def _matches(pattern: re.Pattern[str]) -> Check:
    return lambda value: isinstance(value, str) and bool(pattern.fullmatch(value))


def _is_int(minimum: int) -> Check:
    return lambda value: type(value) is int and value >= minimum


def _is_percent(value: object) -> bool:
    return type(value) in (int, float) and 0 <= value <= 100  # type: ignore[operator]


def _is_error(value: object) -> bool:
    return (
        isinstance(value, dict)
        and value.get("code") in _ERROR_CODES
        and isinstance(value.get("message"), str)
        and value["message"] != ""
    )


def _is_optional_error(value: object) -> bool:
    return value is None or _is_error(value)


def _is_usage(value: object) -> bool:
    return value is None or (
        isinstance(value, dict) and all(_is_int(0)(count) for count in value.values())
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
    """The last frame: a run result or the inventory, per the operation."""

    result: RunResult | tuple[ProviderInfo, ...]
    truncated: bool = False


def _run_error(raw: dict[str, str] | None) -> RunError | None:
    return None if raw is None else RunError(raw["code"], raw["message"])


def _timestamp(raw: str | None) -> datetime | None:
    if raw is None:
        return None
    try:
        moment = datetime.fromisoformat(raw)
    except ValueError as error:
        raise _bad_frame("The core sent an invalid reset time.") from error
    if moment.tzinfo is None:
        raise _bad_frame("The core sent a reset time without a UTC offset.")
    return moment.astimezone(timezone.utc)


def _run_result(raw: Any, run_id: str, provider: Provider) -> RunResult:
    _object(
        raw,
        "result",
        {
            "run_id": _matches(_RUN_ID),
            "provider": _one_of(*_PROVIDERS),
            "status": _one_of(*_RUN_STATUSES),
            "text": _is_optional_str,
            "error": _is_optional_error,
        },
        {
            "native_session_id": _is_optional_str,
            "actual_model": _is_optional_str,
            "usage": _is_usage,
        },
    )
    if raw["run_id"] != run_id or raw["provider"] != provider:
        raise _bad_frame("The core answered for a different run.")
    # The schema ties the text to success and the error to every other status.
    succeeded = raw["status"] == "succeeded"
    if succeeded != (raw["text"] is not None) or succeeded != (raw["error"] is None):
        raise _bad_frame("The core sent a result that contradicts its status.")
    usage = raw.get("usage")
    return RunResult(
        run_id=run_id,
        provider=provider,
        status=raw["status"],
        text=raw["text"],
        error=_run_error(raw["error"]),
        native_session_id=raw.get("native_session_id"),
        actual_model=raw.get("actual_model"),
        usage=None if usage is None else dict(usage),
    )


def _rate_limit(raw: Any) -> RateLimitWindow:
    _object(
        raw,
        "rate limit",
        {
            "kind": _one_of(*_LIMIT_KINDS),
            "used_percent": _is_percent,
            "resets_at": _is_optional_str,
            "window_minutes": _is_int(1),
        },
    )
    return RateLimitWindow(
        kind=raw["kind"],
        used_percent=raw["used_percent"],
        resets_at=_timestamp(raw["resets_at"]),
        window_minutes=raw["window_minutes"],
    )


def _provider_info(raw: Any, provider: Provider) -> ProviderInfo:
    _object(
        raw,
        "provider entry",
        {
            "provider": _one_of(provider),
            "executable": _is_optional_str,
            "version": _is_optional_str,
            "compatible": _is_bool,
            "auth_status": _one_of(*_AUTH_STATUSES),
            "plan": _is_optional_str,
            "limits": _is_list_of(lambda item: isinstance(item, dict)),
            "usage_status": _one_of(*_USAGE_STATUSES),
            "error": _is_optional_error,
        },
    )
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
    _object(raw, "inventory", {"providers": _is_list_of(lambda item: True)})
    entries = raw["providers"]
    if len(entries) != len(_PROVIDERS):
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

    def accept(self, line: bytes) -> Hello | RunEvent | Finished:
        frame = parse_frame(line)
        kind = frame["type"]
        if self._finished:
            raise _bad_frame("The core sent a frame after finished.")
        if not self._greeted:
            if kind != "hello":
                raise _bad_frame("The core did not start with hello.")
            hello = self._hello(frame)
            self._greeted = True
            return hello
        if kind == "event":
            return self._event(frame)
        if kind == "finished":
            return self._finish(frame)
        raise _bad_frame("The core sent an unknown or out-of-order frame.")

    @staticmethod
    def _hello(frame: dict[str, Any]) -> Hello:
        _object(
            frame,
            "hello",
            {
                "protocol": _is_int(PROTOCOL_VERSION),
                "core_version": _matches(_CORE_VERSION),
            },
        )
        if frame["protocol"] != PROTOCOL_VERSION:
            raise _bad_frame("The core speaks an unsupported protocol version.")
        return Hello(frame["protocol"], frame["core_version"])

    def _event(self, frame: dict[str, Any]) -> RunEvent:
        if self._run is None:
            raise _bad_frame("The core sent an event for an inventory.")
        run_id, provider = self._run
        _object(
            frame,
            "event",
            {
                "run_id": _matches(_RUN_ID),
                "provider": _one_of(*_PROVIDERS),
                "sequence": _is_int(1),
                "kind": _one_of(*_EVENT_KINDS),
            },
            {"text": _is_optional_str, "activity": _is_optional_str},
        )
        if frame["run_id"] != run_id or frame["provider"] != provider:
            raise _bad_frame("The core sent an event for a different run.")
        if frame["sequence"] != self._last_sequence + 1:
            raise _bad_frame("The core skipped or repeated an event sequence.")
        text, activity = frame.get("text"), frame.get("activity")
        if frame["kind"] in ("answer_delta", "answer_snapshot") and text is None:
            raise _bad_frame("The core sent an answer event without text.")
        # Only the SDK may name truncation, so the core must not.
        if activity in (_SDK_ACTIVITY, "") or (
            frame["kind"] == "activity" and activity is None
        ):
            raise _bad_frame("The core sent an invalid activity event.")
        self._last_sequence = frame["sequence"]
        return RunEvent(
            run_id, provider, frame["sequence"], frame["kind"], text, activity
        )

    def _finish(self, frame: dict[str, Any]) -> Finished:
        # The result and the inventory exclude each other, per operation.
        if "providers" in frame and "result" in frame:
            raise _bad_frame("The core sent a result together with an inventory.")
        if self._run is not None:
            _object(
                frame,
                "finished",
                {"result": lambda item: isinstance(item, dict)},
                {"truncated": _is_bool},
            )
            result: RunResult | tuple[ProviderInfo, ...] = _run_result(
                frame["result"], *self._run
            )
        else:
            result = _inventory(frame)
        self._finished = True
        return Finished(result, frame.get("truncated", False) is True)
