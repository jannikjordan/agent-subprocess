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

from __future__ import annotations

import decimal
import base64
import json
import os
import re
import sys
from collections.abc import Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from decimal import Decimal
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal

from . import _protocol_tables
from ._run_rules import APP_TOOLS_MULTI_SERVER, APP_TOOLS_SYSTEM_PROMPT, app_server_name, invalid_selector
from ._models import (
    AppToolEvent,
    McpServer,
    ToolInventory,
    Prompt,
    Provider,
    ModelInfo,
    ProviderInfo,
    RateLimitWindow,
    ReportSpec,
    ReportType,
    RunArtifact,
    RunError,
    RunEvent,
    RunRequest,
    RunResult,
    RunUsage,
    TaskReport,
    _ModelSelection,
)
from ._session_events import SessionResult

PROTOCOL_VERSION = 1
MAX_OUTBOUND_FRAME_BYTES = 8 * 1024 * 1024
MAX_INBOUND_FRAME_BYTES = 32 * 1024 * 1024
MAX_SCHEMA_BYTES = 16 * 1024
MAX_STRUCTURED_OUTPUT_BYTES = 1024 * 1024
# A report spec of 16 types with 16 fields each stays far below this.
MAX_REPORT_SPEC_BYTES = 64 * 1024
# The core rebuilds a report from a marker line of at most 4 KiB; its
# normalized numbers can grow, so the frame check allows some headroom.
MAX_REPORT_BYTES = 16 * 1024
MAX_REPORT_STRING_BYTES = 1024
_MAX_EXACT_CONTAINERS = 32
_MAX_EXACT_VALUES = 65_536
_MAX_NUMBER_BYTES = 64
_MIN_INTEGER = -(2**63)
_MAX_INTEGER = 2**63 - 1
# Counts on the wire (sequence, usage, window minutes) are unsigned 64-bit.
MAX_COUNT = 2**64 - 1
if TYPE_CHECKING:
    from ._auth import AuthResult

CANCEL_FRAME = b'{"type":"cancel"}\n'

_PROVIDERS = _protocol_tables.INVENTORY_PROVIDERS
_RUN_ID = re.compile(r"[A-Za-z0-9._:-]{1,128}")
_CLI_BUILD_METADATA = r"[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*"
_CORE_VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?")
_RFC_3339 = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?"
    r"(?:[Zz]|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])"
)
_EVENT_KINDS = ("started", "activity", "answer_delta", "answer_snapshot")
# Opt-in request fields and the feature `hello` must list for each.
_OPT_IN_FIELDS = {
    "model_selector": "codex_model_aliases",
    "run_usage": "run_usage",
    "max_turns": "max_turns",
    "max_used_percent": "usage_headroom",
    "on_unavailable": "usage_headroom",
    "images": "image_input",
    "app_tools": "app_tools",
    "system_prompt": APP_TOOLS_SYSTEM_PROMPT,
    "tool_inventory": "tool_inventory",
    "output_schema": "output_schema",
    "session": "session",
    "resume_session_id": "session",
    "reports": "reports",
    "answer_deltas": "answer_deltas",
    "native_tools": "native_tools",
    "artifact_dir": "native_tools",
    "approval_policy": "approval_policy",
    "approval_timeout_seconds": "run_user_cli",
    "workspace_trusted": "run_user_cli",
}
# The exact values each declared report field type accepts (S1a numbers:
# integral values decode to int, fractions to Decimal; bool is distinct).
_REPORT_CHECKS: dict[str, Callable[[object], bool]] = {
    "string": lambda value: type(value) is str
    and len(value.encode("utf-8", "surrogatepass")) <= MAX_REPORT_STRING_BYTES,
    "number": lambda value: type(value) in (int, Decimal),
    "integer": lambda value: type(value) is int,
    "boolean": lambda value: type(value) is bool,
}


def _reject(_value: object) -> bool:
    """A declared kind the SDK cannot check accepts nothing."""
    return False


# Values a core sends only for a request that carried the opt-in field named
# here (docs/protocol/versioning.md). Unsolicited, each is a frame error.
_OPT_IN_EVENT_KINDS = {"report": "reports", "usage": "run_usage", "tool_inventory": "tool_inventory", "app_tool": "app_tools"}
_OPT_IN_EVENT_MEMBERS = {"report": "reports", "usage_summary": "run_usage", "tool_inventory": "tool_inventory", "app_tool": "app_tools"}
_OPT_IN_ERROR_CODES = {
    "model_catalog_unavailable": "model_selector",
    "unknown_model_family": "model_selector",
    "model_family_unverifiable": "model_selector",
    "model_effort_unsupported": "model_selector",
    "model_selection_mismatch": "model_selector",
    "output_invalid": "output_schema",
    "session_not_found": "resume_session_id", "session_busy": "resume_session_id",  # busy: also the control route
    "limit_turns": "max_turns",
    "usage_headroom": "max_used_percent",
    "usage_unavailable": "max_used_percent",
    "usage_probe_failed": "max_used_percent",
    "unsupported_input": "images",
    "image_validation_failed": "images",
    "image_cleanup_failed": "images",
    "image_generation_failed": "artifact_dir",
}
_OPT_IN_RESULT_FIELDS = {
    "structured_output": "output_schema", "artifacts": "artifact_dir", "usage_summary": "run_usage",
    "limits_hit": "max_turns", "partial_text": "max_turns",
    "tool_inventory": "tool_inventory",
    "usage_readings": "max_used_percent",
    "image_cleanup_error": "images",
}
_FEATURE = re.compile(r"[a-z][a-z0-9_]*")
_RUN_STATUSES = ("succeeded", "failed", "timed_out", "cancelled")
# How the core derives a status from the error code (docs/protocol/errors.md).
_STATUS_OF_CODE = {"timeout": "timed_out", "cancelled": "cancelled"}
_AUTH_STATUSES = ("signed_in", "signed_out", "subscription_required", "unknown")
_USAGE_STATUSES = ("not_requested", "available", "unavailable")
_LIMIT_KINDS = ("session", "weekly")
# Reserved for the SDK: the core reports its own overflow in `finished`.
_SDK_ACTIVITY = "stream_truncated"


if TYPE_CHECKING:
    from ._install import InstallResult
    from ._update import CliUpdateCheck, CliUpdateResult
    from ._trust import WorkspaceTrustResult


class WireError(Exception):
    """A frame that cannot be sent or must not be believed."""

    def __init__(
        self, code: str, message: str, reason: str | None = None,
        tool: str | None = None, remedy: str | None = None,
    ):
        super().__init__(message)
        self.code = code
        self.message = message
        self.reason = reason
        self.tool = tool
        self.remedy = remedy

    def run_error(self) -> RunError:
        """Map a local wire failure to the public run error."""
        return RunError(self.code, self.message, self.reason, self.tool, self.remedy)


class MissingCoreFeature(WireError):
    """A locally rendered capability remedy safe to preserve at handshake."""


def _bad_request(message: str) -> WireError:
    return WireError("invalid_request", message)


def _bad_frame(message: str) -> WireError:
    return WireError("core_error", message)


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
        raise _bad_request("The executable override needs a nonempty path.")
    return argv


def _optional_text(value: object, what: str) -> str | None:
    if value is not None and not isinstance(value, str):
        raise _bad_request(f"The {what} must be text.")
    return value


def run_opt_ins(request: RunRequest) -> dict[str, Any]:
    """The opt-in fields of a run frame: only those the request sets, so a
    request that uses no feature is the same frame as before."""
    from ._models import RunSettingError
    from ._run_rules import app_tools_config, native_artifact_dir, native_tool_selection, validate_max_turns

    fields: dict[str, Any] = {}
    if request.max_used_percent:
        fields["max_used_percent"] = dict(request.max_used_percent)
        fields["on_unavailable"] = request.on_unavailable
    try:
        if (app_tools := app_tools_config(request)) is not None:
            fields["app_tools"] = app_tools
            if request.system_prompt is not None:
                fields["system_prompt"] = request.system_prompt
            return fields
        tools = native_tool_selection(request.native_tools)
        artifact_dir = native_artifact_dir(request.artifact_dir, tools)
        if request.max_turns is not None:
            validate_max_turns(request.max_turns)
    except RunSettingError as error:
        raise WireError(error.code, error.message, error.reason, error.tool, error.remedy) from None
    if request.max_turns is not None:
        fields["max_turns"] = request.max_turns
    if tools:
        fields["native_tools"] = list(tools)
    if artifact_dir is not None:
        fields["artifact_dir"] = artifact_dir
    if request.permissions == "user_cli":
        fields["workspace_trusted"] = request.workspace_trusted
    if request.approval_policy is not None:
        from . import _protocol_tables as tables
        if request.approval_policy not in tables.APPROVAL_POLICY["values"]:
            raise WireError("invalid_request", tables.APPROVAL_POLICY["invalid"])
        fields["approval_policy"] = request.approval_policy
    if request.approval_timeout_seconds is not None:
        fields["approval_timeout_seconds"] = _deadline(request.approval_timeout_seconds)
    if type(request.answer_deltas) is not bool:
        raise WireError(*invalid_selector("answer_deltas"))
    if request.answer_deltas:
        fields["answer_deltas"] = True
    if request.session != "ephemeral":
        if request.session != "persistent":
            raise _bad_request("Choose an ephemeral or persistent session.")
        fields["session"] = request.session
    if request.resume_session_id is not None:
        fields["resume_session_id"] = _optional_text(request.resume_session_id, "session ID")
    return fields


