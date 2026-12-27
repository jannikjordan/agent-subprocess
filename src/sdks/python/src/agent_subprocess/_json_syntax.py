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

_MAX_NUMBER_BYTES = 64
_MIN_INTEGER = -(2**63)
_MAX_INTEGER = 2**63 - 1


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


def _skip_value(text: str, pos: int, builder: _JsonBuilder | None = None) -> int:
    """Scan a JSON value, optionally retaining each of its parsed tokens."""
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


def _parse_decimal(token: str) -> Decimal:
    """An exact Decimal, or ValueError for a number outside the wire range."""
    with decimal.localcontext(_QUIET):
        value = Decimal(token)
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


def _reject_constant(name: str) -> None:
    raise ValueError(f"{name} is not JSON")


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
    if explicit and abs(int(explicit)) > 999:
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
    if significant > 34 or not -308 <= adjusted <= 18:
        raise _Syntax
    if not _MIN_INTEGER <= value <= _MAX_INTEGER:
        raise _Syntax
    if adjusted >= significant - 1:
        return int(value)
    return value
