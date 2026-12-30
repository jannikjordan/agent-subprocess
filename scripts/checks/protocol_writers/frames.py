"""The frame tables of every SDK, without any language: one `Field` for every member
the core may send, and for every member of a session command."""

from dataclasses import replace

from . import rules, schema_rules
from .model import FORBIDDEN, Check, Choices, Field, Items, Rule, Table, Variants
from .schema_fields import Walker, declared

# Who reads a `commands_done`: an interactive session, or a configured run.
BARRIERS = {"interactive": "COMMANDS_DONE", "configured_run": "RUN_COMMANDS_DONE"}


def update_error(walker: Walker, entries: dict) -> None:
    """A failed update names a code that one of the result cases admits."""
    stem, result = walker.node("cli-update", "/$defs/result")
    error = walker.members("cli-update", result["properties"]["error"])
    codes = []
    for case in result["oneOf"]:
        code = case["properties"].get("error", {}).get("properties", {}).get("code", {})
        codes += code.get("enum", [code["const"]] if "const" in code else [])
    error["code"] = Field(Check("one_of", tuple(dict.fromkeys(codes))), unique=True)
    inner = walker.record(stem, result["properties"]["error"], error)
    entries["error"] = Field(Check("is_object"), False, inner, unique=True)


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


def finished(walker: Walker) -> dict[str, Table]:
    """One `finished` table per operation: its own member, and every other forbidden."""
    branches = {next(name for name in branch["required"] if name != "type"): branch
                for branch in walker.load("finished")["oneOf"]}
    check_forbidden(branches)
    tables = {}
    for name, branch in branches.items():
        declared(branch, read=("type",))  # the dispatch picks the branch by it
        if "x-table" not in branch:
            raise ValueError(f"finished has an operation without x-table: {name}")
        # The inventory's entries have their own table, so the walker passes them over.
        shared = {**branch, "properties": {key: node for key, node in branch["properties"].items() if key != "providers"}}
        entries = walker.members("finished", shared, branch.get("x-unique", False))
        if name == "cli_update":
            stem, member = walker.resolve("finished", branch["properties"][name])
            result = walker.members(stem, member)
            update_error(walker, result)
            entries[name] = Field(Check("is_object"), inner=walker.record(stem, member, result), unique=True)
        if name == "providers":
            entries[name] = Field(Check("is_list"), inner=Items("PROVIDER_INFO"))
        entries.update({other: FORBIDDEN for other in branches if other != name})
        # An open branch's `not` is checked above and its members forbid it; a closed one's is a rule.
        stated = shared if branch.get("additionalProperties") is False else {
            key: value for key, value in shared.items() if key != "not"}
        listed = {name: node for name, node in branch["properties"].items() if name == "providers"}
        across = (*rules.across(walker, "finished", stated), *rules.beyond(walker, "finished", listed))
        tables[f"{branch['x-table']}_FINISHED"] = Table(entries, walker.closed(branch), across, walker.head(branch))
    return tables


def commands_done(walker: Walker) -> dict[str, Table]:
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
        check = Check("optional", (Check("one_of", tuple(dict.fromkeys(allowed))),))
        entries["error_code"] = Field(check, unique=True)
        tables[name] = Table(entries, rules=rules.across(walker, "commands-done", shared), head=walker.head(shared))
    return tables


def enum_of(walker: Walker, definition: str) -> list:
    """The values of a common code definition, one set or several together."""
    node = walker.node("common", f"/$defs/{definition}")[1]
    return node.get("enum") or [value for entry in node["anyOf"] for value in walker.resolve("common", entry)[1]["enum"]]


def provider_info(walker: Walker) -> Table:
    """An inventory entry, whose own error admits no opt-in code and no further detail."""
    stem, node = walker.node("common", "/$defs/provider_info")
    entries = walker.members(stem, node)
    rule = node["properties"]["error"]["x-inventory"]
    opt_in = walker.load("common")["x-opt-in"]["error_codes"]
    failure_stem, failure = walker.node("common", "/$defs/run_error")
    error = walker.members("common", failure)
    error.update({name: FORBIDDEN for name in rule["forbidden"]})
    codes = [code for code in enum_of(walker, "error_code") if code not in opt_in]
    error["code"] = Field(Check("one_of", tuple(codes)))
    inner = walker.record(failure_stem, failure, error, closed=False)
    entries["error"] = Field(Check("is_optional_object"), inner=inner)
    return walker.record(stem, node, entries, closed=False)


def status(walker: Walker) -> Table:
    """A status answer, whose rows are checked as the rows of an inventory are."""
    stem, node = walker.node("status", "")
    entries = walker.members(stem, node)
    unique = bool(node["properties"]["features"].get("x-unique-items"))
    entries["features"] = Field(Check("is_list"), inner=Items(status_row(walker, unique)), unique=True)
    return walker.record(stem, node, entries, closed=True)


def status_row(walker: Walker, unique: bool = False) -> Table:
    """A status row, of exactly these members, in an answer or kept in an inventory entry."""
    return walker.record(*walker.node("status", "/$defs/row"), row_members(walker, unique), closed=True)