def _provider(value: object, *, launch: bool = False) -> Provider:
    if not isinstance(value, str) or value not in _PROVIDERS:
        if launch:
            raise WireError("unsupported_setting", "Choose the codex or claude provider.")
        raise _bad_request("The provider must be codex or claude.")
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
        raise _bad_request("The request exceeds the 8 MiB frame limit.")
    return data + b"\n"


def encode_run(run_id: str, request: RunRequest, executable: object = None) -> bytes:
    """Encode one complete run frame."""
    return prepare_run(run_id, request, executable)[0]


def prepare_run(run_id: str, request: RunRequest, executable: object) -> tuple[bytes, frozenset[str]]:
    """Encode a run and record the opt-ins carried by those exact bytes."""
    schema = request.output_schema
    prompt = request.prompt
    if not isinstance(prompt, Prompt) or not isinstance(prompt.content, str):
        raise _bad_request("Supply a Prompt with text for the provider.")
    if not isinstance(run_id, str) or not _RUN_ID.fullmatch(run_id):
        raise _bad_request("The run ID must be 1 to 128 safe characters.")
    if not isinstance(request.permissions, str):
        code = "invalid_request" if schema is not None else "unsupported_setting"
        raise WireError(code, "Unknown permission profile.")
    opt_ins = run_opt_ins(request)
    if prompt.images:
        opt_ins["images"] = [{"data": base64.b64encode(image.data).decode("ascii")} for image in prompt.images]
    model_fields = _model_fields(request)
    if type(request.model_literal) is not bool:
        raise _bad_request("model_literal must be a boolean.")
    model = model_fields["model"]
    if request.provider == "codex" and not request.model_literal and model and re.fullmatch(r"[a-z]+", model):
        model_fields.pop("model")
        opt_ins["model_selector"] = {"family": model}
    frame: dict[str, Any] = {
        "type": "run",
        "run_id": run_id,
        "provider": _provider(request.provider, launch=True),
        "cwd": _working_directory(request.cwd),
        "prompt": prompt.content,
        **model_fields,
        "permissions": request.permissions,
        "deadline_seconds": _deadline(request.deadline_seconds),
        **opt_ins,
    }
    if executable is not None:
        frame["executable"] = _argv(executable)
    line = _encode(frame)
    if schema is not None:
        snapshot = _snapshot_exact_object(schema, MAX_SCHEMA_BYTES)
        line = _outbound_line(line[:-2] + b',"output_schema":' + snapshot.compact() + b"}")
        opt_ins["output_schema"] = None
    if request.reports is not None:
        spec = _report_spec(request.reports)
        line = _outbound_line(line[:-2] + b',"reports":' + spec + b"}")
        opt_ins["reports"] = None
    features = frozenset(opt_ins)
    if "servers" in opt_ins.get("app_tools", {}):
        features |= {APP_TOOLS_MULTI_SERVER}
    return line, features


def _report_spec(spec: object) -> bytes:
    """Encode the frozen report types; the core checks names, counts and kinds."""
    types = spec.reports if isinstance(spec, ReportSpec) else None
    if not isinstance(types, tuple) or not all(
        isinstance(kind, ReportType) and isinstance(kind.name, str)
        and isinstance(kind.fields, Mapping)
        and all(isinstance(value, str) for value in kind.fields.values())
        for kind in types
    ):
        raise _bad_request("Describe reports with a ReportSpec of named ReportType entries.")
    value = {"reports": [{"name": kind.name, "fields": kind.fields} for kind in types]}
    return _snapshot_exact_object(value, MAX_REPORT_SPEC_BYTES).compact()


def encode_list_providers(
    include_usage: bool,
    deadline_seconds: float,
    executables: Mapping[Provider, object] | None = None,
    operation: str | None = None,
    include_models: bool = False,
) -> bytes:
    """Encode the `list_providers` frame, with its trailing newline."""
    if not isinstance(include_usage, bool):
        raise _bad_request("The usage option must be true or false.")
    frame: dict[str, Any] = {
        "type": "list_providers",
        "include_usage": include_usage,
        "deadline_seconds": _deadline(deadline_seconds),
    }
    if include_models and operation in (None, "run"):
        frame["include_models"] = True
        operation = "run"
    if operation is not None:
        if operation not in ("run", "interactive", "auth"):
            raise _bad_request("operation must be run, interactive or auth.")
        frame["operation"] = operation
    if executables is not None and not isinstance(executables, Mapping):
        raise _bad_request("The executable overrides must map providers to paths.")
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
            start = end + 1
            # No local holds the line, so the next one buffers only after the
            # caller has let go of this one.
            yield self._release()

    def _release(self) -> bytearray:
        line, self._buffer = self._buffer, bytearray()
        return line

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
# is checked for JSON syntax only, in the same single pass and without building
# it, so an unknown field with deep nesting or an out-of-range number cannot
# fail a frame. This matches the Rust codec (`src/core/crates/core/src/wire/members.rs`).


class _Syntax(Exception):
    """Internal: the text is not the JSON the frame needs."""


_STRING = r'"(?:[^"\\\x00-\x1f]++|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*+"'
_NUMBER = r"-?(?:0|[1-9][0-9]*+)(?:\.[0-9]++)?(?:[eE][+-]?[0-9]++)?"
# Runs of array brackets are one token, so a deeply nested extension costs
# one match per run instead of one per level.
_TOKEN = re.compile(
    rf"[ \t\n\r]*(?:({_STRING})|({_NUMBER}|true|false|null)"
    r"|(\[(?:[ \t\n\r]*\[)*+)|(\](?:[ \t\n\r]*\])*+)|([{},:]))"
)
_WHITESPACE = re.compile(r"[ \t\n\r]*")
_EXACT_NUMBER = re.compile(_NUMBER)


def _skip_space(text: str, pos: int) -> int:
    return _WHITESPACE.match(text, pos).end()  # type: ignore[union-attr]


class _JsonBuilder:
    """Build opaque JSON without consuming Python call stack per container."""

    def __init__(self) -> None:
        self.value: Any = None
        self.containers: list[dict | list] = []
        self.key = ""

    def append(self, value: Any) -> None:
        if not self.containers:
            self.value = value
        elif isinstance(parent := self.containers[-1], list):
            parent.append(value)
        else:
            parent[self.key] = value

    def push(self, container: dict | list) -> None:
        self.append(container)
        self.containers.append(container)

    def read_key(self, text: str, start: int, end: int) -> None:
        self.key, _ = _scalar_value(text, start)

    def read_scalar(self, text: str, start: int, end: int, is_string: bool) -> None:
        value, _ = _scalar_value(text, start)
        self.append(value)

    def push_arrays(self, count: int) -> None:
        for _ in range(count):
            self.push([])

    def close(self, delimiter: bytes, count: int = 1) -> None:
        del self.containers[-count:]


def _skip_value(text: str, pos: int, builder: _JsonBuilder | None = None) -> int:
    """Scan a JSON value, optionally retaining each of its parsed tokens."""
    stack = bytearray()  # the open containers, one byte each: "[" or "{"
    state = "value"
    while True:
        match = _TOKEN.match(text, pos)
        if match is None:
            raise _Syntax
        pos = match.end()
        kind = match.lastindex  # string, scalar, "[" run, "]" run, other
        punct = text[match.start(5)] if kind == 5 else ""
        opening = state in ("value", "array_start")
        if state == "colon":
            if punct != ":":
                raise _Syntax
            state = "value"
        elif state in ("key", "object_start") and kind == 1:
            if builder is not None:
                builder.read_key(text, match.start(1), match.end(1))
            state = "colon"
        elif state == "after" and punct == ",":
            state = "key" if stack.endswith(b"{") else "value"
        elif opening and kind == 3:
            count = text.count("[", match.start(3), match.end(3))
            if builder is not None:
                builder.push_arrays(count)
            stack += b"[" * count
            state = "array_start"
        elif opening and punct == "{":
            stack += b"{"
            if builder is not None:
                builder.push({})
            state = "object_start"
        elif opening and kind in (1, 2):
            if builder is not None:
                builder.read_scalar(text, match.start(kind), match.end(kind), kind == 1)
            if not stack:
                return pos
            state = "after"
        elif kind == 4 and state in ("array_start", "after"):
            count = text.count("]", match.start(4), match.end(4))
            if not stack.endswith(b"[" * count):
                raise _Syntax
            del stack[-count:]
            if builder is not None:
                builder.close(b"]", count)
            if not stack:
                return pos
            state = "after"
        elif (
            punct == "}" and state in ("object_start", "after") and stack.endswith(b"{")
        ):
            stack.pop()
            if builder is not None:
                builder.close(b"}")
            if not stack:
                return pos
            state = "after"
        else:
            raise _Syntax


