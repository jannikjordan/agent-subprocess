"""The Python SDK's literal tables and frame tables."""

import json
import re
import textwrap
from dataclasses import replace

import feature_tables
import host_tables

from .model import FORBIDDEN, Check, Choices, EveryMember, Field, Items, Payload, Rule, Table, Variants
from .rules import TYPES


def wrap(line: str, width: int = 100) -> list[str]:
    """Break a long assignment after commas, continuation lines indented."""
    return textwrap.wrap(line, width, subsequent_indent="    ", break_long_words=False, break_on_hyphens=False)


def sdk_lines(load) -> list[str]:
    """Tables only the SDK's codec reads."""
    common = load("common")
    lines = [f"MAX_{name.upper()} = {value}" for name, value in common["x-limits"].items()]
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
    lines.append(f"MAX_COUNT = {load('common')['$defs']['usage_count']['maximum']}")
    images = load("run")["properties"]["images"]
    for name, key in (("MAX_IMAGE_BYTES", "x-decoded-bytes"), ("MAX_IMAGE_COUNT", "maxItems"),
                      ("MAX_IMAGE_BASE64_BYTES", "x-aggregate-encoded-bytes")):
        lines.append(f"{name} = {images[key]}")
    lines.append(f"PLAN_AUTH = {tuple(common['x-plan-auth'])!r}")
    lines.append(f"APP_TOOLS_PERMISSION = {query['x-app-profile']!r}")
    lines += input_message_lines(load)
    lines += run_request_lines(load)
    lines += opt_in_lines(load)
    lines += chat_request_lines(load)
    lines += model_request_lines(load)
    lines += policy_reply_lines(load)
    lines += status_query_lines(load)
    return lines


def input_message_lines(load) -> list[str]:
    """The refusals of input values that an SDK raises before it starts a core, each with one home,
    and the size from which a check frame carries a text as its length."""
    run, chat = load("run")["x-run-check"], load("open-session")["x-chat-check"]
    messages = load("common")["x-sdk-input-messages"] | {
        name: run[name] for name in ("auth", "provider", "provider_launch", "permission_profile")}
    trust = load("workspace-trust")["x-trust-messages"]
    messages |= {"approval_mode": chat["mode_identifier"], "acknowledgement": chat["acknowledgement"],
                 "payload": run["schema_payload"], "prompt_file_size": run["prompt_size"],
                 "prompt": run["prompt"], "model_literal": run["model_literal"], "report_spec": run["report_spec"],
                 "unencodable": run["unencodable"], "trust_token": trust["malformed_token"],
                 "auth_bad_frame": load("auth")["x-auth-messages"]["bad_frame"]}
    long_text = next(shape for shape in load("check")["$defs"]["marker"]["oneOf"]
                     if "$long" in shape.get("properties", {}))
    return ["INPUT_MESSAGES = {", *(f"    {name!r}: {text!r}," for name, text in messages.items()), "}",
            f"CHECK_LONG_BYTES = {long_text['properties']['$long']['minimum'] - 1}"]


def run_request_lines(load) -> list[str]:
    """The session fields of a run request."""
    run = load("run")
    session = run["properties"]["session"]
    default = session["default"]
    fields = session_fields("run", session["enum"], default)
    return [f"RUN_SESSION_DEFAULT = {default!r}",
            f"RUN_SESSION_FIELDS = {fields!r}",
            f"RUN_SESSION_ERROR = {run['x-run-check']['session']!r}"]


def session_fields(name: str, values: list, default: str) -> dict:
    """What a frame carries for each session value: nothing for the default."""
    if default not in values:
        raise ValueError(f"The default {name} session must be a session value")
    return {value: {} if value == default else {"session": value} for value in values}


