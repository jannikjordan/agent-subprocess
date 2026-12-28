"""JSON syntax and exact numbers for the wire codec.

A frame's known members are decoded into Python values. Every other member
is checked for JSON syntax only, in the same single pass and without building
it, so an unknown field with deep nesting or an out-of-range number cannot
fail a frame. This matches the Rust codec (`src/core/crates/core/src/wire/members.rs`).
"""

from __future__ import annotations

import decimal
import json
import re
from decimal import Decimal
from typing import Any

from .._protocol_tables import (MAX_EXACT_JSON_CONTAINERS, MAX_EXACT_JSON_DIGITS, MAX_EXACT_JSON_EXPONENT,
                                MAX_EXACT_JSON_LEAST_MAGNITUDE, MAX_EXACT_JSON_MOST_MAGNITUDE,
                                MAX_EXACT_JSON_NUMBER_BYTES, MAX_EXACT_JSON_VALUES)

_MAX_NUMBER_BYTES = MAX_EXACT_JSON_NUMBER_BYTES
_MIN_INTEGER = -(2**63)
_MAX_INTEGER = 2**63 - 1
# A strict nested value: its open containers and its values, names not counted.
_MAX_EXACT_CONTAINERS = MAX_EXACT_JSON_CONTAINERS
_MAX_EXACT_VALUES = MAX_EXACT_JSON_VALUES


class _Syntax(Exception):
    """Internal: the text is not the JSON the frame needs."""


_STRING = r'"(?:[^"\\\x00-\x1f]++|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*+"'
_NUMBER = r"-?(?:0|[1-9][0-9]*+)(?:\.[0-9]++)?(?:[eE][+-]?[0-9]++)?"
# Runs of array brackets are one token, so a deeply nested extension costs
# one match per run instead of one per level.
_TOKEN = re.compile(
    rf"[ \t\n\r]*(?:({_STRING})|({_NUMBER}|true|false|null)"
    r"|(\[(?:[ \t\n\r]*\[)*+)|(\](?:[ \t\n\r]*\])*+)|([{},:]))"
)
_WHITESPACE = re.compile(r"[ \t\n\r]*")
_EXACT_NUMBER = re.compile(_NUMBER)


def _skip_space(text: str, pos: int) -> int:
    return _WHITESPACE.match(text, pos).end()  # type: ignore[union-attr]


class _JsonBuilder:
    """Build opaque JSON without consuming Python call stack per container."""

    def __init__(self) -> None:
        self.value: Any = None
        self.containers: list[dict | list] = []
        self.key = ""

    def append(self, value: Any) -> None:
        if not self.containers:
            self.value = value
        elif isinstance(parent := self.containers[-1], list):
            parent.append(value)
        else:
            parent[self.key] = value

    def push(self, container: dict | list) -> None:
        self.append(container)
        self.containers.append(container)

    def read_key(self, text: str, start: int, end: int) -> None:
        self.key, _ = _scalar_value(text, start)

    def read_scalar(self, text: str, start: int, end: int, is_string: bool) -> None:
        value, _ = _scalar_value(text, start)
        self.append(value)

    def push_arrays(self, count: int) -> None:
        for _ in range(count):
            self.push([])

    def close(self, delimiter: bytes, count: int = 1) -> None:
        del self.containers[-count:]


def _reject_constant(name: str) -> None:
    raise ValueError(f"{name} is not JSON")


# Checks syntax at C speed and keeps no number, so no range can fail a skipped member.
_SYNTAX_DECODER = json.JSONDecoder(parse_constant=_reject_constant, parse_int=len, parse_float=len)
# The C decoder builds what it reads, so a longer text is scanned token by token.
_MAX_FAST_SKIP = 1024 * 1024


def _skip_value(text: str, pos: int, builder: _JsonBuilder | None = None) -> int:
    """Scan a JSON value, optionally retaining each of its parsed tokens."""
    if builder is None and len(text) <= _MAX_FAST_SKIP:
        try:
            return _SYNTAX_DECODER.raw_decode(text, pos)[1]
        except RecursionError:
            pass  # the scan below takes any depth
    stack = bytearray()  # the open containers, one byte each: "[" or "{"
    state = "value"
    while True:
        match = _TOKEN.match(text, pos)
        if match is None:
            raise _Syntax
        pos = match.end()
        kind = match.lastindex  # string, scalar, "[" run, "]" run, other
        punct = text[match.start(5)] if kind == 5 else ""
        opening = state in ("value", "array_start")
        if state == "colon":
            if punct != ":":
                raise _Syntax
            state = "value"
        elif state in ("key", "object_start") and kind == 1:
            if builder is not None:
                builder.read_key(text, match.start(1), match.end(1))
            state = "colon"
        elif state == "after" and punct == ",":
            state = "key" if stack.endswith(b"{") else "value"
        elif opening and kind == 3:
            count = text.count("[", match.start(3), match.end(3))
            if builder is not None:
                builder.push_arrays(count)
            stack += b"[" * count
            state = "array_start"
        elif opening and punct == "{":
            stack += b"{"
            if builder is not None:
                builder.push({})
            state = "object_start"
        elif opening and kind in (1, 2):
            if builder is not None:
                builder.read_scalar(text, match.start(kind), match.end(kind), kind == 1)
            if not stack:
                return pos
            state = "after"
        elif kind == 4 and state in ("array_start", "after"):
            count = text.count("]", match.start(4), match.end(4))
            if not stack.endswith(b"[" * count):
                raise _Syntax
            del stack[-count:]
            if builder is not None:
                builder.close(b"]", count)
            if not stack:
                return pos
            state = "after"
        elif (
            punct == "}" and state in ("object_start", "after") and stack.endswith(b"{")
        ):
            stack.pop()
            if builder is not None:
                builder.close(b"}")
            if not stack:
                return pos
            state = "after"
        else:
            raise _Syntax