# Parsing never signals, so the caller's traps cannot raise from here.
_QUIET = decimal.Context(traps=[])
# Shared codec bounds, independent of the decimal backend and build limits.
_MAX_DECIMAL_ADJUSTED = 999_999_999_999_999_999
_MIN_DECIMAL_EXPONENT = -1_999_999_999_999_999_997


def _parse_decimal(token: str) -> Decimal:
    """An exact Decimal, or ValueError for a number outside the wire range."""
    with decimal.localcontext(_QUIET):
        value = Decimal(token)
    # The pure Python backend accepts exponents the C constructor rejects.
    # Check the stored exponent before trailing-zero normalization, including
    # for zero, and the upper exponent after accounting for precision.
    if (
        not value.is_finite()
        or value.as_tuple().exponent < _MIN_DECIMAL_EXPONENT
        or value.adjusted() > _MAX_DECIMAL_ADJUSTED
    ):
        raise ValueError("number out of range")
    return value


def _parse_int(token: str) -> int | Decimal:
    # Python caps int(str) at 4300 digits. A longer integer stays exact as a
    # Decimal, which the field checks then reject by range.
    return int(token) if len(token) <= 18 else _parse_decimal(token)


def _reject_constant(name: str) -> None:
    raise ValueError(f"{name} is not JSON")


# Decimals keep every number exact, so no check runs after a lossy float.
_DECODER = json.JSONDecoder(
    parse_constant=_reject_constant, parse_int=_parse_int, parse_float=_parse_decimal
)


def _check_text(value: Any) -> None:
    """Reject lone surrogates, which no UTF-8 consumer can encode."""
    if isinstance(value, str):
        value.encode("utf-8")


def _scalar_value(text: str, pos: int) -> tuple[Any, int]:
    value, end = _DECODER.raw_decode(text, pos)
    _check_text(value)
    return value, end


def _read_exact_number(token: str) -> int | Decimal:
    """Check the wire bounds before converting a number to its public type."""
    if len(token) > _MAX_NUMBER_BYTES or not _EXACT_NUMBER.fullmatch(token):
        raise _Syntax
    _, _, explicit = token.lower().partition("e")
    if explicit and abs(int(explicit)) > 999:
        raise _Syntax
    value = _parse_decimal(token)
    if value.is_zero():
        return 0
    adjusted = value.adjusted()
    digits = value.as_tuple().digits
    # Strip trailing zeros without rounding in the caller's decimal context.
    significant = len(digits)
    while digits[significant - 1] == 0:
        significant -= 1
    if significant > 34 or not -308 <= adjusted <= 18:
        raise _Syntax
    if not _MIN_INTEGER <= value <= _MAX_INTEGER:
        raise _Syntax
    if adjusted >= significant - 1:
        return int(value)
    return value


@dataclass(frozen=True, repr=False, slots=True)
class _ExactPayload:
    """Keep the typed JSON and its compact wire bytes out of reprs."""

    _value: Any
    _compact: bytes

    def value(self) -> Any:
        return self._value

    def compact(self) -> bytes:
        return self._compact


class _ExactJsonBuilder(_JsonBuilder):
    """Build typed JSON and emit the same bounded compact form for either input."""

    def __init__(self, byte_limit: int) -> None:
        super().__init__()
        self._data = bytearray()
        self._byte_limit = byte_limit
        self._values_left = _MAX_EXACT_VALUES

    def payload(self) -> _ExactPayload:
        return _ExactPayload(self.value, bytes(self._data))

    @property
    def _remaining(self) -> int:
        return self._byte_limit - len(self._data)

    def _write(self, chunk: bytes) -> None:
        if len(chunk) > self._remaining:
            raise _Syntax
        self._data.extend(chunk)

    def _write_string(self, value: str) -> None:
        if len(value) + 2 > self._remaining:
            raise _Syntax
        self._write(json.dumps(value, ensure_ascii=False).encode("utf-8"))

    def _read_string(self, text: str, start: int, end: int) -> str:
        # A JSON escape consumes at most six input bytes per compact byte.
        if end - start > 6 * self._remaining + 2:
            raise _Syntax
        value, _ = _DECODER.raw_decode(text, start)
        return value

    def read_key(self, text: str, start: int, end: int) -> None:
        self.member(self._read_string(text, start, end))

    def member(self, key: str) -> None:
        parent = self.containers[-1]
        if key in parent:
            raise _Syntax
        if parent:
            self._write(b",")
        self._write_string(key)
        self._write(b":")
        self.key = key

    def append(self, value: Any) -> None:
        self._values_left -= 1
        if self._values_left < 0:
            raise _Syntax
        if self.containers and isinstance(parent := self.containers[-1], list) and parent:
            self._write(b",")
        super().append(value)

    def read_scalar(self, text: str, start: int, end: int, is_string: bool) -> None:
        if is_string:
            self.string(self._read_string(text, start, end))
        elif text[start] in "-0123456789":
            if end - start > _MAX_NUMBER_BYTES:
                raise _Syntax
            self.number(text[start:end])
        else:
            self.literal(_scalar_value(text, start)[0])

    def string(self, value: str) -> None:
        self.append(value)
        self._write_string(value)

    def number(self, token: str) -> None:
        value = _read_exact_number(token)
        self.append(value)
        self._write(b"0" if value == 0 else token.encode("ascii"))

    def literal(self, value: bool | None) -> None:
        self.append(value)
        self._write(json.dumps(value).encode("ascii"))

    def push(self, container: dict | list) -> None:
        if len(self.containers) == _MAX_EXACT_CONTAINERS:
            raise _Syntax
        super().push(container)
        self._write(b"[" if isinstance(container, list) else b"{")

    def close(self, delimiter: bytes, count: int = 1) -> None:
        super().close(delimiter, count)
        self._write(delimiter * count)

    def push_arrays(self, count: int) -> None:
        if count > _MAX_EXACT_CONTAINERS - len(self.containers):
            raise _Syntax
        super().push_arrays(count)


def _snapshot_exact_object(source: object, byte_limit: int) -> _ExactPayload:
    """Read caller-owned containers once and return a bounded wire snapshot."""
    builder = _ExactJsonBuilder(byte_limit)
    active: set[int] = set()
    # Keep the owners alive so a temporary container's identity cannot be reused.
    memo: dict[int, tuple[object, list[tuple[Any, Any]]]] = {}

    def visit_container(value: Mapping | list | tuple) -> None:
        identity = id(value)
        if identity in active:
            raise _Syntax
        active.add(identity)
        mapping = isinstance(value, Mapping)
        builder.push({} if mapping else [])
        saved = memo.get(identity)
        captured: list[tuple[Any, Any]] = []
        entries = saved[1] if saved is not None else (
            value.items() if mapping else enumerate(value)
        )
        # Capture entries incrementally so the wire limits also bound custom iterators.
        for key, item in entries:
            if saved is None:
                captured.append((key, item))
            if mapping:
                if not isinstance(key, str):
                    raise _Syntax
                builder.member(str.__str__(key))
            visit(item)
        builder.close(b"}" if mapping else b"]")
        if saved is None:
            memo[identity] = (value, captured)
        active.remove(identity)

    def visit(value: object) -> None:
        if isinstance(value, (Mapping, list, tuple)):
            visit_container(value)
        elif isinstance(value, str):
            builder.string(str.__str__(value))
        elif value is None or isinstance(value, bool):
            builder.literal(value)
        elif isinstance(value, int):
            integer = int.__int__(value)
            if not _MIN_INTEGER <= integer <= _MAX_INTEGER:
                raise _Syntax
            builder.number(str(integer))
        elif isinstance(value, float):
            builder.number(float.__repr__(value))
        elif isinstance(value, Decimal):
            # Keep the spelling independent of the caller's context capitals.
            builder.number(Decimal.__format__(value, "G"))
        else:
            raise _Syntax

    try:
        if isinstance(source, Mapping):
            visit(source)
            return builder.payload()
    except Exception:
        # Iterating a custom mapping can execute caller code and raise.
        pass
    raise _bad_request("The request payload must be a strict JSON object within its limits.")


Check = Callable[[object], bool]


@dataclass(frozen=True, slots=True)
class ByMember:
    """Top-level field whose shape depends on another frame member."""

    name: str
    fields: Mapping[str, "Field"]


@dataclass(frozen=True, slots=True)
class ExactPayload:
    """A strict nested JSON field with an inclusive compact byte limit."""

    byte_limit: int


# A field can hold a shaped object, an array of shaped objects or scalars,
# strict JSON, or arbitrary JSON (True).
Inner = (
    Mapping[str, "Field"] | tuple[Mapping[str, "Field"] | None] | ByMember | ExactPayload
    | Literal[True]
)


@dataclass(frozen=True, slots=True)
class Field:
    """One known frame member: how to check it and which parts to decode.

    The same table drives decoding (`inner` names the known members of an
    object or of each array item) and validation (`check`, `required`).
    """

    check: Check
    required: bool = True
    inner: Inner | None = None
    content_limit: int | None = None
    counts_as_content: bool = False
    unique: bool = False
    unsigned: bool = False
    strict_descendants_only: bool = False


