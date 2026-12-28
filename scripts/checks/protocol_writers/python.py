"""The Python SDK's literal tables."""

import json
import textwrap

import feature_tables
import host_tables


def wrap(line: str, width: int = 100) -> list[str]:
    """Break a long assignment after commas, continuation lines indented."""
    return textwrap.wrap(line, width, subsequent_indent="    ", break_long_words=False, break_on_hyphens=False)


def sdk_lines(load) -> list[str]:
    """Tables only the SDK's codec reads."""
    common = load("common")
    lines = [f"MAX_{name.upper()} = {value}" for name, value in common["x-limits"].items()]
    lines += [f"OPT_IN_{name.upper()} = {value!r}" for name, value in common["x-opt-in"].items()]
    lines.append(f"PROTOCOL_VERSION = {load('hello')['properties']['protocol']['const']}")
    definitions = common["$defs"]
    for name, path in (("WIRE_ID_PATTERN", "wire_id"), ("IDENTIFIER_PATTERN", "open_identifier")):
        lines.append(f"{name} = {definitions[path]['pattern'].removeprefix('^').removesuffix('$')!r}")
    lines.append(f"SDK_ACTIVITY = {definitions['sdk_activity']['const']!r}")
    lines.append(f"STATUS_OF_CODE = {common['x-status-of-code']!r}")
    query = load("feature-status")["$defs"]["run_query"]
    lines.append(f"PERMISSIONS = {tuple(query['properties']['permissions']['enum'])!r}")
    lines.append(f"QUERY_OPERATIONS = {tuple(query['properties']['operation']['enum'])!r}")
    lines.append(f"QUERY_SESSIONS = {tuple(v for v in query['properties']['session']['enum'] if v is not None)!r}")
    message = load("install-cli")["$defs"]["result"]["properties"]["error"]["properties"]["message"]
    lines.append(f"AUTH_MESSAGE_LENGTH = {(message['minLength'], message['maxLength'])!r}")
    lines.append(f"MAX_COUNT = {load('common')['$defs']['usage_count']['maximum']}")
    lines.append(f"APP_TOOLS_PERMISSION = {query['x-app-profile']!r}")
    return lines


def render(data: dict, model) -> str:
    """The Python module for `data`, deterministic and formatted. `model` is the generator."""
    lines = [
        '"""Generated from the protocol schemas and runner settings. Do not edit.',
        "",
        "Regenerate with `python scripts/checks/gen_protocol_tables.py write`.",
        '"""',
        "",
    ]
    for name, items in data.items():
        if name in {"DROPPABLE", "RUN_MODE"}:
            continue
        if isinstance(items, int):
            lines.append(f"{name} = {items}")
        elif isinstance(items, tuple):
            body = ", ".join(json.dumps(item) for item in items)
            lines.append(f"{name} = ({body},)")
        elif isinstance(items, dict):
            lines.append(f"{name} = {{")
            for kind, choices in sorted(items.items()):
                body = ", ".join(json.dumps(item) for item in sorted(choices))
                lines.append(f"    {json.dumps(kind)}: frozenset({{{body}}}),")
            lines.append("}")
        else:
            body = ", ".join(json.dumps(item) for item in sorted(items))
            lines.extend(wrap(f"{name} = frozenset({{{body}}})"))
    lines.append(f"CONFIGURED_RUN = {model.load('run')['x-configured-run']!r}")
    lines.append("# (kind, tool_call status or None): the frames a queue may drop.")
    rules = ", ".join(f"({json.dumps(kind)}, {json.dumps(status) if status else None})" for kind, status in data["DROPPABLE"])
    lines.append(f"DROPPABLE = frozenset({{{rules}}})")
    lines.append(f"PERSISTENT_SESSION_COMMANDS = {tuple(model.load('common')['x-persistent-session-commands'])!r}")
    lines.append(f"DISCOVERY_FEATURES = {tuple(model.load('common')['x-discovery-features'])!r}")
    lines.append(f"DISCOVERY_SCOPES = {feature_tables.discovery_scopes(model.load)!r}")
    lines.append(f"NATIVE_TOOL_RULES = {feature_tables.native_tool_rules(model.load)!r}")
    lines.append(f"APP_SERVER_RESERVED_NAMES = {model.app_server_reserved_names()!r}")
    lines.append(f"APP_TOOLS_NATIVE = {tuple(model.load('run')['$defs']['app_tools_config']['properties']['native_tools']['items']['enum'])!r}")
    app_reasons = model.load("common")["$defs"]["run_error"]["else"]["else"]["then"]["oneOf"]
    app_codes = {
        reason: branch["properties"]["code"]["const"]
        for branch in app_reasons for reason in branch["properties"]["reason"]["enum"]
        if reason != "workspace_untrusted"
    }
    lines.append(f"APP_TOOLS_ERROR_REASONS = {app_codes!r}")
    lines.append(f"ADMISSION_ROUTES = {model.admission_routes()!r}")
    lines.append("# (tool, provider, os, operation, permissions, retention, minimum, live_verified)")
    lines.append(f"NATIVE_TOOL_CANDIDATES = {feature_tables.native_tool_candidates(model.load, model.RUN_EVIDENCE)!r}")
    lines += sdk_lines(model.load)
    lines += host_tables.python_lines(model.load, model.pointer)
    lines.append(f"APPROVAL_POLICY = {model.load('run')['x-approval-policy']!r}")
    lines.append(f"POLICY_EVIDENCE = {model.policy_evidence()!r}")
    lines.append(f"POLICY_DISABLED = {dict((row[:6], row[6]) for row in model.policy_tables()[1])!r}")
    run = data["RUN_MODE"]
    lines.append("# Run-mode rules and evidence (x-run-mode-rules, src/protocol/run-evidence.json).")
    lines.append(f"RUN_LABELS = {run['labels']!r}")
    lines.append(f"RUN_SELECTOR_DOMAINS = {run['selectors']!r}")
    lines.append(f"RUN_VALIDATION_MESSAGES = {run['validation_messages']!r}")
    lines.append(f"RUN_FEATURES = {tuple(run['features'])!r}")
    lines.append(f"RUN_USAGE_FEATURES = {run['usage_features']!r}")
    lines.append(f"MAX_TURNS = {model.load('run')['properties']['max_turns']['maximum']}")
    lines.append("RUN_RULES = (")
    lines.extend(f"    {rule!r}," for rule in run["rules"])
    lines.append(")")
    lines.append(f"RUN_REMEDY = {run['remedy']!r}")
    lines.append("# (feature, provider, os, permissions, retention) of each verified route.")
    lines.append("RUN_EVIDENCE = frozenset({")
    lines.extend(f"    {key!r}," for key in run["evidence"])
    lines.append("})")
    return "\n".join(lines) + "\n"
