"""Generate each SDK's wire tables from protocol/schema, or check them for drift.

The droppable session event kinds and every closed wire enumeration live in
the schemas. Each SDK carries a generated copy in its source, so packages
need no schema files and an SDK holds no provider logic of its own.
"""

import argparse
import json
import sys
import textwrap
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = ROOT / "protocol" / "schema"
TARGETS = {"python": ROOT / "sdks/python/src/agent_subprocess/_protocol_tables.py"}

# Table name, schema file and JSON pointer of an enum or const.
ENUMS = (
    ("ERROR_CODES", "common", "/$defs/error_code"),
    ("SDK_ERROR_CODES", "common", "/$defs/sdk_error_code"),
    ("ERROR_REASONS", "common", "/$defs/error_reason"),
    ("APPROVAL_MODES", "common", "/$defs/approval_mode"),
    ("SESSION_STATUSES", "common", "/$defs/session_status"),
    ("TITLE_SOURCES", "common", "/$defs/title_source"),
    ("SESSION_EVENT_KINDS", "session-event", "/properties/kind"),
    ("SESSION_STATES", "session-event", "/$defs/session/properties/state"),
    ("TOOL_CATEGORIES", "session-event", "/$defs/tool_call/properties/category"),
    ("TOOL_STATUSES", "session-event", "/$defs/tool_call/properties/status"),
    ("APPROVAL_KINDS", "session-event", "/$defs/approval_request/properties/kind"),
    ("DECISIONS", "session-event", "/$defs/approval_request/properties/decisions/items"),
    ("RESOLUTION_REASONS", "session-event", "/$defs/approval_resolved/properties/reason"),
    ("PLAN_STATUSES", "session-event", "/$defs/plan/properties/entries/items/properties/status"),
    ("NOTICE_REASONS", "session-event", "/$defs/notice/properties/reason"),
    ("SDK_NOTICE_REASONS", "common", "/$defs/sdk_notice_reason"),
    ("COMMAND_OUTCOMES", "session-event", "/$defs/command_result/properties/outcome"),
    ("TURN_OUTCOMES", "session-event", "/$defs/turn_finished/properties/outcome"),
)


def load(name: str) -> dict:
    """Parse one schema file by its stem."""
    return json.loads((SCHEMAS / f"{name}.schema.json").read_text(encoding="utf-8"))


def pointer(document: dict, path: str):
    """Resolve a JSON pointer without escapes."""
    node = document
    for part in path.strip("/").split("/"):
        node = node[part]
    return node


def values(node: dict) -> list[str]:
    """The allowed values of an enum or const node."""
    if "enum" in node:
        return list(node["enum"])
    if "const" in node:
        return [node["const"]]
    raise ValueError(f"neither enum nor const: {node}")


def tables() -> dict:
    """Every table, from the schema files."""
    cache = {}
    result = {}
    for name, schema, path in ENUMS:
        document = cache.setdefault(schema, load(schema))
        result[name] = values(pointer(document, path))
    result["DROPPABLE"] = [
        (rule["kind"], rule.get("status")) for rule in load("session-event")["x-droppable"]
    ]
    return result


def wrap(line: str, width: int = 100) -> list[str]:
    """Break a long assignment after commas, continuation lines indented."""
    return textwrap.wrap(line, width, subsequent_indent="    ", break_long_words=False, break_on_hyphens=False)


def render_python(data: dict) -> str:
    """The Python module for `data`, deterministic and formatted."""
    lines = [
        '"""Wire tables generated from protocol/schema. Do not edit.',
        "",
        "Regenerate with `python scripts/gen_protocol_tables.py write`.",
        '"""',
        "",
    ]
    for name, items in data.items():
        if name != "DROPPABLE":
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