def row_members(walker: Walker, unique: bool = False) -> dict:
    """The members of a status row, whose name is one of those every registry knows."""
    stem, node = walker.node("status", "/$defs/row")
    entries = walker.members(stem, node)
    common = walker.load("common")
    extra = node["properties"]["name"]["x-names"]
    names = [*walker.load("auth")["$defs"]["feature"]["enum"], *extra, *common["x-discovery-features"],
             *(feature["name"] for feature in walker.load("run")["x-run-mode-rules"]["features"]),
             *common["x-native-tool-rules"]["tools"]]
    entries["name"] = Field(Check("one_of", tuple(dict.fromkeys(names))))
    if unique:
        entries = {name: replace(entry, unique=True) for name, entry in entries.items()}
    return entries


def key_values(walker: Walker) -> Choices:
    """The values of each member of a status answer's key, beside null."""
    queries = walker.load("status")["$defs"]["status_answers"]["properties"]["queries"]
    members = queries["items"]["prefixItems"][0]["prefixItems"]
    rows = []
    for member in members:
        if "anyOf" in member:
            member = walker.resolve("status", member["anyOf"][0])[1]
        rows.append(tuple(value for value in member["enum"] if value is not None))
    return Choices(tuple(rows))


def commands(walker: Walker) -> Variants:
    """The members of each session command beside its type and ID."""
    tables = {}
    for branch in walker.load("session-command")["oneOf"]:
        kind = branch["properties"]["type"]["const"]
        entries = walker.members("session-command", branch)
        command_id = entries.pop("command_id")
        forbidden = [name for name, entry in entries.items() if entry == FORBIDDEN]
        # One member: two in one `required` would only forbid them together.
        if len(forbidden) > 1 or branch.get("not") != ({"required": forbidden} if forbidden else None):
            raise ValueError(f"the {kind} command does not forbid what its table forbids: {forbidden}")
        stated = {key: value for key, value in branch.items() if key != "not"}  # its members say it
        # The encoder writes these two itself, so they are no members of the table.
        head = {**walker.head(branch), "command_id": command_id}
        stated["properties"] = {name: node for name, node in branch["properties"].items() if name not in head}
        tables[kind] = Table(entries, walker.closed(branch), rules=rules.across(walker, "session-command", stated), head=head)
    return Variants("type", tables)


def session_data(walker: Walker) -> Variants:
    """The `data` of each session event kind."""
    tables = {}
    for rule in walker.load("session-event")["allOf"]:
        if rules.variant(rule):
            reference = rule["then"]["properties"]["data"]["$ref"]
            tables[rule["if"]["properties"]["kind"]["const"]] = walker.table("session-event", reference[1:])
    return Variants("kind", tables)


def auth_events(walker: Walker) -> dict:
    """A sign-in event and, by its kind, what its `data` holds."""
    node = walker.node("auth-event", "")[1]
    rows, data = [], {}
    for branch in node["oneOf"]:
        stated = dict(branch["properties"])
        data[stated["kind"]["const"]] = walker.record("auth-event", stated.pop("data"))
        # The whole branch, so that no keyword beside its members goes unread.
        rows.append(rules.condition(walker, "auth-event", {**branch, "properties": stated}))
    shared = {key: value for key, value in node.items() if key != "oneOf"}
    members = walker.members("auth-event", declared(shared), node.get("x-unique", False))
    across = (Rule("one", tuple(rows)), *rules.across(walker, "auth-event", shared))
    event = Table(members, walker.closed(node), across, walker.head(node))
    return {"AUTH_EVENT": event, "AUTH_DATA": Variants("kind", data)}


def dispatch(load) -> dict:
    """The table of each frame type the core sends: by its member for `finished`, by the reader
    for `commands_done`. `session_event` also reads `data` with `SESSION_DATA`."""
    finished_tables = {next(name for name in branch["required"] if name != "type"): f"{branch['x-table']}_FINISHED"
                       for branch in load("finished")["oneOf"]}
    return {"hello": "HELLO", "event": "EVENT", "finished": finished_tables, "auth_event": "AUTH_EVENT", "status": "STATUS",
            "checked": "CHECKED", "local_only": "LOCAL_ONLY", "session_event": "SESSION_EVENT", "commands_done": dict(BARRIERS)}


def describe(load, stems: list[str]) -> dict:
    """Every table by name, in the order in which one may name another."""
    schema_rules.check_schemas(load, stems)
    walker = Walker(load)
    return {
        "HELLO": walker.table("hello", ""),
        "EVENT": walker.table("event", ""),
        "PROVIDER_INFO": provider_info(walker),  # before the frame that lists it
        **finished(walker),
        "WINDOW": walker.table("common", "/$defs/rate_limit_window"),
        "STATUS_ROW": status_row(walker),
        "STATUS_KEY_VALUES": key_values(walker),
        "STATUS": status(walker),
        "CHECKED": walker.table("checked", "", closed=True),
        "LOCAL_ONLY": walker.table("local-only", "", closed=True),
        "SESSION_EVENT": walker.table("session-event", ""),
        "SESSION_DATA": session_data(walker),
        **commands_done(walker),
        "SESSION_COMMANDS": commands(walker),
        **auth_events(walker),
    }
