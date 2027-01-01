"""The frame of one run."""

from __future__ import annotations

import base64
import os
from collections.abc import Callable, Mapping
from typing import Any

from .. import _protocol_tables
from .._api_key import ApiKeyAuth
from .._models import Prompt, ReportSpec, ReportType, RunRequest, AppToolsServers
from .._protocol_tables import MAX_OUTBOUND_FRAME_BYTES, MAX_REPORT_SPEC_BYTES, MAX_SCHEMA_BYTES
from .errors import WireError, _bad_request
from .exact_payload import _snapshot_exact_object
from .outbound import (_RUN_ID, _argv, _deadline, _encode, _model_fields, _optional_text,
                       _outbound_line, _path_text, _provider, _working_directory)


def app_tools_fields(config: Any) -> dict[str, Any]:
    """The app tool servers of a request the core allowed, as its frame carries them."""
    def server(one):
        return {"command": os.fspath(one.command), "args": one.args, "allowed_tools": one.allowed_tools}

    if isinstance(config, AppToolsServers):
        return {"servers": [(name, server(one)) for name, one in config.servers.items()],
                "native_tools": config.native_tools}
    return {**server(config), "native_tools": config.native_tools}


def run_opt_ins(request: RunRequest) -> dict[str, Any]:
    """The opt-in fields of a run frame: only those the request sets, so a
    request that uses no feature is the same frame as before."""
    fields: dict[str, Any] = {}
    if request.max_used_percent:
        fields["max_used_percent"] = {key: float(value) for key, value in request.max_used_percent.items()}
        fields["on_unavailable"] = request.on_unavailable
    if request.app_tools is not None:
        fields["app_tools"] = app_tools_fields(request.app_tools)
    if request.system_prompt is not None:
        fields["system_prompt"] = request.system_prompt
    if request.max_turns is not None:
        fields["max_turns"] = request.max_turns
    if request.native_tools:
        fields["native_tools"] = list(request.native_tools)
    if request.artifact_dir is not None:
        fields["artifact_dir"] = _path_text(request.artifact_dir, "artifact directory")
    if request.workspace_trusted is not False:
        fields["workspace_trusted"] = request.workspace_trusted
    if request.approval_policy is not None:
        fields.update(approval_policy=request.approval_policy, policy_decision=True)
    if request.approval_timeout_seconds is not None:
        fields["approval_timeout_seconds"] = _deadline(request.approval_timeout_seconds)
    if type(request.answer_deltas) is not bool:
        raise _bad_request(_protocol_tables.RUN_VALIDATION_MESSAGES["selector"].format(
            parameter="answer_deltas", domain=_protocol_tables.RUN_SELECTOR_DOMAINS["answer_deltas"]))
    if request.answer_deltas:
        fields["answer_deltas"] = True
    try:
        fields.update(_protocol_tables.RUN_SESSION_FIELDS[request.session])
    except (KeyError, TypeError):
        raise _bad_request(_protocol_tables.RUN_SESSION_ERROR) from None
    if request.resume_session_id is not None:
        fields["resume_session_id"] = _optional_text(request.resume_session_id, "session ID")
    # A key is no field here: `_add_key` reads it once the rest of the frame is encoded.
    if not isinstance(request.auth, ApiKeyAuth) and request.auth not in _protocol_tables.PLAN_AUTH:
        # The check refused it. A frame without `auth` would run on the plan.
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["auth"])
    return fields


def prepare_run(run_id: str, request: RunRequest, executable: object,
                before_key: Callable[[], None] = lambda: None, *, compact: bool = False) -> bytes:
    """Encode a run. `before_key` does whatever else has to read the application's
    objects for this frame. A compaction sends no prompt: the core writes its command."""
    schema = request.output_schema
    prompt = request.prompt
    if not isinstance(prompt, Prompt) or not isinstance(prompt.content, str):
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["prompt"])
    if not isinstance(run_id, str) or not _RUN_ID.fullmatch(run_id):
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["run_id"])
    if not isinstance(request.permissions, str):
        code = "invalid_request" if schema is not None else "unsupported_setting"
        raise WireError(code, _protocol_tables.INPUT_MESSAGES["permission_profile"])
    opt_ins = run_opt_ins(request)
    if prompt.images:
        opt_ins["images"] = [{"data": base64.b64encode(image.data).decode("ascii")} for image in prompt.images]
    model_fields = _model_fields(request)
    if type(request.model_literal) is not bool:
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["model_literal"])
    # The core alone decides whether the word is a short name.
    if model_fields["model"] is not None and not request.model_literal:
        opt_ins["model_literal"] = False
    frame: dict[str, Any] = {
        "type": "run",
        "run_id": run_id,
        "provider": _provider(request.provider, launch=True),
        "cwd": _working_directory(request.cwd),
        **({"compact": True} if compact else {"prompt": prompt.content}),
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
    if request.reports is not None:
        spec = _report_spec(request.reports)
        line = _outbound_line(line[:-2] + b',"reports":' + spec + b"}")
    before_key()
    # Last: what the application provides can take any time to read, and a call
    # that ends meanwhile has to leave no copy of the key behind.
    if isinstance(request.auth, ApiKeyAuth):
        line = _add_key(line, request.auth)
    return line


def _add_key(line: bytes, auth: ApiKeyAuth) -> bytes:
    member = _encode({"auth": {"type": "api_key", "key": auth._key}})[1:-2]
    if len(line) + len(b",") + len(member) <= MAX_OUTBOUND_FRAME_BYTES:
        return line[:-2] + b"," + member + b"}\n"
    del member  # the traceback of the refusal keeps this function's names
    raise _bad_request(_protocol_tables.INPUT_MESSAGES["frame_limit"])


def _report_spec(spec: object) -> bytes:
    """Encode the frozen report types; the core checks names, counts and kinds."""
    types = spec.reports if isinstance(spec, ReportSpec) else None
    if not isinstance(types, tuple) or not all(
        isinstance(kind, ReportType) and isinstance(kind.name, str)
        and isinstance(kind.fields, Mapping)
        and all(isinstance(value, str) for value in kind.fields.values())
        for kind in types
    ):
        raise _bad_request(_protocol_tables.INPUT_MESSAGES["report_spec"])
    value = {"reports": [{"name": kind.name, "fields": kind.fields} for kind in types]}
    return _snapshot_exact_object(value, MAX_REPORT_SPEC_BYTES).compact()