def chat_request_lines(load) -> list[str]:
    """What the frame of a chat and the check of its settings leave out."""
    schema = load("open-session")
    forbidden = {name for rule in schema["then"]["not"]["anyOf"] for name in rule["required"]}
    # The encoder writes what a chat of the user's CLI requires, and drops these of an app tool chat.
    omitted = tuple(name for name in schema["else"]["required"] if name in forbidden)
    settings = load("check")["$defs"]["chat_selection"]
    left_out, members = settings["x-left-out-while-unset"], settings["properties"]
    if len(set(left_out)) != len(left_out) or any(
            name not in members or members[name]["default"] is not None for name in left_out):
        raise ValueError("x-left-out-while-unset must name distinct chat settings that are null while unset")
    sessions = session_fields("chat", schema["properties"]["session"]["enum"], members["session"]["default"])
    return [f"APP_SESSION_OMITTED = {omitted!r}",
            f"CHAT_SESSION_FIELDS = {sessions!r}",
            f"CHECK_CHAT_LEFT_OUT = {tuple(left_out)!r}"]


def model_request_lines(load) -> list[str]:
    """The inventory operations that may ask for the model catalog, and the one it is asked as."""
    operation = feature_tables.model_operation(load)
    return [f"MODEL_OPERATIONS = {(None, operation)!r}", f"MODEL_OPERATION = {operation!r}"]


def policy_reply_lines(load) -> list[str]:
    """The refusal of an app's own reply while a policy answers the approvals."""
    reply = load("session-command")["x-policy-reply"]
    if reply["code"] not in load("common")["$defs"]["error_code"]["enum"] or not (isinstance(reply["message"], str) and reply["message"]):
        raise ValueError(f"x-policy-reply must name an error code and say why: {reply}")
    return [f"POLICY_MANUAL_REPLY = {(reply['code'], reply['message'])!r}"]


def opt_in_lines(load) -> list[str]:
    """The members an SDK asks for on a request: distinct optional members that may be true."""
    def members(name: str, names: list) -> tuple:
        schema = load(name)
        if not names or len(set(names)) != len(names) or any(
                member in schema["required"] or not _may_be_true(schema["properties"].get(member, {}))
                for member in names):
            raise ValueError(f"x-sdk-opt-ins of {name} must name distinct optional boolean members: {names}")
        return tuple(names)

    inventory = load("list-providers")
    condition, allowed = inventory["if"]["anyOf"], inventory["then"]["properties"]["operation"]["const"]
    gated = {member for rule in condition for member in rule["required"]}
    by_operation = {}
    for operation, names in inventory["x-sdk-opt-ins"].items():
        if operation not in inventory["properties"]["operation"]["enum"] or gated & set(names) and operation != allowed:
            raise ValueError(f"x-sdk-opt-ins of list-providers asks {operation} for what it does not allow")
        by_operation[operation] = members("list-providers", names)
    return [f"RUN_OPT_INS = {members('run', load('run')['x-sdk-opt-ins'])!r}",
            f"INVENTORY_OPT_INS = {by_operation!r}",
            f"INSTALL_OPT_INS = {members('install-cli', load('install-cli')['x-sdk-opt-ins'])!r}"]


def _may_be_true(member: dict) -> bool:
    return (("type" in member or "const" in member) and member.get("type", "boolean") == "boolean"
            and member.get("const", True) is True and True in member.get("enum", [True]))


def status_query_lines(load) -> list[str]:
    """The accepted retention pairs and fallback row layout of status questions."""
    definitions = load("feature-status")["$defs"]
    legacy, run = definitions["legacy_query"], definitions["run_query"]
    operations = run["properties"]["operation"]["enum"]
    pairs = {}
    resumable = {None: legacy["x-resume-sessions"], **run["x-resume-sessions"]}
    if set(resumable) != {None, *operations}:
        raise ValueError("Resume sessions must cover each query operation")
    for operation, sessions in resumable.items():
        domain = (legacy if operation is None else run)["properties"]["session"]["enum"]
        if not set(sessions) <= set(domain):
            raise ValueError("Resume sessions must be in the query session domain")
        pairs[operation] = tuple((session, resume) for session in domain for resume in (False, True)
                                 if not resume or session in sessions)
    scopes = feature_tables.discovery_scopes(load)
    layouts = run["x-discovery-operations"]
    if set(layouts) != set(operations) or any(
        layout["scope"] not in scopes.values() or type(layout["native_tools"]) is not bool
        for layout in layouts.values()
    ):
        raise ValueError("Invalid discovery operation layout")
    discovery = {operation: ((None, layout["scope"]), layout["native_tools"])
                 for operation, layout in layouts.items()}
    # The app profile lists its selected parts first, then chat features, then other selections.
    ordered = tuple(sorted(load("common")["x-discovery-features"],
                           key=lambda name: (scopes.get(name) != "selected", scopes.get(name) != "chat")))
    profile_order = {run["x-app-profile"]: ordered}
    return [f"QUERY_RETENTION_PAIRS = {pairs!r}",
            f"QUERY_DISCOVERY = {discovery!r}",
            f"QUERY_PROFILE_SELECTION_ORDER = {profile_order!r}"]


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
        if name in {"DROPPABLE", "RUN_MODE", *host_tables.NOT_IN_PYTHON}:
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
    common = model.load("common")
    lines.append("# Sign-in reasons of an inventory entry that are public error codes.")
    lines.append(f"PUBLIC_AUTH_REASONS = {tuple(common['x-public-auth-reasons'])!r}")
    lines.append(f"IMAGE_CLEANUP_MESSAGE = {common['x-image-cleanup-message']!r}")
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


