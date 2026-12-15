"""Generate each SDK's wire tables and queue limits, or check them for drift.

The droppable session event kinds and every closed wire enumeration live in
the schemas, and the queue limits live in the runner contract. Each SDK
carries a generated copy so packages need no protocol files at runtime.
"""

import argparse
import functools
import json
import sys
import textwrap
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = ROOT / "protocol" / "schema"
RUNNER = ROOT / "protocol" / "conformance" / "runner.json"
TARGETS = {"python": ROOT / "sdks/python/src/agent_subprocess/_protocol_tables.py"}

# Table name, schema file and JSON pointer of an enum or const.
ENUMS = (
    ("PROVIDERS", "common", "/$defs/provider"),
    ("ERROR_CODES", "common", "/$defs/error_code"),
    ("RUN_ONLY_ERROR_CODES", "common", "/$defs/run_error_code/anyOf/1"),
    ("SESSION_ERROR_CODES", "common", "/$defs/session_error_code/anyOf/1"),
    ("SDK_ERROR_CODES", "common", "/$defs/sdk_error_code"),
    ("ERROR_REASONS", "common", "/$defs/error_reason"),
    ("APPROVAL_MODES", "common", "/$defs/approval_mode"),
    ("PLAN_EXIT_MODES", "common", "/$defs/plan_exit_mode"),
    ("SESSION_STATUSES", "common", "/$defs/session_status"),
    ("TITLE_SOURCES", "common", "/$defs/title_source"),
    ("SESSION_EVENT_KINDS", "session-event", "/properties/kind"),
    ("SESSION_STATES", "session-event", "/$defs/session/properties/state"),
    ("TOOL_CATEGORIES", "session-event", "/$defs/tool_call/properties/category"),
    ("TOOL_STATUSES", "session-event", "/$defs/tool_call/properties/status"),
    ("APPROVAL_KINDS", "session-event", "/$defs/approval/properties/kind"),
    ("APPROVAL_REVIEW_STATUSES", "session-event", "/$defs/approval_review_completed/properties/status"),
    ("DECISIONS", "session-event", "/$defs/decision"),
    ("RESOLUTION_REASONS", "session-event", "/$defs/approval_resolved/properties/reason"),
    ("NETWORK_APPROVAL_PROTOCOLS", "session-event", "/$defs/approval_action/properties/network/oneOf/1/properties/protocol"),
    ("FILE_CHANGE_KINDS", "session-event", "/$defs/approval_action/properties/changes/items/properties/kind"),
    ("PLAN_STATUSES", "session-event", "/$defs/plan/properties/entries/items/properties/status"),
    ("NOTICE_REASONS", "session-event", "/$defs/notice/properties/reason"),
    ("SDK_NOTICE_REASONS", "common", "/$defs/sdk_notice_reason"),
    ("COMMAND_OUTCOMES", "session-event", "/$defs/command_result/properties/outcome"),
    ("TURN_OUTCOMES", "session-event", "/$defs/turn_finished/properties/outcome"),
)


@functools.cache
def load(name: str) -> dict:
    """Parse one schema file by its stem (cached; callers never modify it)."""
    return json.loads((SCHEMAS / f"{name}.schema.json").read_text(encoding="utf-8"))


def pointer(document: dict, path: str):
    """Resolve a JSON pointer without escapes."""
    node = document
    for part in path.strip("/").split("/"):
        node = node[int(part)] if isinstance(node, list) else node[part]
    return node


def values(node: dict) -> list[str]:
    """The allowed values of an enum or const node."""
    if "enum" in node:
        return list(node["enum"])
    if "const" in node:
        return [node["const"]]
    raise ValueError(f"neither enum nor const: {node}")


# Subschemas that constrain other values instead of defining one.
CONDITIONS = {"if", "then", "else", "not"}


def closed_enums(schema: str, path: str = "", seen: set | None = None) -> set[tuple[str, str]]:
    """(schema, pointer) of every enum or const set reachable from a schema node, following $ref.

    The session codec checks each of them, so each needs a generated table.
    """
    seen = set() if seen is None else seen
    if (schema, path) in seen:
        return set()
    seen.add((schema, path))
    node = pointer(load(schema), path) if path else load(schema)
    found = set()
    if "enum" in node and path:
        found.add((schema, path))
    for key, child in node.items():
        if key == "$ref":
            target, _, fragment = child.partition("#")
            found |= closed_enums(target.removesuffix(".schema.json") or schema, fragment, seen)
        elif key in CONDITIONS or key == "x-droppable":
            continue
        elif isinstance(child, dict):
            found |= closed_enums(schema, f"{path}/{key}", seen)
        elif isinstance(child, list):
            for index, item in enumerate(child):
                if isinstance(item, dict):
                    found |= closed_enums(schema, f"{path}/{key}/{index}", seen)
    return found


