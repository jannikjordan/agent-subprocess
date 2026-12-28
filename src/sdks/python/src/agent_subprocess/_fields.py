"""How one frame member is checked and decoded: the field types and the
checks the generated frame tables are written in."""

from __future__ import annotations

import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from decimal import Decimal
from typing import Any, Literal

# Counts on the wire (sequence, usage, window minutes) are unsigned 64-bit.
MAX_COUNT = 2**64 - 1
_FEATURE = re.compile(r"[a-z][a-z0-9_]*")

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


def _whole(minimum: int, maximum: int = MAX_COUNT) -> Check:
    """A mathematical integer between the given bounds, as JSON Schema
    counts them: 1.0 is one. The test is exact and runs before any conversion."""

    def check(value: object) -> bool:
        if type(value) is int:
            return minimum <= value <= maximum
        if type(value) is Decimal:
            return minimum <= value <= maximum and value == value.to_integral_value()
        return False

    return check


def _is_feature_list(value: object) -> bool:
    matches = _matches(_FEATURE)
    return isinstance(value, list) and all(map(matches, value)) and len(set(value)) == len(value)


def _is_percent(value: object) -> bool:
    return type(value) in (int, Decimal) and 0 <= value <= 100  # type: ignore[operator]


class _EveryMember(dict):
    """Fields of an object with free member names, which all share `field`."""

    def __init__(self, field: Field):
        super().__init__()
        self._field = field

    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return self._field


_FORBIDDEN = Field(lambda value: False, required=False)  # the schema's `not`


class _ClosedMembers(dict[str, Field]):
    def get(self, key: str, default: Any = None) -> Field:  # type: ignore[override]
        return super().get(key, _FORBIDDEN)
