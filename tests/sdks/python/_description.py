"""Judges a frame by the neutral frame description alone, as any SDK reader must.

Test code and the reference for the rules in `protocol_writers/model.py`: plain
Python, no SDK check. It reads raw JSON, so it sees each number as it was written
and every member written twice.
"""

import json
import re
import unicodedata
from decimal import Decimal
from pathlib import PurePosixPath, PureWindowsPath

from _policy_cells import load_generator

load_generator()  # puts the writers on the import path

from protocol_writers.model import (FORBIDDEN, Check, EveryMember, Items, Payload,  # noqa: E402
                                    Positions, Table)

_BIDI = "\u061c\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2066\u2067\u2068\u2069"
MAX_PROMPT_BYTES = 1_048_576


def _bounded(text: str) -> str:
    """A number that compares like `text` against every bound, short enough for a Python without
    the C `_decimal`, whose `Decimal` goes through `int` and its limit of 4300 digits."""
    mantissa, _, exponent = text.lower().partition("e")
    whole, _, fraction = mantissa.partition(".")
    digits = whole + fraction
    kept = digits[:100] + ("1" if digits[100:].strip("0") else "")  # a dropped digit still counts
    return f"{kept}e{int(exponent or 0) - len(fraction) + len(digits) - len(kept)}"


class Token(Decimal):
    """A number written with a fraction or exponent, with its token."""

    def __new__(cls, text: str):
        number = super().__new__(cls, _bounded(text))
        number.token = text
        return number


class Frame:
    """One parsed frame and, by the object that wrote them, the members written twice."""

    def __init__(self, text: str):
        self.twice: dict[int, set] = {}
        self.value = json.loads(text, parse_float=Token, object_pairs_hook=self._object)

    def _object(self, pairs: list) -> dict:
        found = dict(pairs)
        if len(found) != len(pairs):
            names = [name for name, _ in pairs]
            self.twice[id(found)] = {name for name in found if names.count(name) > 1}
        return found


def is_number(value: object) -> bool:
    return type(value) in (int, float, Token)


def is_integer(value: object) -> bool:
    """A mathematical integer: 1.0 is one, true is none."""
    return is_number(value) and value == int(value)


def equal(first: object, second: object) -> bool:
    """JSON equality: 1 and 1.0 are equal, 1 and true are not."""
    if is_number(first) or is_number(second):
        return is_number(first) and is_number(second) and first == second
    if type(first) is not type(second):
        return False
    if isinstance(first, list):
        return len(first) == len(second) and all(map(equal, first, second))
    if isinstance(first, dict):
        return first.keys() == second.keys() and all(equal(first[key], second[key]) for key in first)
    return first == second


def _distinct(items: list) -> bool:
    return all(not equal(item, other) for index, item in enumerate(items) for other in items[:index])


def _rows(rows: list, member: str) -> bool:
    """At least one object, no two with an equal `member`."""
    return bool(rows) and _distinct([row[member] for row in rows])


def _text(value: object, least: int, most: int, pattern: str | None = None) -> bool:
    return (isinstance(value, str) and least <= len(value) <= most
            and (pattern is None or re.fullmatch(pattern, value) is not None))


def _content(value: object, limit: int) -> bool:
    return isinstance(value, str) and len(value) <= limit and len(value.encode("utf-8", "surrogatepass")) <= limit


def _array(value: object, each: Check | None, least: int, most: int | None, unique: bool) -> bool:
    return (isinstance(value, list) and least <= len(value) and (most is None or len(value) <= most)
            and (each is None or all(passes(each, item) for item in value))
            and (not unique or _distinct(value)))


def is_absolute(value: str) -> bool:
    """A reader asks its host system; the shared frames hold paths of any, so here either form counts."""
    return PurePosixPath(value).is_absolute() or PureWindowsPath(value).is_absolute()


def _absolute(value: str, banned) -> bool:
    return is_absolute(value) and not any(map(banned, value))