# Parsing never signals, so the caller's traps cannot raise from here.
_QUIET = decimal.Context(traps=[])
# Shared codec bounds, independent of the decimal backend and build limits.
_MAX_DECIMAL_ADJUSTED = 999_999_999_999_999_999
_MIN_DECIMAL_EXPONENT = -1_999_999_999_999_999_997


def _long_decimal(token: str) -> Decimal:
    """The number of a JSON token that a Python without the C `_decimal` cannot read as text:
    that one goes through `int`, which refuses more than 4300 digits. Digits given one by one
    do not. An exponent past every bound is clamped, so that the range check refuses it."""
    mantissa, _, exponent = token.lower().partition("e")
    whole, _, fraction = mantissa.lstrip("-").partition(".")
    size = exponent.lstrip("+-").lstrip("0")
    scale = min(int(size[:20] or 0), 10**19)
    scale = -scale if exponent.startswith("-") else scale
    digits = tuple(map(int, whole + fraction))
    return Decimal((int(mantissa.startswith("-")), digits, scale - len(fraction)))


def _parse_decimal(token: str) -> Decimal:
    """An exact Decimal, or ValueError for a number outside the wire range."""
    with decimal.localcontext(_QUIET):
        try:
            value = Decimal(token)
        except ValueError:
            value = _long_decimal(token)
    # The pure Python backend accepts exponents the C constructor rejects.
    # Check the stored exponent before trailing-zero normalization, including
    # for zero, and the upper exponent after accounting for precision.
    if (
        not value.is_finite()
        or value.as_tuple().exponent < _MIN_DECIMAL_EXPONENT
        or value.adjusted() > _MAX_DECIMAL_ADJUSTED
    ):
        raise ValueError("number out of range")
    return value


def _parse_int(token: str) -> int | Decimal:
    # Python caps int(str) at 4300 digits. A longer integer stays exact as a
    # Decimal, which the field checks then reject by range.
    return int(token) if len(token) <= 18 else _parse_decimal(token)


# Decimals keep every number exact, so no check runs after a lossy float.
_DECODER = json.JSONDecoder(
    parse_constant=_reject_constant, parse_int=_parse_int, parse_float=_parse_decimal
)


def _check_text(value: Any) -> None:
    """Reject lone surrogates, which no UTF-8 consumer can encode."""
    if isinstance(value, str):
        value.encode("utf-8")


def _scalar_value(text: str, pos: int) -> tuple[Any, int]:
    value, end = _DECODER.raw_decode(text, pos)
    _check_text(value)
    return value, end


def _read_exact_number(token: str) -> int | Decimal:
    """Check the wire bounds before converting a number to its public type."""
    if len(token) > _MAX_NUMBER_BYTES or not _EXACT_NUMBER.fullmatch(token):
        raise _Syntax
    _, _, explicit = token.lower().partition("e")
    if explicit and abs(int(explicit)) > MAX_EXACT_JSON_EXPONENT:
        raise _Syntax
    value = _parse_decimal(token)
    if value.is_zero():
        return 0
    adjusted = value.adjusted()
    digits = value.as_tuple().digits
    # Strip trailing zeros without rounding in the caller's decimal context.
    significant = len(digits)
    while digits[significant - 1] == 0:
        significant -= 1
    if (significant > MAX_EXACT_JSON_DIGITS
            or not -MAX_EXACT_JSON_LEAST_MAGNITUDE <= adjusted <= MAX_EXACT_JSON_MOST_MAGNITUDE):
        raise _Syntax
    if not _MIN_INTEGER <= value <= _MAX_INTEGER:
        raise _Syntax
    if adjusted >= significant - 1:
        return int(value)
    return value


def _unique_members(pairs: list[tuple[str, Any]]) -> dict:
    members = dict(pairs)
    if len(members) != len(pairs):
        raise _Syntax
    return members


def _plain_int(token: str) -> int | Decimal:
    # 18 characters always fit the wire bounds; only a longer token needs the checks.
    return int(token) if len(token) <= 18 else _read_exact_number(token)


def _reject_fraction(token: str) -> None:
    raise _Syntax


_PLAIN_DECODER = json.JSONDecoder(
    object_pairs_hook=_unique_members, parse_constant=_reject_constant,
    parse_int=_plain_int, parse_float=_reject_fraction,
)


def _read_plain(text: str, pos: int, byte_limit: int) -> tuple[Any, int]:
    """Decode a strict value of text, booleans, null and whole numbers at C speed,
    with the refusals and limits of an exact payload."""
    value, end = _PLAIN_DECODER.raw_decode(text, pos)
    level, depth, values = [value], 0, 0
    while level:
        values += len(level)
        containers = [item for item in level if type(item) in (dict, list)]
        depth += bool(containers)
        if depth > _MAX_EXACT_CONTAINERS or values > _MAX_EXACT_VALUES:
            raise _Syntax
        level = [item for one in containers for item in (one.values() if type(one) is dict else one)]
    # Encoding refuses lone surrogates in any name or text.
    compact = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    if len(compact.encode("utf-8")) > byte_limit:
        raise _Syntax
    return value, end
