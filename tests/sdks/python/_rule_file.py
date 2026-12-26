"""The layout of recording.json and the way back to one answer per case.

`outcomes` holds each distinct answer once, `statuses` each distinct
feature status row (the FeatureStatus fields in order), and `blocks` each
distinct group of cases. A system's section names its groups by number:

- run, open_session: "provider/base" -> block of
  {"base": outcome, "single": {setting: [outcome per value]},
   "pairs": {"first+second": [[outcome per column] per row]}}
- status: "provider/inventory" -> {query group: block of {query: outcome}}
- facts, accepted, policy, older_core: case -> block of {question: outcome}

Rows, columns and values count along the lists in cases.json. An outcome is
["raise", class, fields..., starts], ["result", status, five error fields,
events, starts], ["session", events, starts], a list of status numbers, or
per entry point where they differ.
"""

import json

from _rule_answers import STATUS_FIELDS, Answers
from _rule_values import RECORDING

_REQUESTS = ("run", "open_session")
# Sections of {case: {question: answer}}.
_GROUPED = ("facts", "accepted", "policy", "older_core")


def load() -> dict:
    """The stored recording, empty before the first one."""
    if not RECORDING.is_file():
        return {"outcomes": [], "statuses": [], "blocks": [], "systems": {}}
    return json.loads(RECORDING.read_text("utf-8"))


def _is_statuses(answer) -> bool:
    return type(answer) is list and bool(answer) and type(answer[0]) is int


def _map_request(section: dict, answer) -> dict:
    return {
        "base": answer(section["base"]),
        "single": {name: [answer(item) for item in items] for name, items in section["single"].items()},
        "pairs": {name: [[answer(item) for item in row] for row in rows] for name, rows in section["pairs"].items()},
    }


def inline(sections: dict, outcomes: list, statuses: list, blocks: list | None = None) -> dict:
    """Sections with every number replaced by what it names."""
    def answer(number):
        found = outcomes[number]
        return [statuses[item] for item in found] if _is_statuses(found) else found

    def block(node):
        return node if blocks is None else blocks[node]

    result = {name: {key: _map_request(block(node), answer) for key, node in sections[name].items()}
              for name in _REQUESTS}
    result["status"] = {
        inventory: {group: {query: answer(item) for query, item in block(node).items()}
                    for group, node in groups.items()}
        for inventory, groups in sections["status"].items()
    }
    for name in _GROUPED:
        result[name] = {case: {question: answer(item) for question, item in block(node).items()}
                        for case, node in sections[name].items()}
    return result


def pack(systems: dict) -> dict:
    """The stored form of inline sections per system."""
    outcomes, statuses, blocks = Answers(), Answers(), Answers()

    def answer(found):
        # A status row: ten fields, the second one the boolean "available".
        if (type(found) is list and found and type(found[0]) is list and len(found[0]) == len(STATUS_FIELDS)
                and type(found[0][1]) is bool):
            found = [statuses.number(row) for row in found]
        return outcomes.number(found)

    packed = {}
    for system, sections in sorted(systems.items()):
        packed[system] = {
            name: {key: blocks.number(_map_request(node, answer)) for key, node in sections[name].items()}
            for name in _REQUESTS
        }
        packed[system]["status"] = {
            inventory: {group: blocks.number({query: answer(item) for query, item in queries.items()})
                        for group, queries in groups.items()}
            for inventory, groups in sections["status"].items()
        }
        for name in _GROUPED:
            packed[system][name] = {
                case: blocks.number({question: answer(item) for question, item in questions.items()})
                for case, questions in sections[name].items()
            }
    return {"outcomes": outcomes.items, "statuses": statuses.items, "blocks": blocks.items, "systems": packed}


def cases(sections: dict) -> dict:
    """{case name: answer} of one system's inline sections."""
    result = {}
    for operation in _REQUESTS:
        for base, section in sections[operation].items():
            prefix = f"{operation} {base}"
            result[f"{prefix} base"] = section["base"]
            for name, answers in section["single"].items():
                result.update({f"{prefix} {name}={index}": item for index, item in enumerate(answers)})
            for name, rows in section["pairs"].items():
                result.update({f"{prefix} {name}={row},{column}": item
                               for row, items in enumerate(rows) for column, item in enumerate(items)})
    for inventory, groups in sections["status"].items():
        for group, queries in groups.items():
            result.update({f"status {inventory} {group} {query}": item for query, item in queries.items()})
    for name in _GROUPED:
        for case, questions in sections[name].items():
            result.update({f"{name} {case} {question}": item for question, item in questions.items()})
    return result


def write(data: dict) -> None:
    """One line per table entry and per group of cases, so a diff names what changed."""
    def line(item):
        return json.dumps(item, separators=(",", ":"), ensure_ascii=True)

    def spread(item, depth: int) -> str:
        """An object with its members on own lines, `depth` objects deep."""
        if not depth or type(item) is not dict or not item:
            return line(item)
        return "{\n" + ",\n".join(f"{line(key)}:{spread(value, depth - 1)}" for key, value in item.items()) + "\n}"

    parts = [f'"{name}":[\n' + ",\n".join(map(line, data[name])) + "\n]" for name in ("outcomes", "statuses")]
    # One line per setting or pair of a request block, per query or question of the others.
    blocks = ",\n".join(spread(block, 2 if "single" in block else 1) for block in data["blocks"])
    parts.append(f'"blocks":[\n{blocks}\n]')
    # system, section, case or inventory, query group
    parts.append(f'"systems":{spread(data["systems"], 4)}')
    RECORDING.write_text("{\n" + ",\n".join(parts) + "\n}\n", "utf-8", newline="\n")