CHECKS = {
    "anything": lambda value: True,
    "is_str": lambda value: isinstance(value, str),
    "is_nonempty_str": lambda value: isinstance(value, str) and value != "",
    "is_optional_str": lambda value: value is None or isinstance(value, str),
    "is_bool": lambda value: isinstance(value, bool),
    "is_true": lambda value: value is True,
    "is_object": lambda value: isinstance(value, dict),
    "is_optional_object": lambda value: value is None or isinstance(value, dict),
    "is_list": lambda value: isinstance(value, list),
    "is_protocol_token": lambda value: type(value) is int,
    "is_scalar": lambda value: isinstance(value, (str, bool)) or is_number(value),
    "forbidden": lambda value: False,
    "one_of": lambda value, *choices: isinstance(value, str) and value in choices,
    "equals": lambda value, constant: equal(value, list(constant)),
    "matches": lambda value, pattern: isinstance(value, str) and re.fullmatch(pattern, value) is not None,
    "lacking": lambda value, check, pattern: passes(check, value) and re.search(pattern, value) is None,
    "excluding": lambda value, check, names: passes(check, value) and value not in names,
    "both": lambda value, first, then: passes(first, value) and passes(then, value),
    "optional": lambda value, check: value is None or passes(check, value),
    "whole": lambda value, least, most: is_integer(value) and least <= value <= (2**64 - 1 if most is None else most),
    "uint": lambda value, least, most: type(value) is int and least <= value <= most,
    "number": lambda value, least, most: is_number(value) and least <= value <= most,
    "text": _text,
    "content": _content,
    "array": _array,
    "display_path": lambda value: isinstance(value, str) and _absolute(
        value, lambda char: unicodedata.category(char) == "Cc" or char in _BIDI),
    "executable_path": lambda value: _absolute(value, lambda char: ord(char) < 32 or ord(char) == 127),
    "prompt_text": lambda value: _content(value, MAX_PROMPT_BYTES) and value != "" and "\x00" not in value,
    "text_map": lambda value: isinstance(value, dict) and all(isinstance(item, str) for item in value.values()),
}


def passes(check: Check, value: object) -> bool:
    return CHECKS[check.kind](value, *check.args)