class Tree:
    """A literal that breaks into one entry per line where it does not fit."""

    def __init__(self, opening: str, entries: list, closing: str):
        self.opening, self.entries, self.closing = opening, entries, closing

    def holds_mapping(self) -> bool:
        return self.opening.endswith("{") or any(
            isinstance(value, Tree) and value.holds_mapping() for _, value in self.entries)

    def flat(self) -> str:
        """The literal on one line."""
        line = ", ".join(head + (value if isinstance(value, str) else value.flat()) for head, value in self.entries)
        single = "," if self.opening == "(" and len(self.entries) == 1 else ""
        return f"{self.opening}{line}{single}{self.closing}"

    def render(self, indent: str = "", prefix: str = "", width: int = 118) -> str:
        line = self.flat()
        # A table keeps one line per member; only a short one of plain members stays on one.
        dictionary = self.opening.endswith("{")
        plain = all(isinstance(value, str) for _, value in self.entries)
        if (plain or not dictionary) and not any(
                isinstance(value, Tree) and value.holds_mapping() for _, value in self.entries) \
                and len(indent) + len(prefix) + len(line) < width:
            return line
        inner = indent + "    "
        lines = [self.opening]
        for head, value in self.entries:
            text = value if isinstance(value, str) else value.render(inner, head, width)
            lines.append(f"{inner}{head}{text},")
        return "\n".join(lines + [indent + self.closing])


def call(name: str, *arguments, **keywords):
    """The source of a call; a default keyword value of None is left out."""
    entries = [("", value) for value in arguments]
    entries += [(f"{key}=", value) for key, value in keywords.items() if value is not None]
    return Tree(f"{name}(", entries, ")")


def mapping(entries: dict, wrapper: str = "") -> Tree:
    opening, closing = (f"{wrapper}({{", "})") if wrapper else ("{", "}")
    return Tree(opening, [(f"{name!r}: ", value) for name, value in entries.items()], closing)


def check_source(check: Check):
    """The Python source of one check: the function of its name in `_codec/fields.py`."""
    name, args = f"_{check.kind}", check.args
    if not args:
        return name
    if check.kind == "text":
        least, most, pattern = args
        return call(name, str(least), str(most), pattern=None if pattern is None else repr(pattern))
    if check.kind == "array":
        each, least, most, unique = args
        return call(name, *([] if each is None else [check_source(each)]), unique="True" if unique else None,
                    least=str(least) if least else None, most=None if most is None else str(most))
    source = [check_source(value) if isinstance(value, Check) else repr(value) for value in args if value is not None]
    if check.kind in ("matches", "lacking"):
        source[-1] = call("re.compile", source[-1])
    return call(name, *source)


def field_source(field: Field):
    """The source of one member."""
    if field == FORBIDDEN:
        return "_FORBIDDEN"
    keywords = dict(required=None if field.required else "False", inner=inner_source(field.inner),
                    unsigned="True" if field.unsigned else None, unique="True" if field.unique else None)
    return call("Field", check_source(field.check), **keywords)


