"""Private protocol codec for an interactive session."""

import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from typing import Any

from . import _protocol_tables as tables
from ._models import MAX_PROMPT_BYTES, Provider, SessionRequest, _SessionOption
from ._wire import (
    CANCEL_FRAME as _CANCEL_FRAME,
    ByMember,
    Field,
    Hello,
    WireError,
    _argv,
    _bad_frame,
    _bad_request,
    _deadline,
    _decode_hello,
    _encode,
    _EveryMember,
    _FORBIDDEN,
    _HELLO,
    _is_bool,
    _is_list,
    _is_nonempty_str,
    _is_object,
    _is_optional_object,
    _is_optional_str,
    _is_str,
    _matches,
    _model_fields,
    _next_sequence,
    _one_of,
    _provider,
    _RUN_ID,
    _validate,
    _whole,
    _working_directory,
    parse_frame,
)

_ID = _matches(_RUN_ID)
_IDENTIFIER = _matches(re.compile(r"-{0,2}[A-Za-z][A-Za-z0-9_-]{0,63}"))
_ENV_NAME = _matches(re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,127}"))
_NATIVE_ID = _matches(re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"))
_REVIEW_ID_PREFIX = "review:"
_REVIEW_ID = _matches(re.compile(rf"{_REVIEW_ID_PREFIX}[A-Za-z0-9._:-]{{1,121}}"))
_REQUEST_ID = Field(lambda value: _ID(value) and not value.startswith(_REVIEW_ID_PREFIX))
PERMISSION_MODES_FEATURE = "interactive_permission_modes"
EPHEMERAL_SESSIONS_FEATURE = "interactive_ephemeral"
APP_SESSION_FEATURE = "interactive_app_tools"


def check_permission_modes(mode: str, features: tuple[str, ...]) -> None:
    """Refuse modes that require a feature missing from the core handshake."""
    if mode in ("auto_review", "full_access") and PERMISSION_MODES_FEATURE not in features:
        raise WireError("unsupported_setting", "The core does not support this approval mode.")


def mode_acknowledgement(mode: str, acknowledged: bool) -> dict[str, bool]:
    """Validate consent and omit the field when the selected mode does not use it."""
    if not _is_bool(acknowledged):
        raise _bad_request("The full-access acknowledgement must be true or false.")
    return {"acknowledge_unrestricted": acknowledged} if mode == "full_access" else {}


@dataclass(frozen=True)
class SessionOpenEncodings:
    """Immutable alternate encodings prepared before launching the core."""

    legacy: bytes
    credited: bytes


def prepare_open_session(session_ref: str, request: SessionRequest, executable: object = None) -> SessionOpenEncodings:
    """Validate once and prepare both negotiated and legacy requests."""
    legacy = encode_open_session(session_ref, request, executable)
    # The validated encoding is immutable and ends in an object terminator plus LF.
    credited = legacy[:-2] + (f',"event_window":{{"frames":{tables.EVENT_WINDOW_FRAMES},'
                               f'"bytes":{tables.EVENT_WINDOW_BYTES}}}}}\n').encode()
    return SessionOpenEncodings(legacy, credited)


def encode_open_session(
    session_ref: str, request: SessionRequest, executable: object = None,
) -> bytes:
    """Encode the session request, leaving provider settings to the core."""
    from ._models import RunSettingError
    from ._run_rules import native_tool_failure, native_tool_selection

    if not _ID(session_ref):
        raise _bad_request("The session reference must be 1 to 128 safe characters.")
    if request.permissions == "app_tools":
        return _encode(_app_open(session_ref, request, executable))
    if (request.app_tools is not None or request.host_policy_attested is not False
            or request.system_prompt is not None or request.tool_inventory is not False
            or request.app_tool_events is not False):
        raise _bad_request("App session settings require the app_tools profile.")
    try:
        tools = native_tool_selection(request.native_tools)
    except RunSettingError as error:
        raise WireError(error.code, error.message, error.reason, error.tool, error.remedy) from None
    if tools:
        failed = native_tool_failure(request.provider, tools[0], configured=True, resume=False)
        assert failed is not None
        raise WireError(*failed)
    if request.permissions != "user_cli":
        raise _bad_request("An interactive session requires the user_cli permission profile.")
    if not _is_bool(request.workspace_trusted) or (
        request.trust_workspace is not None and not _is_bool(request.trust_workspace)
    ):
        raise _bad_request("Workspace trust settings must be true or false.")
    if not _IDENTIFIER(request.approval_mode):
        raise _bad_request("The approval mode must be an identifier.")
    if request.resume_session_id is not None and not _NATIVE_ID(request.resume_session_id):
        raise _bad_request("The native session ID must be a lowercase canonical UUID.")
    if request.title is not None and not _is_nonempty_str(request.title):
        raise _bad_request("The session title must be nonempty text.")
    if request.session not in ("persistent", "ephemeral"):
        raise _bad_request("Select persistent or ephemeral session retention.")
    if request.session == "ephemeral" and (request.resume_session_id is not None or request.title is not None):
        raise _bad_request("Resume and titles require a persistent interactive session.")

    from ._approval_policy import check
    failed = check(request.approval_policy, operation="interactive", provider=request.provider,
                   mode=request.approval_mode, retention="resume" if request.resume_session_id else request.session)
    if failed:
        raise WireError(*failed)
    frame: dict[str, Any] = {
        "type": "open_session",
        "session_ref": session_ref,
        "provider": _provider(request.provider, launch=True),
        "cwd": _working_directory(request.cwd),
        "permissions": request.permissions,
        "workspace_trusted": request.workspace_trusted,
        "approval_mode": request.approval_mode,
    }
    for key, value in {
        **_model_fields(request),
        "resume_session_id": request.resume_session_id,
        "title": request.title,
        "approval_policy": request.approval_policy,
    }.items():
        if value is not None:
            frame[key] = value
    for key in ("startup_timeout_seconds", "turn_deadline_seconds", "approval_timeout_seconds", "idle_close_seconds"):
        value = getattr(request, key)
        if value is not None:
            frame[key] = _deadline(value)
    if executable is not None:
        frame["executable"] = _argv(executable)
    if request.env_passthrough is not None:
        names = request.env_passthrough
        if (
            not isinstance(names, Sequence) or isinstance(names, (str, bytes))
            or len(names) > 64 or not all(map(_ENV_NAME, names))
            or len(set(names)) != len(names)
        ):
            raise _bad_request("Supply up to 64 distinct environment variable names.")
        frame["env_passthrough"] = list(names)
    if request.trust_workspace is not None:
        frame["trust_workspace"] = request.trust_workspace
    if request.session == "ephemeral":
        frame["session"] = request.session
    frame.update(mode_acknowledgement(request.approval_mode, request.acknowledge_unrestricted))
    return _encode(frame)


def _app_open(session_ref: str, request: SessionRequest, executable: object) -> dict[str, Any]:
    from ._models import RunSettingError
    from ._run_rules import app_server_config

    if (request.session != "ephemeral" or request.host_policy_attested is not True
            or request.workspace_trusted is not _SessionOption.OMITTED
            or request.approval_mode is not _SessionOption.OMITTED
            or request.acknowledge_unrestricted is not False or request.native_tools != ()
            or any(value is not None for value in (request.resume_session_id, request.title,
                   request.approval_timeout_seconds, request.approval_policy,
                   request.env_passthrough, request.trust_workspace))):
        raise WireError("unsupported_setting", "Interactive app_tools requires a fresh ephemeral session and host attestation.")
    if not isinstance(request.app_tools, Mapping) or len(request.app_tools) != 1:
        raise _bad_request("Supply exactly one named app MCP server.")
    name, config = next(iter(request.app_tools.items()))
    if type(name) is not str:
        raise _bad_request("Supply a valid app MCP server name.")
    try:
        app_tools = {name: app_server_config(config, name, app_only=True)}
    except RunSettingError as error:
        raise WireError(error.code, error.message, error.reason, error.tool, error.remedy) from None
    fields = {
        "type": "open_session", "session_ref": session_ref, "provider": _provider(request.provider, launch=True),
        "permissions": "app_tools", "session": "ephemeral", "host_policy_attested": True,
        "cwd": _working_directory(request.cwd), "app_tools": app_tools, **_model_fields(request),
    }
    for key in ("startup_timeout_seconds", "turn_deadline_seconds", "idle_close_seconds"):
        if (value := getattr(request, key)) is not None:
            fields[key] = _deadline(value)
    if executable is not None:
        fields["executable"] = _argv(executable)
    for key in ("tool_inventory", "app_tool_events"):
        value = getattr(request, key)
        if type(value) is not bool:
            raise _bad_request(f"{key} must be a boolean.")
        if value:
            fields[key] = True
    if request.system_prompt is not None:
        if not _send_text(request.system_prompt):
            raise _bad_request("Supply a nonempty, bounded system prompt.")
        fields["system_prompt"] = request.system_prompt
    return fields


def _send_text(value: object) -> bool:
    if not isinstance(value, str) or not 0 < len(value) <= MAX_PROMPT_BYTES or "\x00" in value:
        return False
    try:
        return len(value.encode("utf-8")) <= MAX_PROMPT_BYTES
    except UnicodeEncodeError:
        return False


_COMMANDS = {
    "send": {"text": Field(_send_text)},
    "approval_reply": {
        "request_id": _REQUEST_ID,
        "review_id": _FORBIDDEN,
        "decision": Field(_IDENTIFIER),
        "message": Field(_is_str, required=False),
        "answers": Field(
            lambda value: isinstance(value, dict) and all(
                _is_str(key) and _is_str(answer) for key, answer in value.items()
            ),
            required=False,
        ),
        "next_mode": Field(_IDENTIFIER, required=False),
    },
    "interrupt": {},
    "set_mode": {
        "approval_mode": Field(_IDENTIFIER),
        "acknowledge_unrestricted": Field(_is_bool, required=False),
    },
    "set_title": {"title": Field(_is_nonempty_str)},
    "close": {},
}


def encode_command(kind: str, command_id: str | None = None, /, **data: Any) -> bytes:
    """Encode a command in wire order without interpreting decision identifiers."""
    if kind == "cancel":
        if command_id is not None:
            raise _bad_request("Cancel does not take a command ID.")
        return _CANCEL_FRAME
    if not _ID(command_id):
        raise _bad_request("The command ID must be 1 to 128 safe characters.")
    if not isinstance(kind, str) or kind not in _COMMANDS:
        raise _bad_request("Unknown session command.")
    frame = {"type": kind, "command_id": command_id}
    for name, field in _COMMANDS[kind].items():
        if name in data and field.check(data[name]):
            frame[name] = data[name]
        elif name in data or field.required:
            raise _bad_request(f"The session command has an invalid {name} field.")
    return _encode(frame)


def _array(check, *, nonempty=False, unique=False, required=True) -> Field:
    return Field(
        lambda value: isinstance(value, list) and (bool(value) or not nonempty)
        and all(map(check, value)) and (not unique or len(set(value)) == len(value)),
        required=required,
        inner=(None,),
    )


def _content_text(value: object, *, limit: int = 256 * 1024) -> bool:
    return isinstance(value, str) and len(value) <= limit and len(value.encode("utf-8")) <= limit


_ERROR = Field(_is_optional_object, inner={
    "code": Field(_one_of(*tables.ERROR_CODES, *tables.SESSION_ERROR_CODES)),
    "message": Field(_is_nonempty_str),
    "reason": Field(_one_of(*tables.ERROR_REASONS), required=False),
    "tool": Field(_is_nonempty_str, required=False),
    "remedy": Field(_is_nonempty_str, required=False),
})
_NATIVE = Field(_is_optional_str)
_TITLE = {"title": Field(_is_optional_str), "title_source": Field(_one_of(*tables.TITLE_SOURCES))}
_TRUNCATED = Field(_is_bool, required=False)
_OPTIONAL_ID = Field(lambda value: value is None or _ID(value), required=False)
_TEXT = {"text": Field(_content_text)}
_JSON = Field(lambda value: True, required=False, inner=True)
_CONTENT = Field(_content_text)
_OPTIONAL_CONTENT = Field(_content_text, required=False)
_NULLABLE_CONTENT = Field(
    lambda value: value is None or _content_text(value), required=False,
)
_USAGE = Field(_is_optional_object, inner=_EveryMember(Field(_whole(0))))
_I64 = _whole(-(1 << 63), (1 << 63) - 1)
_DECISION = _one_of(*tables.DECISIONS)
_REVIEW = {"review_id": Field(_REVIEW_ID), "call_id": _OPTIONAL_ID}

_QUESTION = {
    "id": Field(_is_str),
    "header": Field(_is_str, required=False),
    "question": _CONTENT,
    "multi_select": Field(_is_bool),
    "options": Field(_is_list, inner=({
        "label": _CONTENT,
        "description": _OPTIONAL_CONTENT,
    },)),
}
_CHANGE = {
    "path": Field(_is_str),
    "kind": Field(_one_of(*tables.FILE_CHANGE_KINDS)),
    "diff": _OPTIONAL_CONTENT,
    "move_path": Field(_is_str, required=False),
}
_ACTION = {
    "tool": Field(_is_str, required=False),
    "input": _JSON,
    "paths": _array(_is_str, required=False),
    "rule": Field(_is_object, required=False, inner={
        "text": _CONTENT, "scope": Field(_one_of("session")),
    }),
    "questions": Field(lambda value: isinstance(value, list) and bool(value), required=False, inner=(_QUESTION,)),
    "plan": _OPTIONAL_CONTENT,
    "next_modes": _array(_one_of(*tables.PLAN_EXIT_MODES), nonempty=True, unique=True, required=False),
    "command": _OPTIONAL_CONTENT,
    "cwd": Field(_is_str, required=False),
    "reason": Field(_is_optional_str, required=False),
    "command_actions": Field(_is_list, required=False, inner=True),
    "network": Field(_is_optional_object, required=False, inner={
        "host": Field(lambda value: _is_nonempty_str(value)
                      and not re.search(r"[\s\x00-\x20\x7f-\x9f]", value)),
        "protocol": Field(_one_of(*tables.NETWORK_APPROVAL_PROTOCOLS)),
    }),
    "changes": Field(lambda value: isinstance(value, list) and bool(value), required=False, inner=(_CHANGE,)),
    "grant_root": Field(_is_optional_str, required=False),
    "permissions": Field(_is_object, required=False, inner=True),
}

_DATA = {
    "session": {
        "native_session_id": _NATIVE,
        "state": Field(_one_of(*tables.SESSION_STATES)),
        "approval_mode": Field(_one_of(*tables.APPROVAL_MODES)),
        "model": Field(_is_optional_str),
        "cwd": Field(_is_str),
        **_TITLE,
    },
    "turn_started": {"command_id": Field(_ID)},
    "answer_delta": _TEXT,
    "answer_snapshot": {**_TEXT, "truncated": _TRUNCATED},
    "tool_call": {
        "call_id": Field(_ID),
        "tool": Field(_is_str),
        "category": Field(_one_of(*tables.TOOL_CATEGORIES)),
        "status": Field(_one_of(*tables.TOOL_STATUSES)),
        "input": _JSON,
        "paths": _array(_is_str, required=False),
        "command": _NULLABLE_CONTENT,
        "cwd": Field(_is_optional_str, required=False),
        "output": _NULLABLE_CONTENT,
        "exit_code": Field(lambda value: value is None or _I64(value), required=False),
        "diff": _NULLABLE_CONTENT,
        "parent_call_id": _OPTIONAL_ID,
        "truncated": _TRUNCATED,
    },
    "approval_request": {
        "request_id": _REQUEST_ID,
        "kind": Field(_one_of(*tables.APPROVAL_KINDS)),
        "call_id": _OPTIONAL_ID,
        "decisions": _array(_DECISION, nonempty=True, unique=True),
        "preview_complete": Field(_is_bool),
        "action": Field(_is_object, inner=_ACTION),
        "truncated": _TRUNCATED,
    },
    "approval_resolved": {
        "request_id": _REQUEST_ID,
        "reason": Field(_one_of(*tables.RESOLUTION_REASONS)),
        "decision": Field(lambda value: value is None or _DECISION(value)),
    },
    "approval_review_started": _REVIEW,
    "approval_review_completed": {
        **_REVIEW, "status": Field(_one_of(*tables.APPROVAL_REVIEW_STATUSES)),
    },
    "plan": {
        "entries": Field(_is_list, inner=({
            "text": Field(_content_text), "status": Field(_one_of(*tables.PLAN_STATUSES)),
        },)),
        "truncated": _TRUNCATED,
    },
    "usage": {"usage": _USAGE},
    "title": _TITLE,
    "notice": {
        "reason": Field(_one_of(*tables.NOTICE_REASONS)),
        "count": Field(_whole(1), required=False),
        "method": Field(_is_str, required=False),
        "message": Field(lambda value: _content_text(value, limit=4096), required=False),
    },
    "command_result": {
        "command_id": Field(_ID), "outcome": Field(_one_of(*tables.COMMAND_OUTCOMES)), "error": _ERROR,
    },
    "turn_finished": {
        "outcome": Field(_one_of(*tables.TURN_OUTCOMES)), "error": _ERROR,
        "next_mode": Field(_one_of(*tables.PLAN_EXIT_MODES), required=False),
    },
}
def _count_content(fields: dict[str, Field], path: str) -> dict[str, Field]:
    name, separator, nested = path.partition(".")
    field = fields[name]
    if not separator:
        field = replace(field, counts_as_content=True)
    elif nested.startswith("*."):
        field = replace(field, inner=(_count_content(field.inner[0], nested[2:]),))
    else:
        field = replace(field, inner=_count_content(field.inner, nested))
    return {**fields, name: field}


def _event_data(kind: str, fields: dict[str, Field]) -> Field:
    paths = tables.TOOL_DATA_FIELDS.get(kind, ())
    for path in paths:
        fields = _count_content(fields, path)
    return Field(_is_object, inner=fields, content_limit=tables.TOOL_DATA_BYTES if paths else None)


_IDENTITY = {"session_ref": Field(_ID), "provider": Field(_one_of(*tables.PROVIDERS))}
_EVENT = {
    **_IDENTITY,
    "sequence": Field(_whole(1)),
    "kind": Field(_one_of(*tables.SESSION_EVENT_KINDS)),
    "turn_id": Field(lambda value: value is None or _ID(value)),
    "data": Field(_is_object, inner=ByMember(
        "kind", {kind: _event_data(kind, fields) for kind, fields in _DATA.items()},
    )),
}
_FINISHED = {
    "session": Field(_is_object, inner={
        **_IDENTITY, "status": Field(_one_of(*tables.SESSION_STATUSES)),
        "error": _ERROR, "native_session_id": _NATIVE,
    }),
    "result": _FORBIDDEN,
    "providers": _FORBIDDEN,
    "auth": _FORBIDDEN,
    "workspace_trust": _FORBIDDEN,
    "install_cli": _FORBIDDEN,
}
def _uint(minimum: int, maximum: int):
    return lambda value: type(value) is int and minimum <= value <= maximum


_DONE = {
    **_IDENTITY,
    "last_sequence": Field(_uint(0, (1 << 64) - 1), unsigned=True),
    "ordinary_count": Field(_uint(0, tables.RECEIPT_FRAMES), unsigned=True),
    "close_id": Field(lambda value: value is None or _ID(value)),
    "status": Field(_one_of(*tables.SESSION_STATUSES)),
    "error_code": Field(lambda value: value is None or _one_of(*tables.ERROR_CODES, *tables.SESSION_ERROR_CODES)(value)),
}
_DONE = {name: replace(field, unique=True) for name, field in _DONE.items()}
_TABLES = {"hello": _HELLO, "session_event": _EVENT, "finished": _FINISHED, "commands_done": _DONE}

def _validate_approval(data: dict[str, Any]) -> None:
    kind, action, complete = data["kind"], data["action"], data["preview_complete"]
    decisions = set(data["decisions"])
    allowed = tables.APPROVAL_DECISIONS[kind]
    if not complete:
        allowed = allowed & tables.INCOMPLETE_APPROVAL_DECISIONS
    if (
        not decisions <= allowed
        or ("allow_for_session" in decisions and "rule" not in action)
        or (kind == "file_change" and action.get("grant_root") is not None
            and "accept_for_session" in decisions)
    ):
        raise _bad_frame("The core sent invalid approval decisions.")
    if not complete:
        return
    if data.get("truncated") or not tables.APPROVAL_REQUIRED_ACTION[kind] <= action.keys():
        raise _bad_frame("The core sent an incomplete action marked as a complete preview.")
    if kind == "command":
        command = {"command", "cwd"}
        valid = (
            command <= action.keys() if action.get("network") is None
            else not (command | {"command_actions"}) & action.keys()
        )
        if not valid:
            raise _bad_frame("The core sent an incomplete or ambiguous command preview.")
    if kind == "file_change" and any(
        "diff" not in change
        or (change["kind"] == "update" and not change["diff"])
        or (change["kind"] == "move" and not change.get("move_path"))
        for change in action["changes"]
    ):
        raise _bad_frame("The core sent an incomplete file change preview.")


def _validate_error_presence(data: dict[str, Any], expected: bool) -> None:
    error = data["error"]
    if (error is not None) != expected:
        raise _bad_frame("The core sent an error field inconsistent with the outcome.")
    if error is not None and "reason" in error:
        if error["reason"] not in tables.ERROR_REASONS_BY_CODE.get(error["code"], ()):
            raise _bad_frame("The core sent a session error reason inconsistent with its code.")


def _validate_event(frame: dict[str, Any]) -> None:
    kind, turn_id, data = frame["kind"], frame["turn_id"], frame["data"]
    if (kind in tables.REQUIRED_TURN_KINDS and turn_id is None) or (
        kind in tables.NULL_TURN_KINDS and turn_id is not None
    ):
        raise _bad_frame("The core sent a session event with an invalid turn ID.")
    _validate(data, kind, _DATA[kind])
    if kind == "approval_request":
        _validate_approval(data)
    elif kind == "command_result":
        _validate_error_presence(data, data["outcome"] == "rejected")
    elif kind == "turn_finished":
        _validate_error_presence(data, data["outcome"] == "failed")
        if ("next_mode" in data) != (data["outcome"] == "plan_accepted"):
            raise _bad_frame("The core sent a next mode inconsistent with the turn outcome.")
    elif kind == "notice":
        reason = data["reason"]
        if reason in ("events_discarded", "updates_dropped") and "count" not in data:
            raise _bad_frame("The core sent an accounting notice without a count.")
        if reason == "unsupported_request" and "method" not in data:
            raise _bad_frame("The core sent an unsupported request notice without a method.")
        if reason == "guardian_warning" and "message" not in data:
            raise _bad_frame("The core sent a guardian warning without a message.")
        if "count" in data:
            data["count"] = int(data["count"])
    elif kind == "usage" and data["usage"] is not None:
        data["usage"] = {key: int(count) for key, count in data["usage"].items()}
    elif kind == "tool_call" and data.get("exit_code") is not None:
        data["exit_code"] = int(data["exit_code"])


class SessionFrames:
    """Decode hello and one session's ordered, identity-checked frames."""

    def __init__(self, session_ref: str, provider: Provider, *, approval_mode: str = "ask", ephemeral: bool = False,
                 policy: bool = False, app_session: bool = False, system_prompt: bool = False,
                 inventory: bool = False):
        self._identity = session_ref, provider
        self._approval_mode = approval_mode
        self._ephemeral = ephemeral
        self._policy = policy
        self._app_session = app_session
        self._system_prompt = system_prompt
        self._inventory = inventory
        self._greeted = False
        self._finished = False
        self._sequence = 0
        self.credited = False
        self.barrier: dict[str, Any] | None = None
        self._ordinary: list[str] = []
        self._close_id: str | None = None
        self._receipts: set[str] = set()
        self._close_accepted = False

    def select_credit(self, enabled: bool) -> None:
        """Select the validated hello extension before transmitting open."""
        self.credited = enabled

    def command_sent(self, command_id: str, closing: bool) -> None:
        """Record transmission order before the sole writer releases bytes."""
        if self.credited:
            if closing:
                self._close_id = command_id
            else:
                # Only this prefix can be admitted. The core seals after its
                # limit rejection; a pipelined suffix has no receipt obligation.
                if len(self._ordinary) < tables.RECEIPT_FRAMES:
                    self._ordinary.append(command_id)


    def accept(self, line: bytes | bytearray) -> Hello | dict[str, Any]:
        """Accept a complete line without its newline and validate it."""
        frame = parse_frame(line, tables=_TABLES)
        kind = frame["type"]
        expected = ("session_event", "finished", "commands_done") if self._greeted else ("hello",)
        if self._finished or kind not in expected:
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, kind, _TABLES[kind])
        if kind == "hello":
            hello = _decode_hello(frame)
            if "interactive" not in hello.features:
                raise WireError("unsupported_setting", "The core does not support interactive sessions.")
            if self._app_session and APP_SESSION_FEATURE not in hello.features:
                raise WireError("unsupported_setting", "Interactive app_tools is pending live qualification on this worker.")
            if self._system_prompt and "app_tools_system_prompt" not in hello.features:
                raise WireError("unsupported_setting", "App tools system prompts are pending live qualification.")
            if self._inventory and "interactive_tool_inventory" not in hello.features:
                raise WireError("unsupported_setting", "Interactive tool inventory is pending live qualification.")
            if self._policy and "approval_policy" not in hello.features:
                raise WireError("core_error", "The core does not support approval_policy. Upgrade the SDK and bundled core together.")
            check_permission_modes(self._approval_mode, hello.features)
            if self._ephemeral and EPHEMERAL_SESSIONS_FEATURE not in hello.features:
                raise WireError("unsupported_setting", "The core does not support ephemeral interactive sessions.")
            self._greeted = True
            return hello
        record = frame["session"] if kind == "finished" else frame
        if (record["session_ref"], record["provider"]) != self._identity:
            raise _bad_frame("The core sent a frame for a different session.")
        if kind == "commands_done":
            count, close_id = frame["ordinary_count"], frame["close_id"]
            expected_receipts = set(self._ordinary[:count])
            if close_id is not None:
                expected_receipts.add(close_id)
            if (not self.credited or self.barrier is not None or frame["last_sequence"] != self._sequence
                or count > len(self._ordinary) or (close_id is not None and close_id != self._close_id)
                or self._receipts != expected_receipts
                or (frame["status"] == "closed" and close_id is not None and not self._close_accepted)
                or (frame["error_code"] is None) != (frame["status"] == "closed")):
                raise _bad_frame("The core sent an inconsistent command barrier.")
            self.barrier = frame
            return frame
        if kind == "finished":
            if self.credited and (self.barrier is None or record["status"] != self.barrier["status"]
                or (record["error"]["code"] if record["error"] else None) != self.barrier["error_code"]):
                raise _bad_frame("The terminal outcome does not match the command barrier.")
            _validate_error_presence(record, record["status"] != "closed")
            if not self._app_session and record["error"] and record["error"].get("reason") == "app_tools_revoked":
                raise _bad_frame("The core sent an app tools error on a different profile.")
            self._finished = True
        else:
            _validate_event(frame)
            if self._app_session and (
                frame["kind"] in {"tool_call", "approval_request", "approval_resolved",
                                  "approval_review_started", "approval_review_completed"}
                or frame["kind"] == "notice" and ("message" in frame["data"] or "method" in frame["data"])
            ):
                raise _bad_frame("The core sent a content-bearing event for the app tools profile.")
            if self.credited and frame["kind"] == "command_result":
                command_id = frame["data"]["command_id"]
                if (len(line) + 1 > tables.RECEIPT_BYTES or self.barrier is not None or command_id in self._receipts
                    or (command_id not in self._ordinary and command_id != self._close_id)):
                    raise _bad_frame("The core sent an invalid command receipt.")
                self._receipts.add(command_id)
                if command_id == self._close_id:
                    self._close_accepted = frame["data"]["outcome"] == "accepted"
            self._sequence = frame["sequence"] = _next_sequence(frame["sequence"], self._sequence)
        return frame
