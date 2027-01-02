"""What the frame tables accept from a schema, checked over every node before any of
it is built or merged: a misspelled annotation or an untranslated constraint would
otherwise drop a rule from the generated tables."""


def _flag(value: object) -> bool:
    return type(value) is bool


def _word(*words: str):
    return lambda value: type(value) is str and value in words


def _is(kind: type):
    return lambda value: type(value) is kind


# The constraints each named check of the SDK stands for. A check may read looser than its schema, which
# the annotation says; a new kind of constraint beside it is refused. `executable_path` takes both lengths
# from the schema, and `prompt_text` implements exactly the values below.
CHECKS = {
    "display_path": set(),
    "executable_path": {"minLength", "maxLength"},
    "is_nonempty_str": {"format", "pattern"},
    "is_protocol_token": {"const"},
    "is_str": {"const", "enum", "minLength", "pattern", "not"},
    "prompt_text": {"minLength", "maxLength", "pattern"},
    "text_map": set(),
}
PROMPT_TEXT = {"minLength": 1, "maxLength": 1_048_576, "pattern": "^[^\\x00]*$"}

# What the frame tables read, each with the values it takes.
FRAME_ANNOTATIONS = {
    "x-integer": _word("whole", "token", "unsigned"),
    "x-payload": _word("json", "exact", "plain"),
    "x-check": _word(*CHECKS),
    "x-unique": _flag, "x-unique-items": _flag, "x-distinct": _flag, "x-closed": _flag,
    "x-forbidden": lambda value: value is True,
    "x-max-bytes": _is(str), "x-frame": _is(dict), "x-codes": _is(dict), "x-inventory": _is(dict),
    "x-names": _is(list), "x-table": lambda value: value is None or type(value) is str,
}
# Read by the other tables and writers, which hold their own checks of the values.
OTHER_ANNOTATIONS = frozenset("""
    x-address x-aggregate-encoded-bytes x-app-profile x-approval-policy x-plan-auth x-auth-caller-terminal
    x-auth-device-timeout-hint x-auth-logout x-auth-messages x-auth-status x-auth-timeout-code x-auth-timeout-hints x-auth-transport
    x-chat-check x-claude-minimum x-cli-output x-code x-configured-run x-decoded-bytes x-discovery-features
    x-discovery-operations x-discovery-scopes x-droppable
    x-image-cleanup-message x-install-sources x-left-out-while-unset x-limits x-model-operations x-native-tool-rules x-opt-in x-persistent-session-commands
    x-policy-reply x-protected x-public-auth-reasons x-resume-sessions x-run-check x-run-mode-rules x-run-status x-sdk-input-messages x-sdk-opt-ins x-sign-in-kinds x-status-of-code x-trust-messages
    x-tool-data
""".split())

# The schemas the frame tables are built from; only their constraints count.
FRAME_SCHEMAS = ("auth", "auth-event", "checked", "cli-update", "commands-done", "common", "event", "finished", "hello",
                 "install-cli", "chat-change", "local-only", "self-test", "session-command", "session-event", "status", "workspace-trust")
# The schema keywords that narrow a value, and those the tables translate for each type. The rules across
# the members of an object (`not`, `dependent*`, and untyped branches) are `rules.py`'s, which refuses
# a keyword it has no rule for.
CONSTRAINTS = frozenset("""pattern minLength maxLength minimum maximum exclusiveMinimum exclusiveMaximum
    multipleOf minItems maxItems uniqueItems contains prefixItems additionalItems minProperties maxProperties
    patternProperties propertyNames dependentRequired dependentSchemas format not const enum""".split())