def inner_source(inner: object):
    """The source of what a value holds inside, None for nothing."""
    match inner:
        case None:
            return None
        case True:
            return "True"
        case Table():
            return mapping({name: field_source(field) for name, field in inner.members.items()},
                           "_ClosedMembers" if inner.closed else "")
        case Items(each=None):
            return "(None,)"
        case Items():
            each = inner.each if isinstance(inner.each, str) else inner_source(inner.each)
            return Tree("(", [("", each)], ")")
        case EveryMember():
            return call("_EveryMember", field_source(inner.field))
        case Payload():
            return call("PlainPayload" if inner.plain else "ExactPayload", str(inner.limit))
    raise ValueError(f"the tables do not spell this: {inner}")


def table_source(table: object) -> Tree:
    """The source of one table of `frames.describe`."""
    match table:
        case Variants():
            return mapping({name: inner_source(value) for name, value in table.tables.items()})
        case Choices():
            return Tree("(", [("", repr(row)) for row in table.rows], ")")
    return inner_source(table)


# The rules of `model.Rule` that the SDK applies to sign-in frames, as `_codec/fields.py` spells them.
RULE_KINDS = ("all", "one", "not", "if", "member", "in", "is")


def rule_source(rule: Rule):
    """The source of one rule across members; fails for one the SDK has no function for."""
    if rule.kind not in RULE_KINDS or rule.kind == "is" and rule.args[0] not in TYPES:
        raise ValueError(f"the Python SDK has no function for this rule: {rule.kind} {rule.args}")
    return call(f"_{rule.kind}", *(rule_source(value) if isinstance(value, Rule) else repr(value)
                                   for value in rule.args))


def tables_below(place: str, shape: object):
    """(place, table) of a shape and of every table it holds."""
    match shape:
        case Table():
            yield place, shape
            for name, field in shape.members.items():
                yield from tables_below(f"{place}.{name}", field.inner)
        case Variants():
            for name, each in shape.tables.items():
                yield from tables_below(f"{place}.{name}", each)
        case Items():
            yield from tables_below(f"{place}[]", shape.each)
        case EveryMember():
            yield from tables_below(f"{place}.*", shape.field.inner)
        case Payload():
            yield from tables_below(place, shape.shape)


def auth_rules(tables: dict) -> list[str]:
    """The rules across the members of a sign-in event and result. The other frames' rules are
    checked in the codec."""
    event, finished = tables.get("AUTH_EVENT"), tables.get("AUTH_FINISHED")
    if event is None or finished is None:
        raise ValueError("the schemas name no sign-in event or result table")
    emitted = {"AUTH_EVENT": "AUTH_EVENT_RULE", "AUTH_FINISHED.auth": "AUTH_RESULT_RULE"}
    rules = {}
    for root in ("AUTH_EVENT", "AUTH_DATA", "AUTH_FINISHED"):
        for place, table in tables_below(root, tables.get(root)):
            if place in emitted:
                rules[emitted[place]] = table.rules
            elif table.rules:
                raise ValueError(f"the Python SDK does not check the rules of this sign-in table: {place}")
    return [f"{name} = {rule_source(Rule('all', found)).render('', f'{name} = ')}" for name, found in rules.items()]


def render_frames(tables: dict) -> str:
    """The module of the frame tables."""
    # The SDK compares the members of a cached status row itself (`_codec/providers.py`).
    tables = {**tables, "STATUS_ROW": replace(tables["STATUS_ROW"], closed=False)}
    bodies = [f"{name} = {table_source(table).render('', f'{name} = ')}" for name, table in tables.items()]
    bodies += auth_rules(tables)
    text = "\n".join(bodies)
    helpers = sorted(set(re.findall(r"(?<![\w.'\"])(_[A-Za-z_]+|Field|ExactPayload|PlainPayload)\b", text)))
    lines = [
        '"""Generated from the protocol schemas. Do not edit.',
        "",
        "Regenerate with `python scripts/checks/gen_protocol_tables.py write`.",
        '"""',
        "",
        *(["import re", ""] if "re.compile(" in text else []),
        "from ._codec.fields import (",
        *(f"    {name}," for name in helpers),
        ")",
        "",
        *bodies,
    ]
    return "\n".join(lines) + "\n"