def tables() -> dict:
    """Every table, from the schema files."""
    result = {name: values(pointer(load(schema), path)) for name, schema, path in ENUMS}
    result["DROPPABLE"] = [
        (rule["kind"], rule.get("status")) for rule in load("session-event")["x-droppable"]
    ]
    session_event = load("session-event")
    approval_rules = session_event["$defs"]["approval"]["allOf"]
    result["APPROVAL_DECISIONS"] = {
        rule["if"]["properties"]["kind"]["const"]: values(decisions["items"])
        for rule in approval_rules
        if (decisions := rule["then"]["properties"].get("decisions"))
        and "items" in decisions and "kind" in rule["if"]["properties"]
    }
    result["APPROVAL_REQUIRED_ACTION"] = {
        rule["if"]["properties"]["kind"]["const"]: rule["then"]["properties"]["action"].get("required", [])
        for rule in approval_rules
        if rule["if"]["properties"].get("preview_complete") == {"const": True}
    }
    result["INCOMPLETE_APPROVAL_DECISIONS"] = next(
        values(rule["then"]["properties"]["decisions"]["items"]) for rule in approval_rules
        if rule["if"]["properties"] == {"preview_complete": {"const": False}}
    )
    for rule in session_event["allOf"]:
        turn_id = rule["then"]["properties"].get("turn_id")
        if turn_id is not None:
            name = "NULL_TURN_KINDS" if turn_id.get("type") == "null" else "REQUIRED_TURN_KINDS"
            result[name] = values(rule["if"]["properties"]["kind"])
    tool_data = session_event["x-tool-data"]
    result["TOOL_DATA_BYTES"] = tool_data["limit_bytes"]
    result["TOOL_DATA_FIELDS"] = tool_data["fields"]
    result["ERROR_REASONS_BY_CODE"] = {
        rule["then"]["properties"]["code"]["const"]: values(rule["if"]["properties"]["reason"])
        for rule in load("common")["$defs"]["session_error"]["allOf"]
    }
    inventory = next(
        shape["properties"]["providers"] for shape in load("finished")["oneOf"]
        if "providers" in shape["properties"]
    )
    result["INVENTORY_PROVIDERS"] = tuple(
        entry["properties"]["provider"]["const"] for entry in inventory["prefixItems"]
    )
    runner = json.loads(RUNNER.read_text(encoding="utf-8"))
    for name in ("session_queue_frames", "control_reserve_bytes"):
        result[name.upper()] = runner[name]
    return result


def wrap(line: str, width: int = 100) -> list[str]:
    """Break a long assignment after commas, continuation lines indented."""
    return textwrap.wrap(line, width, subsequent_indent="    ", break_long_words=False, break_on_hyphens=False)


def render_python(data: dict) -> str:
    """The Python module for `data`, deterministic and formatted."""
    lines = [
        '"""Generated from the protocol schemas and runner settings. Do not edit.',
        "",
        "Regenerate with `python scripts/gen_protocol_tables.py write`.",
        '"""',
        "",
    ]
    for name, items in data.items():
        if name == "DROPPABLE":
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
    lines.append("# (kind, tool_call status or None): the frames a queue may drop.")
    rules = ", ".join(f"({json.dumps(kind)}, {json.dumps(status) if status else None})" for kind, status in data["DROPPABLE"])
    lines.append(f"DROPPABLE = frozenset({{{rules}}})")
    return "\n".join(lines) + "\n"


RENDERERS = {"python": render_python}


class ArgumentParser(argparse.ArgumentParser):
    """Format help consistently with the other scripts."""

    def format_help(self) -> str:
        """Place the script summary above the usage line."""
        return f"{__doc__}\nUsage:{super().format_help().removeprefix('usage:')}"


def main(argv: list[str] | None = None) -> int:
    """Write or check the tables and return a CLI exit code."""
    parser = ArgumentParser(prog="gen_protocol_tables.py")
    commands = parser.add_subparsers(dest="command", required=True)
    write = commands.add_parser("write", help="regenerate the tables of every SDK")
    write.add_argument("--dry-run", action="store_true", help="print the files instead of writing them")
    commands.add_parser("check", help="fail when a generated table differs from the schemas")
    args = parser.parse_args(argv)
    data = tables()
    stale = []
    for sdk, target in TARGETS.items():
        text = RENDERERS[sdk](data)
        if args.command == "check":
            current = target.read_text(encoding="utf-8") if target.exists() else None
            if current != text:
                stale.append(target.relative_to(ROOT).as_posix())
        elif args.dry_run:
            print(f"# {target.relative_to(ROOT).as_posix()}\n{text}")
        else:
            target.write_text(text, encoding="utf-8", newline="\n")
    if stale:
        print(f"Stale generated tables: {', '.join(stale)}. Run gen_protocol_tables.py write.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
