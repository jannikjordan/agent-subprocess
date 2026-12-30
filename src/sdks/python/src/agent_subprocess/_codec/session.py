"""Private protocol codec for an interactive session."""

import re
from dataclasses import dataclass, fields, replace
from typing import Any

from .. import _protocol_frames as frames, _protocol_tables as tables
from .._models import Provider, SessionRequest, SubAgents
from .errors import _bad_frame, _bad_request
from .fields import ByMember, Field, _is_bool, _is_object, _matches
from .frame_reader import _validate, parse_frame
from .outbound import (
    CANCEL_FRAME as _CANCEL_FRAME,
    _RUN_ID,
    _argv,
    _deadline,
    _encode,
    _model_fields,
    _provider,
    _working_directory,
)
from .results import Hello, _decode_hello, _next_sequence
from .run_request import app_tools_fields

_ID = _matches(_RUN_ID)
_IDENTIFIER = _matches(re.compile(tables.IDENTIFIER_PATTERN))
# Sent with every session the core lists it for; the app sets nothing.
AGENT_APPROVALS_FEATURE = "agent_approvals"
PROVIDER_TURNS_FEATURE = "provider_turns"
CHAT_CONTEXT_FEATURE = "chat_context"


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
    """Encode a session request the core allowed; only its types are converted."""
    if not _ID(session_ref):
        raise _bad_request("The session reference must be 1 to 128 safe characters.")
    if not _IDENTIFIER(request.approval_mode):  # the frame's own constraint
        raise _bad_request("The approval mode must be an identifier.")
    frame: dict[str, Any] = {
        "type": "open_session",
        "session_ref": session_ref,
        "provider": _provider(request.provider, launch=True),
        "cwd": _working_directory(request.cwd),
        "permissions": request.permissions,
    }
    frame.update(workspace_trusted=request.workspace_trusted, approval_mode=request.approval_mode)
    if request.app_tools is not None:
        for name in tables.APP_SESSION_OMITTED:  # what the frame of an app tool chat may not carry
            frame.pop(name, None)
        servers = app_tools_fields(request.app_tools)
        del servers["native_tools"]  # a chat offers app tools only
        frame["app_tools"] = servers
    if request.system_prompt is not None:
        frame["system_prompt"] = request.system_prompt
    if request.approval_policy is not None:
        frame["policy_decision"] = True  # every card then names the answer
    # The core alone decides whether the word is a short name.
    if request.model is not None and not request.model_literal:
        frame["model_literal"] = False
    for key, value in {
        **_model_fields(request),
        "resume_session_id": request.resume_session_id,
        "title": request.title,
        "approval_policy": request.approval_policy,
        "context_window": request.context_window,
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
        frame["env_passthrough"] = list(request.env_passthrough)
    if request.trust_workspace is not None:
        frame["trust_workspace"] = request.trust_workspace
    if request.sub_agents is not None:
        frame["sub_agents"] = _limits(request.sub_agents)
    frame.update(tables.CHAT_SESSION_FIELDS.get(request.session, {}))
    if not _is_bool(request.acknowledge_unrestricted):  # the frame's own constraint
        raise _bad_request("The full-access acknowledgement must be true or false.")
    if request.acknowledge_unrestricted:  # absent is false; the core judges the mode
        frame["acknowledge_unrestricted"] = request.acknowledge_unrestricted
    return _encode(frame)


def _limits(sub_agents: object) -> object:
    """False, or the limits that are set; the core has judged both."""
    if not isinstance(sub_agents, SubAgents):
        return sub_agents
    limits = {member.name: getattr(sub_agents, member.name) for member in fields(SubAgents)}
    return {name: limit for name, limit in limits.items() if limit is not None}


def offered_decision(data: dict) -> str | None:
    """The core's answer to a card under the policy, if the card offers it."""
    choice = data.get("policy_decision")
    return choice if choice in data["decisions"] else None


def encode_command(kind: str, command_id: str | None = None, /, **data: Any) -> bytes:
    """Encode a command in wire order without interpreting decision identifiers."""
    if kind == "cancel":
        if command_id is not None:
            raise _bad_request("Cancel does not take a command ID.")
        return _CANCEL_FRAME
    if not _ID(command_id):
        raise _bad_request("The command ID must be 1 to 128 safe characters.")
    if not isinstance(kind, str) or kind not in frames.SESSION_COMMANDS:
        raise _bad_request("Unknown session command.")
    frame = {"type": kind, "command_id": command_id}
    for name, field in frames.SESSION_COMMANDS[kind].items():
        if name in data and field.check(data[name]):
            frame[name] = data[name]
        elif name in data or field.required:
            raise _bad_request(f"The session command has an invalid {name} field.")
    return _encode(frame)


_DATA = frames.SESSION_DATA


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


_EVENT = {
    **frames.SESSION_EVENT,
    "data": Field(_is_object, inner=ByMember(
        "kind", {kind: _event_data(kind, fields) for kind, fields in _DATA.items()},
    )),
}
_DONE, _RUN_DONE = frames.COMMANDS_DONE, frames.RUN_COMMANDS_DONE
_TABLES = {"hello": frames.HELLO, "session_event": _EVENT, "finished": frames.SESSION_FINISHED, "commands_done": _DONE}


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
        if reason in ("guardian_warning", "agent_limit") and "message" not in data:
            raise _bad_frame("The core sent a warning without a message.")
        if "count" in data:
            data["count"] = int(data["count"])
    elif kind == "usage" and data["usage"] is not None:
        data["usage"] = {key: int(count) for key, count in data["usage"].items()}
    elif kind == "tool_call" and data.get("exit_code") is not None:
        data["exit_code"] = int(data["exit_code"])
    if data.get("execution") is not None:
        data["execution"] = int(data["execution"])


def _of_sub_agent(kind: str, data: dict[str, Any]) -> bool:
    """Whether an event carries what only a session that shows sub-agents may get."""
    if kind in ("agent_update", "agents_finished") or "execution" in data:
        return True
    if kind == "notice" and data["reason"] == "agent_limit":
        return True
    return "agent_id" in data and not kind.startswith("approval_")


def _of_provider_turn(kind: str, data: dict[str, Any]) -> bool:
    """Whether an event carries what only a session with provider turns may get."""
    if kind == "turn_started":
        return data["command_id"] is None
    error = data.get("error") if kind == "turn_finished" else None
    return "follows_turn_id" in data or error is not None and error.get("reason") == "answer_unassigned"


class SessionFrames:
    """Decode hello and one session's ordered, identity-checked frames."""

    def __init__(
        self, session_ref: str, provider: Provider, *, configured_run: bool = False,
        sub_agents: bool = False,
    ):
        self._identity = session_ref, provider
        self._tables = {**_TABLES, "commands_done": _RUN_DONE} if configured_run else _TABLES
        self._greeted = False
        self._finished = False
        self._agent_approvals = False
        self._provider_turns = False
        self._sub_agents = sub_agents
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
        return self.accept_frame(parse_frame(line, tables=self._tables), len(line))

    def accept_frame(self, frame: dict[str, Any], size: int) -> Hello | dict[str, Any]:
        """Validate one decoded frame whose line had `size` bytes."""
        kind = frame["type"]
        expected = ("session_event", "finished", "commands_done") if self._greeted else ("hello",)
        if self._finished or kind not in expected:
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, kind, self._tables[kind])
        if kind == "hello":
            hello = _decode_hello(frame)
            self._agent_approvals = AGENT_APPROVALS_FEATURE in hello.features
            self._provider_turns = PROVIDER_TURNS_FEATURE in hello.features
            self._greeted = True
            return hello
        if kind == "session_event" and "agent_id" in frame["data"] and not self._agent_approvals:
            raise _bad_frame("The core sent an unsolicited agent ID.")
        if kind == "session_event" and not self._sub_agents and _of_sub_agent(frame["kind"], frame["data"]):
            raise _bad_frame("The core sent an unsolicited sub-agent event.")
        if kind == "session_event" and not self._provider_turns and _of_provider_turn(frame["kind"], frame["data"]):
            raise _bad_frame("The core sent an unsolicited provider turn.")
        if (kind == "session_event" and frame["kind"] == "tool_call" and "server" in frame["data"]
                and not self._app_tools_multi_server):
            raise _bad_frame("The core sent an unsolicited app server name.")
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
            self._finished = True
        else:
            _validate_event(frame)
            if self.credited and frame["kind"] == "command_result":
                command_id = frame["data"]["command_id"]
                if (size + 1 > tables.RECEIPT_BYTES or self.barrier is not None or command_id in self._receipts
                    or (command_id not in self._ordinary and command_id != self._close_id)):
                    raise _bad_frame("The core sent an invalid command receipt.")
                self._receipts.add(command_id)
                if command_id == self._close_id:
                    self._close_accepted = frame["data"]["outcome"] == "accepted"
            self._sequence = frame["sequence"] = _next_sequence(frame["sequence"], self._sequence)
        return frame
