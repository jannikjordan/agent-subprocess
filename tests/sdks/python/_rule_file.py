"""The layout of recording.json and the way back to one answer per case.

`outcomes` holds each distinct answer once, `statuses` each distinct
feature status row (the FeatureStatus fields in order), and `blocks` each
distinct group of cases, named after its first user. A recording again keeps
the number of every entry that stays and gives a new one the first free number,
so only what changed shows in a diff. A system's section names its groups:

- run, open_session: "provider/base" -> block of
  {"base": outcome, "single": {setting: [outcome per value]},
   "pairs": {"first+second": [[outcome per column] per row]}}
- status: "provider/inventory" -> {query group: block of {query: outcome}}
- facts, accepted, policy, older_core, replay, usage, operations: case -> block of {question: outcome}

Rows, columns and values count along the lists in cases.json. An outcome is
["raise", class, fields..., starts], ["result", status, five error fields,
events, starts], ["session", events, starts], a list of status numbers, or
per entry point where they differ.
"""

import json
import re
from itertools import count
from pathlib import Path

from _repository import REPOSITORY
from _rule_selection import SKIPPED
from _rule_status import STATUS_FIELDS
from _rule_values import RECORDING

_SYSTEMS = {"darwin", "linux", "win32"}
_REQUESTS = ("run", "open_session")
# Sections of {case: {question: answer}}.
_GROUPED = ("facts", "accepted", "policy", "older_core", "replay", "usage", "operations")


def _line(item) -> str:
    return json.dumps(item, separators=(",", ":"), ensure_ascii=True)


def load(complete: bool = True) -> dict:
    """The stored recording. A `complete` one holds all three systems, which only
    `record` does without: it is what adds a section."""
    if not RECORDING.is_file():
        data = {"outcomes": [], "statuses": [], "blocks": {}, "systems": {}}
    else:
        data = json.loads(RECORDING.read_text("utf-8"))
    _refuse_unasked(data)
    if complete and set(data["systems"]) != _SYSTEMS:
        raise RuntimeError(f"{RECORDING.name} holds {sorted(data['systems'])}, not {sorted(_SYSTEMS)}.")
    return data


def _refuse_unasked(data: dict) -> None:
    """A case that was not asked is no answer of any system."""
    if SKIPPED in data["outcomes"]:
        raise RuntimeError(f"A recording must not hold {SKIPPED!r}: every case is asked when recording.")


def _is_statuses(answer) -> bool:
    return type(answer) is list and bool(answer) and type(answer[0]) is int


def _map_request(section: dict, answer) -> dict:
    return {
        "base": answer(section["base"]),
        "single": {name: [answer(item) for item in items] for name, items in section["single"].items()},
        "pairs": {name: [[answer(item) for item in row] for row in rows] for name, rows in section["pairs"].items()},
    }


def inline(sections: dict, outcomes: list, statuses: list, blocks: dict | None = None) -> dict:
    """Sections with every number and block name replaced by what it stands for."""
    def answer(number):
        found = outcomes[number]
        return [statuses[item] for item in found] if _is_statuses(found) else found

    def block(node):
        return node if blocks is None else blocks[node]

    result = {name: {key: _map_request(block(node), answer) for key, node in sections.get(name, {}).items()}
              for name in _REQUESTS}
    result["status"] = {
        inventory: {group: {query: answer(item) for query, item in block(node).items()}
                    for group, node in groups.items()}
        for inventory, groups in sections.get("status", {}).items()
    }
    for name in _GROUPED:
        result[name] = {case: {question: answer(item) for question, item in block(node).items()}
                        for case, node in sections.get(name, {}).items()}
    return result


def _numbered(found: list, previous: list) -> tuple[list, dict]:
    """The table of the distinct items in `found`, and the number of each by its
    line. Items of `previous` keep their numbers; free numbers hold null."""
    wanted = {_line(item): item for item in found}
    numbers = {}
    for number, item in enumerate(previous):
        key = _line(item)
        if item is not None and key in wanted:
            numbers.setdefault(key, number)
    taken = set(numbers.values())
    free = (number for number in count() if number not in taken)
    for key in wanted:
        if key not in numbers:
            numbers[key] = next(free)
    table = [None] * (max(numbers.values(), default=-1) + 1)
    for key, number in numbers.items():
        table[number] = wanted[key]
    return table, numbers