TRANSLATED = {
    "string": {"pattern", "minLength", "maxLength", "not", "const", "enum", "format"},  # a time is parsed later
    "integer": {"minimum", "maximum", "const", "enum"},
    "number": {"minimum", "maximum"},
    "boolean": {"const", "enum"},
    "object": {"not", "dependentRequired", "dependentSchemas"},
    "array": {"minItems", "maxItems", "uniqueItems", "const"},
}
# Nodes no `Field` is built from, with the constraints they state: requests the SDK writes or the core reads,
# and the lists a specialized builder reads by hand. The status row and features translate none.
_DEADLINE = {"exclusiveMinimum"}
_TUPLE = {"minItems", "maxItems", "prefixItems"}
SPECIAL = {
    "cli-update/properties/deadline_seconds": _DEADLINE,
    "common/$defs/deadline_seconds": _DEADLINE,
    "install-cli/properties/deadline_seconds": _DEADLINE,
    "workspace-trust/properties/deadline_seconds": _DEADLINE,
    "common/$defs/executable": {"minItems", "prefixItems"},
    "finished/oneOf/2/properties/providers": _TUPLE,
    "status/$defs/status_answers/properties/queries/items": _TUPLE,
    "status/$defs/status_answers/properties/queries/items/prefixItems/0": _TUPLE,
    "status/properties/features": set(),
    "status/$defs/row": set(),
}


def check_schemas(load, stems: list[str]) -> None:
    """Check the annotations of every schema, and the constraints of the frame schemas."""
    from .schema_fields import Walker  # it imports this module

    limits = load("common")["x-limits"]
    resolve = Walker(load).resolve
    for stem in stems:
        tables: list = []
        _walk(load(stem), stem, limits if stem in FRAME_SCHEMAS else None, tables, resolve)
        if len(tables) != len(set(tables)):
            raise ValueError(f"{stem} names a table twice: {tables}")


def _walk(node: object, where: str, limits: dict | None, tables: list, resolve) -> None:
    """One node and all below it; `limits` is None where constraints do not count."""
    if isinstance(node, list):
        for index, item in enumerate(node):
            _walk(item, f"{where}/{index}", limits, tables, resolve)
    if not isinstance(node, dict):
        return
    for name, value in node.items():
        if name.startswith("x-") and name not in OTHER_ANNOTATIONS:
            if name not in FRAME_ANNOTATIONS or not FRAME_ANNOTATIONS[name](value):
                raise ValueError(f"unknown annotation or value at {where}: {name} = {value!r}")
    if node.get("x-table") is not None:
        tables.append(node["x-table"])
    if limits is not None:
        # What stands beside a reference narrows the referred node, so both are checked as one.
        narrowed = resolve(where.split("/")[0], node)[1] if CONSTRAINTS & node.keys() else node
        _constraints(narrowed, where, limits)
    for name, value in node.items():
        # An annotation's value is data, except the shape the frame takes instead.
        _walk(value, f"{where}/{name}", limits if not name.startswith("x-") or name == "x-frame" else None,
              tables, resolve)


def _constraints(node: dict, where: str, limits: dict) -> None:
    """Refuse a constraint the tables do not translate for this node."""
    stated = {key: node[key] for key in CONSTRAINTS & node.keys()}
    kind = node.get("type")
    if isinstance(kind, list):
        kind = next(name for name in kind if name != "null")
    check = node.get("x-check")
    if where in SPECIAL:
        known = SPECIAL[where]
    elif check is not None:
        known = CHECKS[check]
        if check == "prompt_text" and stated != PROMPT_TEXT:
            raise ValueError(f"the prompt text check implements {PROMPT_TEXT}: {node}")
        if check == "executable_path" and stated.keys() != known:
            raise ValueError(f"an executable path states both lengths: {node}")
    elif "x-payload" in node or node.get("x-integer") == "token":
        known = set()
    elif "x-max-bytes" in node:  # at most that many characters and bytes, and nothing else
        known = {"maxLength"} if node.get("maxLength") == limits.get(node["x-max-bytes"]) else set()
    elif not isinstance(kind, str):  # no type: a branch of a rule across members, or a plain choice
        return
    elif {"const", "enum"} & stated.keys():  # the values are the whole rule
        known = TRANSLATED.get(kind, set()) & {"const", "enum"}
    else:
        known = TRANSLATED.get(kind, set())
    if stated.keys() - known:
        raise ValueError(f"the tables do not translate {', '.join(sorted(stated.keys() - known))} at {where}: {node}")