def _exact_projection(field: Field) -> Field | None:
    """Keep the strict descendants of a value that the frame will discard."""
    inner = field.inner
    if isinstance(inner, ExactPayload):
        return Field(field.check, inner=inner)
    children = inner[0] if isinstance(inner, tuple) else inner
    if not isinstance(children, Mapping):
        return None
    if isinstance(children, _EveryMember):
        strict = _exact_projection(children._field)
        if strict is None:
            return None
        projected = _EveryMember(strict)
    else:
        projected = {
            name: strict for name, child in children.items()
            if (strict := _exact_projection(child)) is not None
        }
        if not projected:
            return None
    return Field(
        field.check, inner=(projected,) if isinstance(inner, tuple) else projected,
        strict_descendants_only=True,
    )


@dataclass(slots=True)
class _ByteBudget:
    remaining: int

    def consume(self, text: str, start: int, end: int) -> None:
        if end - start > self.remaining:
            raise _bad_frame("The core sent a session event over the tool data limit.")
        self.remaining -= len(text[start:end].encode("utf-8"))
        if self.remaining < 0:
            raise _bad_frame("The core sent a session event over the tool data limit.")


# The value of a member that is a container where the frame expects a scalar.
# No check accepts it, and it is never built.
_OPAQUE = object()


def _value(
    text: str, pos: int, field: Field, budget: _ByteBudget | None = None,
) -> tuple[Any, int]:
    pos = _skip_space(text, pos)
    if field.content_limit is not None:
        budget = _ByteBudget(field.content_limit)
    if field.counts_as_content and budget is not None:
        budget.consume(text, pos, _skip_value(text, pos))
    inner = field.inner
    if isinstance(inner, Mapping) and text.startswith("{", pos):
        return _members(text, pos, inner, budget)
    if isinstance(inner, tuple) and text.startswith("[", pos):
        return _items(text, pos, inner[0], budget)
    if isinstance(inner, ExactPayload):
        exact = _ExactJsonBuilder(inner.byte_limit)
        end = _skip_value(text, pos, exact)
        return exact.payload(), end
    if inner is True:
        builder = _JsonBuilder()
        end = _skip_value(text, pos, builder)
        return builder.value, end
    if field.strict_descendants_only or text.startswith(("{", "["), pos):
        return _OPAQUE, _skip_value(text, pos)
    value, end = _scalar_value(text, pos)
    if field.unsigned and re.fullmatch(r"(?:0|[1-9][0-9]*)", text[pos:end]) is None:
        raise _Syntax
    return value, end


def _expect(text: str, pos: int, *tokens: str) -> tuple[str, int]:
    """Skip whitespace and consume one of `tokens`."""
    pos = _skip_space(text, pos)
    for token in tokens:
        if text.startswith(token, pos):
            return token, pos + 1
    raise _Syntax


def _at(text: str, pos: int, token: str) -> bool:
    return text.startswith(token, _skip_space(text, pos))


def _key(text: str, pos: int) -> tuple[str, int]:
    """Read a member name and its colon."""
    pos = _skip_space(text, pos)
    if not text.startswith('"', pos):
        raise _Syntax
    key, pos = _DECODER.raw_decode(text, pos)
    return key, _expect(text, pos, ":")[1]


def _store(
    text: str, pos: int, key: str, field: Field | None, members: dict[str, Any],
    budget: _ByteBudget | None = None,
) -> int:
    """Decode a known member into `members`, or skip an unknown one."""
    if field is None:
        return _skip_value(text, _skip_space(text, pos))
    if (field.unique or isinstance(field.inner, ExactPayload)) and key in members:
        raise _Syntax
    _check_text(key)
    members[key], pos = _value(text, pos, field, budget)
    return pos


def _members(
    text: str, pos: int, fields: Mapping[str, Field], budget: _ByteBudget | None,
) -> tuple[dict, int]:
    members: dict[str, Any] = {}
    # A capped object charges the retained values. Only strict descendants
    # need to be decoded in overwritten values.
    pending: dict[str, tuple[int, Field]] | None = {} if budget is not None else None
    _, pos = _expect(text, pos, "{")
    if _at(text, pos, "}"):
        return members, _expect(text, pos, "}")[1]
    while True:
        key, pos = _key(text, pos)
        field = fields.get(key)
        if pending is None or field is None or isinstance(field.inner, ExactPayload):
            pos = _store(text, pos, key, field, members, budget)
        else:
            prior = pending.get(key)
            if prior is not None and (strict := _exact_projection(prior[1])) is not None:
                _value(text, prior[0], strict)
            start = _skip_space(text, pos)
            pending[key] = (start, field)
            pos = _skip_value(text, start)
        token, pos = _expect(text, pos, ",", "}")
        if token == "}":
            if pending is not None:
                for key, (start, field) in pending.items():
                    _store(text, start, key, field, members, budget)
            return members, pos


def _items(
    text: str, pos: int, fields: Mapping[str, Field] | None, budget: _ByteBudget | None,
) -> tuple[list, int]:
    items: list[Any] = []
    _, pos = _expect(text, pos, "[")
    if _at(text, pos, "]"):
        return items, _expect(text, pos, "]")[1]
    while True:
        pos = _skip_space(text, pos)
        if fields is None:  # an array of scalars; a container stays opaque
            item, pos = _value(text, pos, _SCALAR)
        elif text.startswith("{", pos):
            item, pos = _members(text, pos, fields, budget)
        else:  # not an object: the checks reject it, so only its syntax matters
            item, pos = _OPAQUE, _skip_value(text, pos)
        items.append(item)
        token, pos = _expect(text, pos, ",", "]")
        if token == "]":
            return items, pos


def _read(text: str, tables: Mapping[str, Mapping[str, Field]]) -> dict | None:
    """Decode the known members of the frame in `text`, or None.

    `tables` maps each frame type to its fields. Members that precede `type`
    are scanned without saving offsets and decoded after the table is known.
    The members of other frame types are unknown.
    """
    members: dict[str, Any] = {}
    fields: Mapping[str, Field] = {}
    deferred: dict[str, tuple[int, ByMember, bool]] = {}
    overwritten: dict[str, tuple[int, Field]] = {}

    def store(key: str, pos: int) -> int:
        field = fields.get(key)
        if field is not None and isinstance(field.inner, ByMember):
            deferred[key] = (pos, field.inner, key in deferred)
            return _skip_value(text, _skip_space(text, pos))
        return _store(text, pos, key, field, members)

    def check_prior(key: str, pos: int) -> int:
        retained = overwritten.get(key)
        if retained is not None and pos < retained[0]:
            return _value(text, pos, retained[1])[1]
        return _skip_value(text, _skip_space(text, pos))

    def revisit(stop: int, project: Callable[[str, int], int]) -> None:
        pos = first
        while pos < stop:
            key, start = _key(text, pos)
            if start >= stop:
                break
            _, pos = _expect(text, project(key, start), ",", "}")

    try:
        _, first = _expect(text, _skip_space(text, 0), "{")
        pos = first
        while True:
            key, start = _key(text, pos)
            if key == "type":
                if key in members:
                    raise _Syntax  # two types
                end = _store(text, start, key, _TYPE, members)
                kind = members["type"]
                fields = tables.get(kind, {}) if isinstance(kind, str) else {}
                revisit(pos, store)
            else:
                end = store(key, start)
            token, pos = _expect(text, end, ",", "}")
            if token == "}":
                break
        if "type" not in members or _skip_space(text, pos) != len(text):
            return None
        for name, (start, choice, repeated) in deferred.items():
            key = members.get(choice.name)
            field = choice.fields.get(key) if isinstance(key, str) else None
            if repeated and field is not None:
                if isinstance(field.inner, ExactPayload):
                    raise _Syntax
                if (strict := _exact_projection(field)) is not None:
                    overwritten[name] = (start, strict)
            _store(text, start, name, field, members)
        if overwritten:
            # Only a resolved strict descendant needs materializing from a discarded value.
            revisit(max(start for start, _ in overwritten.values()), check_prior)
    except (_Syntax, ValueError, RecursionError):
        return None
    return members


# Field checks --------------------------------------------------------------


def _is_str(value: object) -> bool:
    return isinstance(value, str)


def _is_nonempty_str(value: object) -> bool:
    return isinstance(value, str) and value != ""


def _is_optional_str(value: object) -> bool:
    return value is None or isinstance(value, str)


def _is_bool(value: object) -> bool:
    return isinstance(value, bool)


def _is_object(value: object) -> bool:
    return isinstance(value, dict)


def _is_optional_object(value: object) -> bool:
    return value is None or isinstance(value, dict)


def _is_list(value: object) -> bool:
    return isinstance(value, list)


def _is_protocol_token(value: object) -> bool:
    return type(value) is int  # the integer token, not 1.0 or 1e0


def _one_of(*choices: str) -> Check:
    return lambda value: isinstance(value, str) and value in choices


def _matches(pattern: re.Pattern[str]) -> Check:
    return lambda value: isinstance(value, str) and bool(pattern.fullmatch(value))