def _is_rows(answer) -> bool:
    """A list of status rows: ten fields each, the second one the boolean "available"."""
    return (type(answer) is list and bool(answer) and type(answer[0]) is list
            and len(answer[0]) == len(STATUS_FIELDS) and type(answer[0][1]) is bool)


def _groups(sections: dict):
    """(section, key, group or None, block of inline answers) of one system."""
    for name in (*_REQUESTS, *_GROUPED):
        for key, node in sections[name].items():
            yield name, key, None, node
    for inventory, groups in sections["status"].items():
        for group, node in groups.items():
            yield "status", inventory, group, node


def _answers(section: str, node: dict):
    if section not in _REQUESTS:
        yield from node.values()
        return
    yield node["base"]
    for items in node["single"].values():
        yield from items
    for rows in node["pairs"].values():
        for row in rows:
            yield from row


def pack(systems: dict, previous: dict) -> dict:
    """The stored form of inline sections per system, after the stored `previous`."""
    groups = [(system, *group) for system, sections in sorted(systems.items()) for group in _groups(sections)]
    answers = [answer for _, section, _, _, node in groups for answer in _answers(section, node)]
    statuses, rows = _numbered([row for answer in answers if _is_rows(answer) for row in answer],
                               previous["statuses"])

    def stored(answer):
        return [rows[_line(row)] for row in answer] if _is_rows(answer) else answer

    outcomes, numbers = _numbered([stored(answer) for answer in answers], previous["outcomes"])

    def number(answer):
        return numbers[_line(stored(answer))]

    blocks, names, packed = {}, {}, {}
    for system, section, key, group, node in groups:
        if section in _REQUESTS:
            block = _map_request(node, number)
        else:
            block = {question: number(answer) for question, answer in node.items()}
        name = names.setdefault(_line(block), " ".join(filter(None, (system, section, key, group))))
        blocks[name] = block
        target = packed.setdefault(system, {}).setdefault(section, {})
        if group is None:
            target[key] = name
        else:
            target.setdefault(key, {})[group] = name
    return {"outcomes": outcomes, "statuses": statuses, "blocks": blocks, "systems": packed}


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
    def spread(item, depth: int) -> str:
        """An object with its members on own lines, `depth` objects deep."""
        if not depth or type(item) is not dict or not item:
            return _line(item)
        return "{\n" + ",\n".join(f"{_line(key)}:{spread(value, depth - 1)}" for key, value in item.items()) + "\n}"

    _refuse_unasked(data)
    parts = [f'"{name}":[\n' + ",\n".join(map(_line, data[name])) + "\n]" for name in ("outcomes", "statuses")]
    # One line per setting or pair of a request block, per query or question of the others.
    blocks = ",\n".join(f"{_line(name)}:{spread(block, 2 if 'single' in block else 1)}"
                        for name, block in data["blocks"].items())
    parts.append(f'"blocks":{{\n{blocks}\n}}')
    # system, section, case or inventory, query group
    parts.append(f'"systems":{spread(data["systems"], 4)}')
    text = "{\n" + ",\n".join(parts) + "\n}\n"
    # The file is public: no folder of the recording machine may reach it.
    # Nor may the version of the core under test, which changes with every release.
    manifest = (REPOSITORY / "src" / "core" / "crates" / "core" / "Cargo.toml").read_text("utf-8")
    if (version := re.search(r'^version = "([^"]+)"', manifest, re.MULTILINE)[1]) in text:
        raise SystemExit(f"The recording names the core version {version}, which has to be masked.")
    for folder in (str(Path.home()), str(REPOSITORY)):
        if json.dumps(folder)[1:-1] in text:
            raise SystemExit("The recording names a folder of this machine, which has to be replaced first.")
    RECORDING.write_text(text, "utf-8", newline="\n")
