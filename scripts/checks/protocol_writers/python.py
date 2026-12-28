"""The Python SDK's literal tables and frame tables."""

import json
import re
import textwrap
from dataclasses import replace

import feature_tables
import host_tables

from .frames import INSTALLERS
from .model import FORBIDDEN, Check, EveryMember, Field, Items, Payload, Positions, Rule, Table, Variants
from .rules import TYPES


def wrap(line: str, width: int = 100) -> list[str]:
    """Break a long assignment after commas, continuation lines indented."""
    return textwrap.wrap(line, width, subsequent_indent="    ", break_long_words=False, break_on_hyphens=False)


def sdk_lines(load) -> list[str]:
    """Tables only the SDK's codec reads."""
    common = load("common")
    lines = [f"MAX_{name.upper()} = {value}" for name, value in common["x-limits"].items()]
    lines.append(f"USAGE_WINDOW_MINUTES = {common['x-usage-window-minutes']!r}")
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
    return inner_source(table)


# The rules of `model.Rule` that the SDK applies to sign-in frames, as `_codec/fields.py` spells them.
RULE_KINDS = ("all", "any", "one", "not", "if", "member", "in", "is", "distinct_at", "indexes")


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


def value_source(field: Field):
    """The source of one check of a member and all it holds, for the values the SDK judges itself."""
    match field.inner:
        case Positions(fields=fields):
            return call("_positions", *(value_source(each) for each in fields))
        case Items(each=Positions() as each):
            return call("_array", call("_positions", *(value_source(part) for part in each.fields)))
    return check_source(field.check)


# `picked_rows` also holds in the SDK: `_status_rows` judges the rows of every answer.
SDK_ROW_RULES = ("picked_rows",)


def record_source(table: Table, rules: tuple):
    """The source of the check of a closed object."""
    members = mapping({name: value_source(field) for name, field in table.members.items()})
    return call("_record", members, *(rule_source(rule) for rule in rules))


def judged_checks(tables: dict) -> list[str]:
    """The checks of an inventory's status answers and installer facts."""
    answers = tables["PROVIDER_INFO"].members["status_answers"].inner.shape
    rules = tuple(rule for rule in answers.rules if rule.kind not in SDK_ROW_RULES)
    bodies = {"STATUS_ANSWERS": record_source(answers, rules),
              "INSTALLER_AVAILABILITY": mapping({
                  provider: record_source(tables[name], tables[name].rules) for provider, name in INSTALLERS.items()})}
    return [f"{name} = {tree.render('', f'{name} = ')}" for name, tree in bodies.items()]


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
    # The installer tables are checks of the SDK, not frame tables.
    bodies = [f"{name} = {table_source(table).render('', f'{name} = ')}" for name, table in tables.items()
              if name not in INSTALLERS.values()]
    bodies += judged_checks(tables) + auth_rules(tables)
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
