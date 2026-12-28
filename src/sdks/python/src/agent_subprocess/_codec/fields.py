"""How one frame member is checked and decoded: the field types and the
checks the generated frame tables are written in."""

from __future__ import annotations

import re
import unicodedata
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path
from typing import Any, Literal

from .. import _protocol_tables as tables
from .._models import MAX_PROMPT_BYTES

# Counts on the wire (sequence, usage, window minutes) are unsigned 64-bit.
MAX_COUNT = tables.MAX_COUNT
_BIDI = "\u061c\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2066\u2067\u2068\u2069"

Check = Callable[[object], bool]


@dataclass(frozen=True, slots=True)
class ByMember:
    """Top-level field whose shape depends on another frame member."""

    name: str
    fields: Mapping[str, "Field"]


@dataclass(frozen=True, slots=True)
class ExactPayload:
    """A strict nested JSON field with an inclusive compact byte limit."""

    byte_limit: int


@dataclass(frozen=True, slots=True)
class PlainPayload(ExactPayload):
    """A strict field that holds text, booleans, null and whole numbers only.

    It decodes to plain values. Large ones are much faster to read this way,
    since no compact copy of exact numbers is built token by token.
    """


# A field can hold a shaped object, an array of shaped objects or scalars,
# strict JSON, or arbitrary JSON (True).
Inner = (
    Mapping[str, "Field"] | tuple[Mapping[str, "Field"] | None] | ByMember | ExactPayload
    | Literal[True]
)


@dataclass(frozen=True, slots=True)
class Field:
    """One known frame member: how to check it and which parts to decode.

    The same table drives decoding (`inner` names the known members of an
    object or of each array item) and validation (`check`, `required`).
    """

    check: Check
    required: bool = True
    inner: Inner | None = None
    content_limit: int | None = None
    counts_as_content: bool = False
    unique: bool = False
    unsigned: bool = False
    strict_descendants_only: bool = False


def _is_str(value: object) -> bool:
    return isinstance(value, str)


def _is_nonempty_str(value: object) -> bool:
    return isinstance(value, str) and value != ""


def _is_optional_str(value: object) -> bool:
    return value is None or isinstance(value, str)


def _is_bool(value: object) -> bool:
    return isinstance(value, bool)


def _is_object(value: object) -> bool:
    return isinstance(value, dict)


def _is_optional_object(value: object) -> bool:
    return value is None or isinstance(value, dict)


def _is_list(value: object) -> bool:
    return isinstance(value, list)


def _is_protocol_token(value: object) -> bool:
    return type(value) is int  # the integer token, not 1.0 or 1e0


def _one_of(*choices: str) -> Check:
    return lambda value: isinstance(value, str) and value in choices


def _matches(pattern: re.Pattern[str]) -> Check:
    return lambda value: isinstance(value, str) and bool(pattern.fullmatch(value))


def _decimal_within(minimum: int, maximum: int) -> Check:
    """Bounds as Decimals: a Python without the C `_decimal` compares a Decimal with an int
    through `int`, which refuses a number of over 4300 digits."""
    least, most = Decimal(minimum), Decimal(maximum)
    return lambda value: least <= value <= most


def _whole(minimum: int, maximum: int = MAX_COUNT) -> Check:
    """A mathematical integer between the given bounds, as JSON Schema
    counts them: 1.0 is one. The test is exact and runs before any conversion."""
    within = _decimal_within(minimum, maximum)

    def check(value: object) -> bool:
        if type(value) is int:
            return minimum <= value <= maximum
        if type(value) is Decimal:
            return within(value) and value == value.to_integral_value()
        return False

    return check


def _excluding(check: Check, names: tuple[str, ...]) -> Check:
    return lambda value: check(value) and value not in names


def _lacking(check: Check, pattern: re.Pattern[str]) -> Check:
    return lambda value: check(value) and pattern.search(value) is None


def _both(first: Check, then: Check) -> Check:
    return lambda value: first(value) and then(value)


def _display_path(value: object) -> bool:
    return isinstance(value, str) and Path(value).is_absolute() and all(
        unicodedata.category(char) != "Cc" and char not in _BIDI for char in value
    )


def _executable_path(value: str) -> bool:
    return not any(ord(char) < 32 or ord(char) == 127 for char in value) and Path(value).is_absolute()


def _prompt_text(value: object) -> bool:
    if not isinstance(value, str) or not 0 < len(value) <= MAX_PROMPT_BYTES or "\x00" in value:
        return False
    try:
        return len(value.encode("utf-8")) <= MAX_PROMPT_BYTES
    except UnicodeEncodeError:
        return False


def _text_map(value: object) -> bool:
    return isinstance(value, dict) and all(_is_str(key) and _is_str(item) for key, item in value.items())