def _whole(minimum: int, maximum: int = MAX_COUNT) -> Check:
    """A mathematical integer between the given bounds, as JSON Schema
    counts them: 1.0 is one. The test is exact and runs before any conversion."""

    def check(value: object) -> bool:
        if type(value) is int:
            return minimum <= value <= maximum
        if type(value) is Decimal:
            return minimum <= value <= maximum and value == value.to_integral_value()
        return False

    return check


def _is_feature_list(value: object) -> bool:
    matches = _matches(_FEATURE)
    return isinstance(value, list) and all(map(matches, value)) and len(set(value)) == len(value)


def _is_percent(value: object) -> bool:
    return type(value) in (int, Decimal) and 0 <= value <= 100  # type: ignore[operator]


class _EveryMember(dict):
    """Fields of an object with free member names, which all share `field`."""

    def __init__(self, field: Field):
        super().__init__()
        self._field = field

    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return self._field


_FORBIDDEN = Field(lambda value: False, required=False)  # the schema's `not`
_SCALAR = Field(lambda value: True)  # an array item, checked by its array
_FEATURE_LIST = Field(_is_feature_list, required=False, inner=(None,))

_ERROR = {
    "code": Field(_one_of(*(_protocol_tables.ERROR_CODES | _protocol_tables.RUN_ONLY_ERROR_CODES))),
    "message": Field(_is_nonempty_str),
    "reason": Field(_is_nonempty_str, required=False),
    "tool": Field(_matches(re.compile(r"[A-Za-z][A-Za-z0-9_]{0,63}")), required=False),
    "remedy": Field(_is_nonempty_str, required=False),
    "resets_at": Field(_is_nonempty_str, required=False),
}
_OPTIONAL_ERROR = Field(_is_optional_object, inner=_ERROR)
_INVENTORY_ERROR = Field(
    _is_optional_object,
    inner={**_ERROR, **{key: _FORBIDDEN for key in ("reason", "tool", "remedy", "resets_at")}, "code": Field(_one_of(*(_protocol_tables.ERROR_CODES - (_OPT_IN_ERROR_CODES.keys() | {"limit_unsupported"}))))},
)
class _ClosedMembers(dict[str, Field]):
    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return super().get(key, _FORBIDDEN)


_USAGE_COUNTS = tuple(RunUsage.__dataclass_fields__)
_USAGE_COUNT = _whole(0)
_USAGE_SUMMARY = Field(_is_object, required=False, inner=_ClosedMembers({
    name: Field(lambda value: value is None or _USAGE_COUNT(value), required=False)
    for name in _USAGE_COUNTS
}))
_INVENTORY_LABEL = Field(lambda value: isinstance(value, str) and 0 < len(value) <= 256
                         and all(ord(c) >= 32 and not 127 <= ord(c) <= 159 for c in value))
_INVENTORY_NAMES = Field(
    lambda value: value is None or isinstance(value, list) and len(value) <= 1024
    and all(_INVENTORY_LABEL.check(item) for item in value),
    inner=(None,),
)
_TOOL_INVENTORY = Field(_is_object, required=False, inner=_ClosedMembers({
    "native_tools": _INVENTORY_NAMES,
    "mcp_servers": Field(lambda value: isinstance(value, list) and len(value) <= 128, inner=(_ClosedMembers({
        "name": _INVENTORY_LABEL,
        "status": _INVENTORY_LABEL,
        "source": Field(lambda value: value is None or _INVENTORY_LABEL.check(value)),
        "tools": _INVENTORY_NAMES,
    }),)),
}))
_APP_TOOL = Field(_is_object, required=False, inner=_ClosedMembers({
    "server": Field(app_server_name, required=False),
    "name": Field(_matches(re.compile(r"[a-z][a-z0-9_]{0,63}"))),
    "call_id": _INVENTORY_LABEL,
    "phase": Field(_one_of("call", "result", "denied")),
    "is_error": Field(_is_bool, required=False),
}))
_AUTH_SOURCE = Field(_one_of(*_protocol_tables.AUTH_SOURCES), required=False, unique=True)
_RESULT = {
    "auth_source": _AUTH_SOURCE,
    "tool_inventory": _TOOL_INVENTORY,
    "usage_summary": _USAGE_SUMMARY,
    "image_cleanup_error": Field(_is_object, required=False, unique=True, inner=_ClosedMembers({
        "code": Field(_one_of("image_cleanup_failed"), unique=True),
        "reason": Field(_one_of("process_unsettled", "private_residue"), unique=True),
    })),
    "limits_hit": Field(lambda value: value == ["max_turns"], required=False, inner=(None,), unique=True),
    "partial_text": Field(
        lambda value: isinstance(value, str) and len(value) <= 4 * 1024 * 1024,
        required=False, unique=True,
    ),
    "run_id": Field(_matches(_RUN_ID)),
    "provider": Field(_one_of(*_PROVIDERS)),
    "status": Field(_one_of(*_RUN_STATUSES)),
    "text": Field(_is_optional_str),
    "error": _OPTIONAL_ERROR,
    "native_session_id": Field(_is_optional_str, required=False),
    "actual_model": Field(_is_optional_str, required=False),
    "resolved_model": Field(_is_str, required=False),
    "usage": Field(
        _is_optional_object, required=False, inner=_EveryMember(Field(_whole(0)))
    ),
    "artifacts": Field(lambda value: _is_list(value) and bool(value), required=False, inner=({
        "path": Field(_is_nonempty_str),
        "media_type": Field(_matches(re.compile(r"image/[a-zA-Z0-9.+-]+"))),
        "byte_count": Field(_whole(1)),
    },)),
    "structured_output": Field(
        _is_object, required=False, inner=ExactPayload(MAX_STRUCTURED_OUTPUT_BYTES)
    ),
}
_WINDOW = {
    "kind": Field(_one_of(*_LIMIT_KINDS)),
    "used_percent": Field(_is_percent),
    "resets_at": Field(_is_optional_str),
    "window_minutes": Field(_whole(1)),
}
_RESULT["usage_readings"] = Field(
    lambda value: _is_list(value) and 1 <= len(value) <= 2,
    required=False, unique=True, inner=(_ClosedMembers({
        name: Field(field.check, unique=True) for name, field in _WINDOW.items()
    }),),
)
_PROVIDER_INFO = {
    "auth_source": _AUTH_SOURCE,
    "models": Field(lambda value: _is_list(value) and len(value) <= 512, required=False, inner=(_ClosedMembers({
        "id": Field(_is_nonempty_str),
        "model": Field(_is_nonempty_str),
        "display_name": Field(_is_nonempty_str),
        "effort_levels": Field(lambda value: _is_list(value) and all(map(_is_nonempty_str, value)), inner=(None,)),
        "context_window": Field(lambda value: value is None or _whole(1)(value)),
        "aliases": Field(lambda value: _is_list(value) and all(map(_is_nonempty_str, value)), inner=(None,)),
    }),)),
    "model_catalog_error": Field(_is_object, required=False, inner=_ERROR),
    "provider": Field(_one_of(*_PROVIDERS)),
    "executable": Field(_is_optional_str),
    "version": Field(_is_optional_str),
    "compatible": Field(_is_bool),
    "auth_status": Field(_one_of(*_AUTH_STATUSES)),
    "plan": Field(_is_optional_str),
    "limits": Field(_is_list, inner=(_WINDOW,)),
    "usage_status": Field(_one_of(*_USAGE_STATUSES)),
    "error": _INVENTORY_ERROR,
    "features": _FEATURE_LIST,
    "feature_checks": Field(_is_object, required=False, inner=ExactPayload(MAX_INBOUND_FRAME_BYTES)),
    "operation_facts_v1": Field(_is_object, required=False, inner=ExactPayload(MAX_INBOUND_FRAME_BYTES)),
}
_HELLO = {
    "protocol": Field(_is_protocol_token),
    "core_version": Field(_matches(_CORE_VERSION)),
    "features": _FEATURE_LIST,
}
_EVENT = {
    "tool_inventory": _TOOL_INVENTORY,
    "app_tool": _APP_TOOL,
    "run_id": Field(_matches(_RUN_ID)),
    "provider": Field(_one_of(*_PROVIDERS)),
    "sequence": Field(_whole(1)),
    "kind": Field(_one_of(*_EVENT_KINDS, *_OPT_IN_EVENT_KINDS)),
    "usage_summary": _USAGE_SUMMARY,
    "text": Field(_is_optional_str, required=False),
    "activity": Field(_is_optional_str, required=False),
    "report": Field(_is_object, required=False, inner=ExactPayload(MAX_REPORT_BYTES)),
}
# `finished` differs by operation. The other operation's member is forbidden
# and `truncated` belongs to runs only, so an inventory skips it like any
# unknown member.
_FINISHED = {
    "run": {
        "result": Field(_is_object, inner=_RESULT),
        "truncated": Field(_is_bool, required=False),
        "providers": _FORBIDDEN,
        "session": _FORBIDDEN,
        "auth": _FORBIDDEN,
        "workspace_trust": _FORBIDDEN, "install_cli": _FORBIDDEN, "cli_update": _FORBIDDEN,
    },
    "inventory": {
        "providers": Field(_is_list, inner=(_PROVIDER_INFO,)),
        "result": _FORBIDDEN,
        "session": _FORBIDDEN,
        "auth": _FORBIDDEN,
        "workspace_trust": _FORBIDDEN, "install_cli": _FORBIDDEN, "cli_update": _FORBIDDEN,
    },
}
# The tables of each operation, by frame type.
_TABLES = {
    operation: {"hello": _HELLO, "event": _EVENT, "finished": finished}
    for operation, finished in _FINISHED.items()
}
_TYPE = Field(_is_str)