class Description:
    """The tables of `describe()`, by which one table may name another."""

    def __init__(self, tables: dict):
        self.tables = tables
        self.twice: dict[int, set] = {}  # of the frame being read

    def resolve(self, shape: object) -> object:
        return self.tables[shape] if isinstance(shape, str) else shape

    def table(self, table: object, value: object) -> bool:
        """Whether `value` is an object that the table admits."""
        table = self.resolve(table)
        if not isinstance(value, dict):
            return False
        known = {**table.head, **table.members}
        twice = self.twice.get(id(value), ())
        if "type" in twice or any(name in twice and (field.unique or isinstance(field.inner, Payload))
                                  for name, field in known.items()):
            return False
        if table.closed and value.keys() - known.keys():
            return False
        for name, field in known.items():
            if name not in value:
                if field.required:
                    return False
            elif not self.field(field, value[name]):
                return False
        seen = self.known(table, value)
        return all(self.holds(rule, seen) for rule in table.rules)

    def field(self, field, value: object) -> bool:
        if field == FORBIDDEN or not passes(field.check, value):
            return False
        return value is None or self.inner(field.inner, value)

    def inner(self, inner: object, value: object) -> bool:
        match self.resolve(inner):
            case Table() as table:
                return self.table(table, value)
            case Items(each=Positions() as each):
                return all(self.inner(each, item) for item in value)
            case Items(each=each) if each is not None:
                return all(self.table(each, item) for item in value)
            case Positions(fields=fields):
                return (isinstance(value, list) and len(value) == len(fields)
                        and all(map(self.field, fields, value)))
            case EveryMember(field=field):
                return all(self.field(field, item) for item in value.values())
            case Payload() as payload:
                return (len(compact(value).encode("utf-8", "surrogatepass")) <= payload.limit
                        and self.once(value) and (not payload.plain or _whole_numbers(value))
                        and (payload.shape is None or self.table(payload.shape, value)))
        return True

    def once(self, value: object) -> bool:
        """Whether no object in `value` writes a member twice."""
        items = value.values() if isinstance(value, dict) else value if isinstance(value, list) else ()
        return id(value) not in self.twice and all(map(self.once, items))

    def known(self, shape: object, value: object) -> object:
        """`value` without the members an open table does not know, which rules never see."""
        match self.resolve(shape):
            case Table() as table if isinstance(value, dict):
                members = {**table.head, **table.members}
                return {name: self.known(members[name].inner, item) if name in members else item
                        for name, item in value.items() if name in members or table.closed}
            case Items(each=each) if each is not None and isinstance(value, list):
                return [self.known(each, item) for item in value]
            case EveryMember(field=field) if isinstance(value, dict):
                return {name: self.known(field.inner, item) for name, item in value.items()}
        return value

    def holds(self, rule, value: object) -> bool:
        """Whether a rule holds, with the applicability of JSON Schema."""
        args = rule.args
        match rule.kind:
            case "all":
                return all(self.holds(part, value) for part in args)
            case "any":
                return any(self.holds(part, value) for part in args)
            case "one":
                return sum(self.holds(part, value) for part in args) == 1
            case "not":
                return not self.holds(args[0], value)
            case "if":
                return self.holds(args[1] if self.holds(args[0], value) else args[2], value)
            case "never":
                return False
            case "requires":
                return not isinstance(value, dict) or all(name in value for name in args)
            case "member":
                return not isinstance(value, dict) or args[0] not in value or self.holds(args[1], value[args[0]])
            case "is":
                return _is_type(value, args[0])
            case "in":
                return any(equal(value, choice) for choice in args)
            case "items":
                return not isinstance(value, list) or all(self.holds(args[0], item) for item in value)
            case "contains":
                return not isinstance(value, list) or any(self.holds(args[0], item) for item in value)
            case "prefix":
                return not isinstance(value, list) or all(map(self.holds, args, value))
            case "min_items":
                return not isinstance(value, list) or len(value) >= args[0]
            case "distinct":
                return not isinstance(value, list) or _distinct(value)
            case "max_items":
                return not isinstance(value, list) or len(value) <= args[0]
            case "min_length":
                return not isinstance(value, str) or len(value) >= args[0]
            case "max_members":
                return not isinstance(value, dict) or len(value) <= args[0]
            case "names":
                return not isinstance(value, dict) or all(self.holds(args[0], name) for name in value)
            case "rows":
                return not isinstance(value, list) or _rows(value, args[0])
            case "distinct_at":
                return _distinct([item[args[1]] for item in value[args[0]]])
            case "indexes":
                return all(number < len(value[args[2]]) for item in value[args[0]] for number in item[args[1]])
            case "picked_rows":
                return all(_rows([value[args[2]][number] for number in item[args[1]]], args[3])
                           for item in value[args[0]])
            case "matches":
                return self.field(args[0], value)
        raise ValueError(f"no reader rule for {rule.kind}")


def _is_type(value: object, kind: str) -> bool:
    if kind == "integer":
        return is_integer(value)
    if kind == "number":
        return is_number(value)
    return type(value) is {"array": list, "boolean": bool, "null": type(None), "object": dict, "string": str}[kind]


def compact(value: object) -> str:
    """The JSON a payload's bytes are counted on."""
    if isinstance(value, dict):
        return "{" + ",".join(f"{compact(name)}:{compact(item)}" for name, item in value.items()) + "}"
    if isinstance(value, list):
        return "[" + ",".join(map(compact, value)) + "]"
    if type(value) is Token:
        return "0" if value == 0 else value.token
    return json.dumps(value, ensure_ascii=False)


def _whole_numbers(value: object) -> bool:
    if isinstance(value, dict):
        return all(map(_whole_numbers, value.values()))
    if isinstance(value, list):
        return all(map(_whole_numbers, value))
    return not is_number(value) or type(value) is int