def _number(minimum: int, maximum: int) -> Check:
    within = _decimal_within(minimum, maximum)
    return lambda value: (minimum <= value <= maximum if type(value) is int
                          else type(value) is Decimal and within(value))


class _EveryMember(dict):
    """Fields of an object with free member names, which all share `field`."""

    def __init__(self, field: Field):
        super().__init__()
        self._field = field

    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return self._field


_FORBIDDEN = Field(lambda value: False, required=False)  # the schema's `not`


def _anything(value: object) -> bool:
    return True


def _is_true(value: object) -> bool:
    return value is True


def _equals(constant: list) -> Check:
    return lambda value: value == constant


def _optional(check: Check) -> Check:
    return lambda value: value is None or check(value)


def _uint(minimum: int, maximum: int) -> Check:
    """An integer written as one: neither 1.0 nor 1e0."""
    return lambda value: type(value) is int and minimum <= value <= maximum


def _text(least: int, most: int, pattern: str | None = None) -> Check:
    matches = None if pattern is None else re.compile(pattern)
    return lambda value: (isinstance(value, str) and least <= len(value) <= most
                          and (matches is None or matches.fullmatch(value) is not None))


def _content(limit: int) -> Check:
    """Text of at most `limit` characters and UTF-8 bytes."""
    return lambda value: isinstance(value, str) and len(value) <= limit and len(value.encode("utf-8")) <= limit


def _array(each: Check | None = None, *, least: int = 0, most: int | None = None, unique: bool = False) -> Check:
    """A list within its length, whose items all pass `each`, and are distinct where `unique`."""
    return lambda value: (isinstance(value, list) and least <= len(value) and (most is None or len(value) <= most)
                          and (each is None or all(map(each, value)))
                          and (not unique or len(set(value)) == len(value)))


# The rules across the members of an object, with the applicability of JSON Schema.


def _all(*rules: Check) -> Check:
    return lambda value: all(rule(value) for rule in rules)


def _any(*rules: Check) -> Check:
    return lambda value: any(rule(value) for rule in rules)


def _one(*rules: Check) -> Check:
    return lambda value: sum(rule(value) for rule in rules) == 1


def _not(rule: Check) -> Check:
    return lambda value: not rule(value)


def _if(condition: Check, then: Check, otherwise: Check) -> Check:
    return lambda value: (then if condition(value) else otherwise)(value)


def _member(name: str, rule: Check) -> Check:
    """Holds where the member is absent."""
    return lambda value: not isinstance(value, dict) or name not in value or rule(value[name])


def _same_json(first: object, second: object) -> bool:
    """JSON equality: 1 equals 1.0, but not true, at any depth."""
    if isinstance(first, bool) or isinstance(second, bool):
        return first is second
    if isinstance(first, list):
        return isinstance(second, list) and len(first) == len(second) and all(map(_same_json, first, second))
    if isinstance(first, dict):
        return (isinstance(second, dict) and first.keys() == second.keys()
                and all(_same_json(item, second[name]) for name, item in first.items()))
    return first == second


def _in(*choices: object) -> Check:
    return lambda value: any(_same_json(value, choice) for choice in choices)


def _is_number(value: object) -> bool:
    return type(value) in (int, float, Decimal)


def _is_integer(value: object) -> bool:
    """A mathematical integer: 1.0 is one."""
    if type(value) is Decimal:
        return value.is_finite() and value == value.to_integral_value()
    return type(value) is int or type(value) is float and value.is_integer()


def _is(kind: str) -> Check:
    if kind == "number":
        return _is_number
    if kind == "integer":
        return _is_integer
    expected = {"array": list, "boolean": bool, "null": type(None), "object": dict, "string": str}[kind]
    return lambda value: type(value) is expected


def _record(members: Mapping[str, Check], *rules: Check) -> Check:
    """An object of exactly `members`, which all pass, and on which every rule holds."""
    return lambda value: (isinstance(value, dict) and value.keys() == members.keys()
                          and all(check(value[name]) for name, check in members.items())
                          and all(rule(value) for rule in rules))


def _positions(*checks: Check) -> Check:
    """An array of exactly these members, one check per position."""
    return lambda value: (isinstance(value, list) and len(value) == len(checks)
                          and all(check(item) for check, item in zip(checks, value)))


def _distinct_at(source: str, position: int) -> Check:
    """No two items of `value[source]` hold an equal array at `position`."""
    return lambda value: len({tuple(item[position]) for item in value[source]}) == len(value[source])


def _indexes(source: str, position: int, target: str) -> Check:
    """Each number at `position` of the items of `value[source]` names an item of `value[target]`."""
    return lambda value: all(number < len(value[target]) for item in value[source] for number in item[position])


class _ClosedMembers(dict[str, Field]):
    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return super().get(key, _FORBIDDEN)