def _validate(values: object, label: str, fields: Mapping[str, Field]) -> None:
    """Check `values` against `fields`, including nested objects and items."""
    if not isinstance(values, dict):
        raise _bad_frame(f"The core sent an invalid {label}.")
    for name, field in fields.items():
        if field.required and name not in values:
            raise _bad_frame(f"The core sent an invalid {label} ({name}).")
    for name, value in values.items():
        field = fields.get(name)
        if field is None:
            continue
        if isinstance(value, _ExactPayload):
            value = value.value()
        if not field.check(value):
            # Free member names, such as usage keys, came from the frame.
            member = f" ({name})" if name in fields else ""
            raise _bad_frame(f"The core sent an invalid {label}{member}.")
        if isinstance(field.inner, Mapping) and isinstance(value, dict):
            _validate(value, name, field.inner)
        elif isinstance(field.inner, tuple) and field.inner[0] and isinstance(value, list):
            for item in value:
                _validate(item, name, field.inner[0])


def parse_frame(
    line: bytes | bytearray,
    operation: str = "run",
    *,
    tables: Mapping[str, Mapping[str, Field]] | None = None,
) -> dict[str, Any]:
    """Decode one line: strict UTF-8 JSON object with a string `type`.

    Decode the frame type's known members from the operation's tables.
    An additional operation may supply its own tables. This step checks
    syntax; the caller checks field values.
    """
    if len(line) + 1 > MAX_INBOUND_FRAME_BYTES:
        raise _bad_frame("The core sent a frame over the 32 MiB limit.")
    try:
        text: str | None = line.decode("utf-8")
    except UnicodeDecodeError:
        text = None
    frame = None if text is None else _read(text, _TABLES[operation] if tables is None else tables)
    if frame is None or not isinstance(frame["type"], str):
        raise _bad_frame("The core sent a frame that is not a typed UTF-8 JSON object.")
    return frame


# Inbound frames to public models -------------------------------------------


@dataclass(frozen=True, slots=True)
class Hello:
    """The first frame of every core, already checked."""

    protocol: int
    core_version: str
    features: tuple[str, ...] = ()


def _decode_hello(frame: dict[str, Any]) -> Hello:
    if frame["protocol"] != PROTOCOL_VERSION:
        raise _bad_frame("The core speaks an unsupported protocol version.")
    return Hello(frame["protocol"], frame["core_version"], tuple(frame.get("features", ())))


def _next_sequence(value: int | Decimal, previous: int) -> int:
    sequence = int(value)
    if sequence != previous + 1:
        raise _bad_frame("The core skipped or repeated an event sequence.")
    return sequence


@dataclass(frozen=True, slots=True)
class Finished:
    """The last frame: a run result or the inventory, per the operation.

    `truncated` is the core's own writer overflow and only a run reports it.
    """

    result: RunResult | tuple[ProviderInfo, ...] | SessionResult | AuthResult | WorkspaceTrustResult | InstallResult | CliUpdateCheck | CliUpdateResult
    truncated: bool = False
    opt_ins: frozenset[str] = frozenset()
    synthesized: bool = False


def _run_error(raw: dict[str, str] | None) -> RunError | None:
    return None if raw is None else RunError(
        raw["code"], raw["message"], raw.get("reason"), raw.get("tool"), raw.get("remedy"),
        _timestamp(raw.get("resets_at")),
    )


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


def _run_usage(raw: dict[str, Any]) -> RunUsage:
    return RunUsage(**{name: int(value) for name, value in raw.items() if value is not None})


def _tool_inventory(raw: dict[str, Any]) -> ToolInventory:
    def names(value):
        if value is not None and len(set(value)) != len(value):
            raise _bad_frame("The core sent duplicate tool names.")
        return None if value is None else tuple(value)

    servers = tuple(McpServer(item["name"], item["status"], item["source"], names(item["tools"]))
                    for item in raw["mcp_servers"])
    if len({server.name for server in servers}) != len(servers):
        raise _bad_frame("The core sent duplicate MCP servers.")
    return ToolInventory(names(raw["native_tools"]), servers)


def _run_result(raw: dict[str, Any], run_id: str, provider: Provider, readings=()) -> RunResult:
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
    cutoff = error is not None and error["code"] == "limit_turns"
    expected_limit_fields = {"limits_hit", "partial_text"} if cutoff else set()
    if (expected_limit_fields != raw.keys() & {"limits_hit", "partial_text"}
            or cutoff and provider != "claude"):
        raise _bad_frame("The core sent an inconsistent native turn cutoff.")
    cleanup = raw.get("image_cleanup_error")
    if (cleanup is not None and error is None) or (
        error is not None and error["code"] == "image_cleanup_failed" and cleanup is None
    ):
        raise _bad_frame("The core sent an inconsistent image cleanup outcome.")
    usage = raw.get("usage")
    summary = _run_usage(raw["usage_summary"]) if "usage_summary" in raw else None
    if summary == RunUsage():
        raise _bad_frame("The core sent a terminal usage summary without a count.")
    output = raw.get("structured_output")
    artifacts = tuple(
        RunArtifact(Path(item["path"]), item["media_type"], int(item["byte_count"]))
        for item in raw.get("artifacts", ())
    )
    if any(not item.path.is_absolute() or "\0" in str(item.path) for item in artifacts) or (
        len({item.path for item in artifacts}) != len(artifacts)
    ):
        raise _bad_frame("The core sent invalid artifact paths.")
    return RunResult(
        run_id=run_id,
        provider=provider,
        status=raw["status"],
        text=raw["text"],
        error=_run_error(error),
        native_session_id=raw.get("native_session_id"),
        actual_model=raw.get("actual_model"),
        resolved_model=raw.get("resolved_model"),
        auth_source=raw.get("auth_source"),
        usage=None if usage is None else {key: int(n) for key, n in usage.items()},
        structured_output=None if output is None else output.value(),
        artifacts=artifacts,
        usage_summary=summary,
        limits_hit=tuple(raw.get("limits_hit", ())),
        partial_text=raw.get("partial_text"),
        tool_inventory=_tool_inventory(raw["tool_inventory"]) if "tool_inventory" in raw else None,
        usage_readings=readings,
        image_cleanup_error=None if cleanup is None else RunError(
            "image_cleanup_failed", "Image processing could not be fully cleaned up.", reason=cleanup["reason"],
        ),
    )


def _rate_limit(raw: dict[str, Any]) -> RateLimitWindow:
    return RateLimitWindow(
        kind=raw["kind"],
        used_percent=float(raw["used_percent"]),
        resets_at=_timestamp(raw["resets_at"]),
        window_minutes=int(raw["window_minutes"]),
    )


def _feature_checks(raw: dict) -> tuple:
    """Validate known candidate facts and freeze them without retaining extensions."""
    from ._run_rules import freeze_facts
    if isinstance(raw.get("feature_checks"), _ExactPayload):
        raw = {**raw, "feature_checks": raw["feature_checks"].value()}
    try:
        return freeze_facts(raw)
    except (ValueError, TypeError, KeyError):
        raise _bad_frame("The core reported invalid feature checks.") from None


def _auth_detection(raw: dict[str, Any]) -> tuple[str | None, str]:
    from ._run_rules import AUTH_DETECTION_REASONS

    facts = raw["operation_facts_v1"]
    if isinstance(facts, _ExactPayload):
        facts = facts.value()
    auth = facts.get("auth")
    if type(auth) is not dict or set(auth) != {"reason", "minimum_version"}:
        raise _bad_frame("The core reported invalid auth detection facts.")
    reason, minimum = auth["reason"], auth["minimum_version"]
    triplet = r"(?:0|[1-9][0-9]{0,8})(?:\.(?:0|[1-9][0-9]{0,8})){2}"
    error = raw["error"]
    if (type(minimum) is not str or re.fullmatch(triplet, minimum) is None
            or reason is not None and (type(reason) is not str or reason not in AUTH_DETECTION_REASONS)
            or (reason is None) != (error is None)
            or raw["compatible"] != (reason is None)):
        raise _bad_frame("The core reported invalid auth detection facts.")
    if reason is None:
        return reason, minimum

    legacy = {"cli_missing": "cli_missing", "cli_too_old": "unsupported_setting",
              "unsupported_setting": "unsupported_setting"}
    code = error["code"]
    if (reason in legacy and code != legacy[reason]
            or reason == "auth_check_failed" and code in legacy.values()):
        raise _bad_frame("The core reported inconsistent auth detection errors.")
    if reason == "cli_missing" and (raw["version"] is not None or raw["executable"] is not None):
        raise _bad_frame("The core reported an executable for a missing CLI.")
    if reason == "cli_too_old":
        stable = rf"({triplet})(?:\+(.{{1,41}}))?"
        banner = rf"codex-cli {stable}" if raw["provider"] == "codex" else rf"{stable} \(Claude Code\)"
        match = re.fullmatch(banner, raw["version"] or "")
        if (not raw["executable"] or match is None
                or match[2] is not None and re.fullmatch(_CLI_BUILD_METADATA, match[2]) is None
                or tuple(map(int, match[1].split("."))) >= tuple(map(int, minimum.split(".")))):
            raise _bad_frame("The core reported invalid evidence for an outdated CLI.")
    return reason, minimum


