"""The frame of one run."""

from __future__ import annotations

import base64
import os
import re
from collections.abc import Mapping
from typing import Any

from .. import _protocol_tables
from .._models import Prompt, ReportSpec, ReportType, RunRequest, RunSettingError
from .._protocol_tables import MAX_REPORT_SPEC_BYTES, MAX_SCHEMA_BYTES
from .errors import WireError, _bad_request
from .exact_payload import _snapshot_exact_object
from .outbound import (_RUN_ID, _argv, _deadline, _encode, _model_fields, _optional_text,
                       _outbound_line, _path_text, _provider, _working_directory)


APP_TOOLS_MULTI_SERVER = "app_tools_multi_server"


def app_tools_fields(config: Any) -> dict[str, Any]:
    """The app tool servers of a request the core allowed, as its frame carries them."""
    from .._models import AppToolsServers

    def server(one):
        return {"command": os.fspath(one.command), "args": one.args, "allowed_tools": one.allowed_tools}

    if isinstance(config, AppToolsServers):
        return {"servers": [(name, server(one)) for name, one in config.servers.items()],
                "native_tools": config.native_tools}
    return {**server(config), "native_tools": config.native_tools}


def native_tool_selection(value: object) -> tuple[str, ...]:
    """The tool names a frame can carry: distinct names of the generated table."""
    if type(value) not in (tuple, list) or any(
        type(name) is not str or name not in _protocol_tables.NATIVE_TOOL_NAMES for name in value
    ) or len(set(value)) != len(value):
        messages = _protocol_tables.NATIVE_TOOL_RULES["messages"]
        raise RunSettingError("invalid_request", messages["invalid"], "invalid", "native_tools",
                              messages["invalid_remedy"])
    return tuple(value)


def run_opt_ins(request: RunRequest) -> dict[str, Any]:
    """The opt-in fields of a run frame: only those the request sets, so a
    request that uses no feature is the same frame as before."""
    fields: dict[str, Any] = {}
    if request.max_used_percent:
        fields["max_used_percent"] = {key: float(value) for key, value in request.max_used_percent.items()}
        fields["on_unavailable"] = request.on_unavailable
    try:
        if request.permissions == "app_tools":
            fields["app_tools"] = app_tools_fields(request.app_tools)
            if request.system_prompt is not None:
                fields["system_prompt"] = request.system_prompt
            return fields
        tools = native_tool_selection(request.native_tools)
    except RunSettingError as error:
        raise WireError(error.code, error.message, error.reason, error.tool, error.remedy) from None
    if request.max_turns is not None:
        fields["max_turns"] = request.max_turns
    if tools:
        fields["native_tools"] = list(tools)
    if request.artifact_dir is not None:
        fields["artifact_dir"] = _path_text(request.artifact_dir, "artifact directory")
    if request.permissions == "user_cli":
        fields["workspace_trusted"] = request.workspace_trusted
    if request.approval_policy is not None:
        from .. import _protocol_tables as tables
        if request.approval_policy not in tables.APPROVAL_POLICY["values"]:
            raise WireError("invalid_request", tables.APPROVAL_POLICY["invalid"])
        fields.update(approval_policy=request.approval_policy, policy_decision=True)
    if request.approval_timeout_seconds is not None:
        fields["approval_timeout_seconds"] = _deadline(request.approval_timeout_seconds)
    if type(request.answer_deltas) is not bool:
        raise _bad_request(_protocol_tables.RUN_VALIDATION_MESSAGES["selector"].format(
            parameter="answer_deltas", domain=_protocol_tables.RUN_SELECTOR_DOMAINS["answer_deltas"]))
    if request.answer_deltas:
        fields["answer_deltas"] = True
    if request.session != "ephemeral":
        if request.session != "persistent":
            raise _bad_request("Choose an ephemeral or persistent session.")
        fields["session"] = request.session
    if request.resume_session_id is not None:
        fields["resume_session_id"] = _optional_text(request.resume_session_id, "session ID")
    return fields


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
    features = frozenset(opt_ins) - {"policy_decision"}  # required of every core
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
