"""The Python SDK's frame tables: one `Field` for every member the core may send,
and for every member of a session command."""

import re

from . import schema_rules
from .schema_fields import Tree, Walker, call, mapping

# Who reads a `commands_done`: an interactive session, or a configured run.
BARRIERS = {"interactive": "COMMANDS_DONE", "configured_run": "RUN_COMMANDS_DONE"}


def update_error(walker: Walker, entries: dict) -> None:
    """A failed update names a code that one of the result cases admits."""
    result = walker.node("cli-update", "/$defs/result")[1]
    error = walker.members("cli-update", result["properties"]["error"])
    codes = []
    for case in result["oneOf"]:
        code = case["properties"].get("error", {}).get("properties", {}).get("code", {})
        codes += code.get("enum", [code["const"]] if "const" in code else [])
    error["code"] = call("Field", call("_one_of", *map(repr, dict.fromkeys(codes))), unique="True")
    inner = mapping(error, walker.wrapper(result["properties"]["error"]))
    entries["error"] = call("Field", "_is_object", required="False", inner=inner, unique="True")


def check_forbidden(branches: dict) -> None:
    """The tables forbid every other operation's member, so an open branch has to say exactly that."""
    for name, branch in branches.items():
        if branch.get("additionalProperties") is False:
            continue  # closed: no other member at all
        stated = branch.get("not", {})
        others = sorted(([other] for other in branches if other != name))
        if stated.keys() != {"anyOf"} or sorted(rule.get("required", []) for rule in stated["anyOf"]) != others \
                or any(rule.keys() != {"required"} for rule in stated["anyOf"]):
            raise ValueError(f"the finished branch of {name} does not forbid the other operations: {stated}")


def finished(walker: Walker) -> dict[str, Tree]:
    """One `finished` table per operation: its own member, and every other forbidden."""
    branches = {next(name for name in branch["required"] if name != "type"): branch
                for branch in walker.load("finished")["oneOf"]}
    check_forbidden(branches)
    tables = {}
    for name, branch in branches.items():
        if "x-table" not in branch:
            raise ValueError(f"finished has an operation without x-table: {name}")
        if branch["x-table"] is None:  # decoded by its own reader
            continue
        # The inventory's entries have their own table, so the walker passes them over.
        shared = {**branch, "properties": {key: node for key, node in branch["properties"].items() if key != "providers"}}
        entries = walker.members("finished", shared, branch.get("x-unique", False))
        if name == "cli_update":
            stem, member = walker.resolve("finished", branch["properties"][name])
            result = walker.members(stem, member)
            update_error(walker, result)
            entries[name] = call("Field", "_is_object", inner=mapping(result, walker.wrapper(member)), unique="True")
        if name == "providers":
            entries[name] = call("Field", "_is_list", inner=Tree("(", [("", "PROVIDER_INFO")], ")"))
        entries.update({other: "_FORBIDDEN" for other in branches if other != name})
        tables[f"{branch['x-table']}_FINISHED"] = mapping(entries)
    return tables


def commands_done(walker: Walker) -> dict[str, Tree]:
    """The barrier of each reader: the codes it admits differ."""
    schema = walker.load("commands-done")
    codes = schema["properties"]["error_code"].get("x-codes")
    if codes is None or set(codes) != set(BARRIERS):
        raise ValueError("commands-done needs x-codes for every reader of the barrier")
    shared = {**schema, "properties": {name: node for name, node in schema["properties"].items() if name != "error_code"}}
    tables = {}
    for reader, name in BARRIERS.items():
        entries = walker.members("commands-done", shared)
        allowed = [value for code in codes[reader] for value in enum_of(walker, code)]
        check = call("_optional", call("_one_of", *map(repr, dict.fromkeys(allowed))))
        entries["error_code"] = call("Field", check, unique="True")
        tables[name] = mapping(entries)
    return tables


def enum_of(walker: Walker, definition: str) -> list:
    """The values of a common code definition, one set or several together."""
    node = walker.node("common", f"/$defs/{definition}")[1]
    return node.get("enum") or [value for entry in node["anyOf"] for value in walker.resolve("common", entry)[1]["enum"]]