def _gui_auth_status(provider, facts, detection, compatible):
    from ._auth import _TERMINAL_REMEDY
    from ._models import FeatureStatus
    from ._run_rules import AUTH_DETECTION_REASONS

    remedies = {
        **AUTH_DETECTION_REASONS,
        "unqualified_platform": _TERMINAL_REMEDY,
        "desktop_unavailable": _TERMINAL_REMEDY,
        "unsupported_provider": None,
    }
    if type(facts) is not dict or set(facts) != {"reason"}:
        raise _bad_frame("The core reported invalid GUI auth facts.")
    reason = facts["reason"]
    if (reason is not None and (type(reason) is not str or reason not in remedies)
            or (reason == "unsupported_provider") != (provider == "codex")
            or reason is None and not compatible):
        raise _bad_frame("The core reported inconsistent GUI auth facts.")
    codes = {"desktop_unavailable": "auth_terminal_required",
             "unsupported_provider": "unsupported_setting"}
    return FeatureStatus(
        "gui_sign_in", reason is None, codes.get(reason, reason),
        None if reason is None else "GUI sign-in is unavailable.",
        minimum_version=detection[1] if provider == "claude" else None,
        deferred_checks=("browser", "callback") if reason is None else (),
        reason=reason, remedy=remedies.get(reason),
    )


def _provider_info(raw: dict[str, Any], provider: Provider) -> ProviderInfo:
    if raw["provider"] != provider:
        raise _bad_frame("The core must report codex and claude, in that order.")
    executable = raw["executable"]
    detection = _auth_detection(raw) if "operation_facts_v1" in raw else None
    error = _run_error(raw["error"])
    if detection is not None and detection[0] == "cli_too_old":
        assert error is not None  # checked with the extension
        error = RunError("cli_too_old", error.message)
    result = ProviderInfo(
        provider=provider,
        executable=None if executable is None else Path(executable),
        version=raw["version"],
        compatible=raw["compatible"],
        auth_status=raw["auth_status"],
        auth_source=raw.get("auth_source"),
        plan=raw["plan"],
        limits=tuple(map(_rate_limit, raw["limits"])),
        usage_status=raw["usage_status"],
        error=error,
        features=tuple(raw.get("features", ())),
        models=None if "models" not in raw else tuple(
            ModelInfo(row["id"], row["model"], row["display_name"], tuple(row["effort_levels"]),
                      row["context_window"], tuple(row["aliases"])) for row in raw["models"]
        ),
        model_catalog_error=_run_error(raw.get("model_catalog_error")),
    )

    object.__setattr__(result, "_feature_checks", _feature_checks(raw))
    object.__setattr__(result, "_auth_detection", detection)
    if detection is not None:
        from ._install import availability

        facts = raw["operation_facts_v1"]
        if isinstance(facts, _ExactPayload):
            facts = facts.value()
        if "gui_sign_in" in facts:
            object.__setattr__(result, "_gui_auth", _gui_auth_status(
                provider, facts["gui_sign_in"], detection, result.compatible,
            ))
        if "install_cli" in facts:
            object.__setattr__(result, "installer", availability(provider, facts["install_cli"]))
    return result


def _inventory(entries: list[dict[str, Any]]) -> tuple[ProviderInfo, ...]:
    if len(entries) != len(_PROVIDERS):
        raise _bad_frame("The core must report codex and claude, in that order.")
    return tuple(map(_provider_info, entries, _PROVIDERS))


class InboundFrames:
    """Checks the frames of one operation, in order, and converts them.

    Pass the run's ID and provider for a run, nothing for an inventory, and
    the opt-in request fields the request carries (a name that is no such
    field stands for a feature of that name, for tests). `accept` takes each
    line from `LineReader` and returns `Hello`, then a `RunEvent` per event
    (still numbered by the wire), then `Finished`. After `Finished` it
    rejects every frame; the caller ignores them.

    `hello` must list the feature of every opt-in field, so a request never
    reaches a core that would skip one, and the core may send an opt-in value
    only for a request that carried its field.
    """

    def __init__(
        self,
        run_id: str | None = None,
        provider: Provider | None = None,
        opt_ins: frozenset[str] = frozenset(),
        reports: ReportSpec | None = None,
        *,
        thresholds=None,
        on_unavailable="refuse",
    ):
        self._run = None if run_id is None or provider is None else (run_id, provider)
        self._opt_ins = opt_ins
        self._thresholds = thresholds or {}
        self._on_unavailable = on_unavailable
        self._operation_facts = False
        # The request's frozen types, so every report is checked against them.
        self._reports = {} if reports is None else {
            kind.name: dict(kind.fields) for kind in reports.reports
        }
        self._operation = "inventory" if self._run is None else "run"
        self._greeted = False
        self._finished = False
        self._last_sequence = 0
        self._controls = None
        self._tables = _TABLES[self._operation]
        if "workspace_trusted" in opt_ins and not {"images", "max_used_percent"} & opt_ins:
            from ._session_wire import SessionFrames, _TABLES as session_tables
            self._tables = {**self._tables, "session_event": session_tables["session_event"], "commands_done": session_tables["commands_done"]}
            self._controls = SessionFrames(*self._run, ephemeral=True, configured_run=True)
            self._controls._greeted = True

    def select_operation_facts(self) -> None:
        """Require the extension on every entry after the request opts in."""
        self._operation_facts = True

    def select_tool_inventory(self) -> None:
        """Permit typed inventory updates after feature negotiation."""
        self._opt_ins |= {"tool_inventory"}

    def select_run_usage(self) -> None:
        """Register the optional extension before sending the run request."""
        self._opt_ins |= {"run_usage"}

    def select_credit(self, enabled: bool) -> None:
        """Use the shared command ledger for configured run controls."""
        assert self._controls is not None
        self._controls.select_credit(enabled)

    def command_sent(self, command_id: str, closing: bool) -> None:
        """Record configured reply transmission before it reaches stdin."""
        assert self._controls is not None
        self._controls.command_sent(command_id, closing)

    def accept(self, line: bytes | bytearray) -> Hello | RunEvent | Finished | dict[str, Any]:
        frame = parse_frame(line, tables=self._tables)
        kind = frame["type"]
        if kind in ("session_event", "commands_done"):
            if not self._greeted or self._finished or "workspace_trusted" not in self._opt_ins:
                raise _bad_frame("The core sent an unsolicited run control frame.")
            assert self._controls is not None
            self._controls._sequence = self._last_sequence
            control = self._controls.accept(line)
            if kind == "commands_done":
                return control
            if control["kind"] not in ("approval_request", "approval_resolved", "command_result", "notice"):
                raise _bad_frame("The core sent an unsupported run control frame.")
            self._last_sequence = self._controls._sequence
            return control
        expected = ("event", "finished") if self._greeted else ("hello",)
        if self._finished or kind not in expected:
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, kind, _TABLES[self._operation][kind])
        handler = {"hello": self._hello, "event": self._event, "finished": self._finish}
        return handler[kind](frame)

    def _hello(self, frame: dict[str, Any]) -> Hello:
        hello = _decode_hello(frame)
        for field, bit, code in (
            ("max_used_percent", "usage_headroom", "limit_unsupported"),
            ("images", "image_input", "unsupported_input"),
            (APP_TOOLS_MULTI_SERVER, APP_TOOLS_MULTI_SERVER, "unsupported_setting"),
            ("system_prompt", APP_TOOLS_SYSTEM_PROMPT, "unsupported_setting"),
            ("model_selector", "codex_model_aliases", "model_catalog_unavailable"),
            ("model_catalog", "model_catalog", "model_catalog_unavailable"),
        ):
            if field in self._opt_ins and bit not in hello.features:
                raise MissingCoreFeature(code, f"The core does not support {bit}. Upgrade the SDK and core together.")
        if "max_turns" in self._opt_ins and "max_turns" not in hello.features:
            from ._run_rules import TURN_LIMIT_UPGRADE

            raise MissingCoreFeature(
                "limit_unsupported", "The core does not support max_turns.", remedy=TURN_LIMIT_UPGRADE,
            )
        if "approval_policy" in self._opt_ins and "approval_policy" not in hello.features:
            raise MissingCoreFeature("core_error", "The core does not support approval_policy. Upgrade the SDK and bundled core together.")
        if "native_tools" in self._opt_ins and "native_tools" not in hello.features:
            message = _protocol_tables.NATIVE_TOOL_RULES["messages"]["worker"]
            raise MissingCoreFeature("core_error", message, "worker", "native_tools", message)
        # An older core would refuse the tool with words that do not name the remedy.
        if "artifact_dir" in self._opt_ins and "image_generation" not in hello.features:
            message = _protocol_tables.NATIVE_TOOL_RULES["messages"]["worker"]
            raise MissingCoreFeature("core_error", message, "worker", "image_generation", message)
        needed = {_OPT_IN_FIELDS.get(name, name) for name in self._opt_ins}
        if not needed <= set(hello.features):
            raise _bad_frame("The core does not support a feature the request uses.")
        self._greeted = True
        return hello

    def _solicited(self, field: str | None) -> None:
        """Reject an opt-in value whose request field the request did not carry."""
        if field is not None and field not in self._opt_ins:
            raise _bad_frame("The core sent a value the request did not opt into.")

    def _solicited_error(self, error: dict[str, str] | None) -> None:
        if error is not None:
            busy = error["code"] == "session_busy" and self._controls is not None  # which claims the CLI's ID
            self._solicited(None if busy else _OPT_IN_ERROR_CODES.get(error["code"]))
            # Tool details of a quota failure exist only for the image limit.
            if error["code"] == "quota_exceeded" and error.keys() & {"reason", "tool", "remedy", "resets_at"}:
                self._solicited("artifact_dir")
            if "resets_at" in error and (
                "artifact_dir" not in self._opt_ins or error["code"] != "quota_exceeded"
                or error.get("tool") != "image_generation"
            ):
                raise _bad_frame("The core sent an unsolicited reset time.")
            details = error.keys() & {"reason", "tool", "remedy"}
            if error["code"] == "limit_unsupported":
                if not {"max_turns", "max_used_percent"} & self._opt_ins:
                    raise _bad_frame("The core sent an unsolicited limit refusal.")
                if details != {"remedy"}:
                    raise _bad_frame("The core sent an invalid turn-limit remedy.")
                return
            if details == {"reason"}:
                code = _protocol_tables.APP_TOOLS_ERROR_REASONS.get(error["reason"])
                if code is not None:
                    self._solicited("app_tools")
                    if self._run is None or self._run[1] != "claude" or error["code"] != code:
                        raise _bad_frame("The core sent an invalid app_tools error reason.")
                    return
                self._solicited("workspace_trusted")
                if (self._run is None or self._run[1] != "codex"
                        or error["code"] != "unsupported_setting"
                        or error["reason"] != "workspace_untrusted"):
                    raise _bad_frame("The core sent an invalid configured-run error reason.")
            elif details:
                if "artifact_dir" not in self._opt_ins:
                    self._solicited("native_tools")
                if len(details) != 3 or error["code"] not in _protocol_tables.NATIVE_TOOL_ERROR_CODES:
                    raise _bad_frame("The core sent inconsistent native tool error details.")

    def _event(self, frame: dict[str, Any]) -> RunEvent:
        if self._run is None:
            raise _bad_frame("The core sent an event for an inventory.")
        run_id, provider = self._run
        if frame["run_id"] != run_id or frame["provider"] != provider:
            raise _bad_frame("The core sent an event for a different run.")
        self._solicited(_OPT_IN_EVENT_KINDS.get(frame["kind"]))
        if frame["kind"] == "answer_delta" and "workspace_trusted" in self._opt_ins and "answer_deltas" not in self._opt_ins:
            raise _bad_frame("The core sent configured deltas the request did not opt into.")
        for name in frame.keys() & _OPT_IN_EVENT_MEMBERS.keys():
            self._solicited(_OPT_IN_EVENT_MEMBERS[name])
        sequence = _next_sequence(frame["sequence"], self._last_sequence)
        text, activity = frame.get("text"), frame.get("activity")
        if frame["kind"] in ("answer_delta", "answer_snapshot") and text is None:
            raise _bad_frame("The core sent an answer event without text.")
        # Only the SDK may name truncation, so the core must not.
        if activity in (_SDK_ACTIVITY, "") or (
            frame["kind"] == "activity" and activity is None
        ):
            raise _bad_frame("The core sent an invalid activity event.")
        report = None
        if frame["kind"] == "report" or "report" in frame:
            report = self._report(frame, text, activity)
        usage = None
        if frame["kind"] == "usage":
            if "usage_summary" not in frame or frame.keys() & {"text", "activity", "report"}:
                raise _bad_frame("The core sent an invalid usage event.")
            usage = _run_usage(frame["usage_summary"])
        elif "usage_summary" in frame:
            raise _bad_frame("The core sent usage on a different event kind.")
        for name in ("tool_inventory", "app_tool"):
            if (frame["kind"] == name) != (name in frame) or (
                name in frame and frame.keys() & {"text", "activity", "report", "usage_summary"}
            ):
                raise _bad_frame("The core sent inconsistent app tool or inventory event fields.")
        inventory = _tool_inventory(frame["tool_inventory"]) if "tool_inventory" in frame else None
        call = None
        if "app_tool" in frame:
            item = frame["app_tool"]
            if "server" in item:
                self._solicited(APP_TOOLS_MULTI_SERVER)
            if (item["phase"] == "result") != ("is_error" in item):
                raise _bad_frame("The core sent an invalid app tool phase.")
            call = AppToolEvent(**item)
        self._last_sequence = sequence
        return RunEvent(run_id, provider, sequence, frame["kind"], text, activity, report=report,
                        usage_summary=usage, tool_inventory=inventory, app_tool=call)

    def _report(self, frame: dict[str, Any], text: str | None, activity: str | None) -> TaskReport:
        """Accept only a report of a declared type, alone on a report event."""
        payload = frame["report"].value() if "report" in frame else None
        if frame["kind"] != "report" or text is not None or activity is not None or not (
            isinstance(payload, dict) and payload.keys() == {"name", "fields"}
            and isinstance(payload["fields"], dict)
        ):
            raise _bad_frame("The core sent an invalid report event.")
        declared = self._reports.get(payload["name"]) if isinstance(payload["name"], str) else None
        fields = payload["fields"]
        if declared is None or fields.keys() != declared.keys() or not all(
            _REPORT_CHECKS.get(declared[name], _reject)(value) for name, value in fields.items()
        ):
            raise _bad_frame("The core sent a report the request did not declare.")
        return TaskReport(payload["name"], fields)

    def _usage_readings(self, result: dict) -> tuple[RateLimitWindow, ...]:
        readings = tuple(_rate_limit(item) for item in result.get("usage_readings", ()))
        kinds = tuple(item.kind for item in readings)
        durations = {"session": 300, "weekly": 10_080}
        if kinds != tuple(kind for kind in durations if kind in kinds) or any(
            item.kind not in self._thresholds or item.window_minutes != durations[item.kind]
            or item.resets_at is None for item in readings
        ):
            raise _bad_frame("The core sent invalid subscription usage readings.")
        code = (result["error"] or {}).get("code")
        over = any(item.used_percent > self._thresholds[item.kind] for item in readings)
        missing = len(readings) != len(self._thresholds)
        if over != (code == "usage_headroom") or (
            code == "usage_unavailable" and not missing
        ) or (code is None and missing and self._on_unavailable == "refuse") or (
            readings and code in ("usage_probe_failed", "limit_unsupported", "unsupported_input")
        ):
            raise _bad_frame("The core sent a result that contradicts the usage guard.")
        return readings

    def _finish(self, frame: dict[str, Any]) -> Finished:
        if self._run is not None:
            result = frame["result"]
            if self._controls is not None and self._controls.credited:
                barrier = self._controls.barrier
                status = "closed" if result["status"] == "succeeded" else result["status"]
                code = result["error"]["code"] if result["error"] else None
                if barrier is None or barrier["status"] != status or barrier["error_code"] != code:
                    raise _bad_frame("The terminal outcome does not match the command barrier.")
            for name in result.keys() & _OPT_IN_RESULT_FIELDS.keys():
                self._solicited(_OPT_IN_RESULT_FIELDS[name])
            self._solicited_error(result["error"])
            expects_output = "output_schema" in self._opt_ins and result["status"] == "succeeded"
            if expects_output != ("structured_output" in result):
                raise _bad_frame("The core sent a result with an invalid structured output presence.")
            expects_artifacts = "artifact_dir" in self._opt_ins and result["status"] == "succeeded"
            if expects_artifacts != ("artifacts" in result):
                raise _bad_frame("The core sent a result with an invalid artifact presence.")
            finished = Finished(
                _run_result(result, *self._run, self._usage_readings(result)), frame.get("truncated") is True, self._opt_ins
            )
        else:
            providers = frame["providers"]
            if any(("operation_facts_v1" in entry) != self._operation_facts for entry in providers):
                raise _bad_frame("The core sent an invalid operation facts presence.")
            for entry in providers:
                reported = entry.keys() & {"models", "model_catalog_error"}
                if len(reported) != int("model_catalog" in self._opt_ins):
                    raise _bad_frame("The core sent inconsistent model catalog facts.")
            finished = Finished(_inventory(providers))
        self._finished = True
        return finished