def provider_info(walker: Walker) -> Tree:
    """An inventory entry, whose own error admits no opt-in code and no further detail."""
    stem, node = walker.node("common", "/$defs/provider_info")
    entries = walker.members(stem, node)
    rule = node["properties"]["error"]["x-inventory"]
    opt_in = walker.load("common")["x-opt-in"]["error_codes"]
    error = walker.members("common", walker.node("common", "/$defs/run_error")[1])
    error.update({name: "_FORBIDDEN" for name in rule["forbidden"]})
    codes = [code for code in enum_of(walker, "error_code") if code not in opt_in]
    error["code"] = call("Field", call("_one_of", *map(repr, codes)))
    entries["error"] = call("Field", "_is_optional_object", inner=mapping(error))
    return mapping(entries)


def status(walker: Walker) -> Tree:
    """A status answer, whose rows are checked as the rows of an inventory are."""
    stem, node = walker.node("status", "")
    entries = walker.members(stem, node)
    unique = "True" if node["properties"]["features"].get("x-unique-items") else None
    rows = Tree("(", [("", mapping(row_members(walker, unique), "_ClosedMembers"))], ")")
    entries["features"] = call("Field", "_is_list", inner=rows, unique="True")
    return mapping(entries, "_ClosedMembers")


def row_members(walker: Walker, unique: str | None = None) -> dict:
    """The members of a status row, whose name is one of those every registry knows."""
    stem, node = walker.node("status", "/$defs/row")
    entries = walker.members(stem, node)
    common = walker.load("common")
    extra = node["properties"]["name"]["x-names"]
    names = [*walker.load("auth")["$defs"]["feature"]["enum"], *extra, *common["x-discovery-features"],
             *(feature["name"] for feature in walker.load("run")["x-run-mode-rules"]["features"]),
             *common["x-native-tool-rules"]["tools"]]
    entries["name"] = call("Field", call("_one_of", *map(repr, dict.fromkeys(names))))
    if unique:
        for entry in entries.values():
            entry.entries.append(("unique=", unique))
    return entries


def key_values(walker: Walker) -> Tree:
    """The values of each member of a status answer's key, beside null."""
    queries = walker.load("status")["$defs"]["status_answers"]["properties"]["queries"]
    members = queries["items"]["prefixItems"][0]["prefixItems"]
    rows = []
    for member in members:
        if "anyOf" in member:
            member = walker.resolve("status", member["anyOf"][0])[1]
        rows.append(repr(tuple(value for value in member["enum"] if value is not None)))
    return Tree("(", [("", row) for row in rows], ")")


def commands(walker: Walker) -> Tree:
    """The members of each session command beside its type and ID."""
    tables = {}
    for branch in walker.load("session-command")["oneOf"]:
        kind = branch["properties"]["type"]["const"]
        entries = walker.members("session-command", branch)
        del entries["command_id"]
        forbidden = [name for name, entry in entries.items() if entry == "_FORBIDDEN"]
        # One member: two in one `required` would only forbid them together.
        if len(forbidden) > 1 or branch.get("not") != ({"required": forbidden} if forbidden else None):
            raise ValueError(f"the {kind} command does not forbid what its table forbids: {forbidden}")
        tables[kind] = mapping(entries)
    return mapping(tables)


def session_data(walker: Walker) -> Tree:
    """The `data` of each session event kind."""
    tables = {}
    for rule in walker.load("session-event")["allOf"]:
        data = rule["then"]["properties"].get("data")
        if data is not None:
            tables[rule["if"]["properties"]["kind"]["const"]] = walker.table("session-event", data["$ref"][1:])
    return mapping(tables)


def tables(load) -> dict[str, Tree]:
    """Every table, by its name in the generated module."""
    walker = Walker(load)
    return {
        "HELLO": walker.table("hello", ""),
        "EVENT": walker.table("event", ""),
        "PROVIDER_INFO": provider_info(walker),  # before the frame that lists it
        **finished(walker),
        "WINDOW": walker.table("common", "/$defs/rate_limit_window"),
        "STATUS_ROW": mapping(row_members(walker)),
        "STATUS_KEY_VALUES": key_values(walker),
        "STATUS": status(walker),
        "CHECKED": walker.table("checked", "", "_ClosedMembers"),
        "SESSION_EVENT": walker.table("session-event", ""),
        "SESSION_DATA": session_data(walker),
        **commands_done(walker),
        "SESSION_COMMANDS": commands(walker),
    }


def render(model) -> str:
    """The module of the frame tables."""
    schema_rules.check_schemas(model.load, sorted(path.name.removesuffix(".schema.json") for path in model.SCHEMAS.glob("*.schema.json")))
    bodies = [f"{name} = {tree.render('', f'{name} = ')}" for name, tree in tables(model.load).items()]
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
