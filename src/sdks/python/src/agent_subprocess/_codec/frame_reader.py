"""The bounded JSON reader of one inbound frame and its field checks."""

from __future__ import annotations

import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any

from .. import _protocol_frames as frames
from .._protocol_tables import MAX_INBOUND_FRAME_BYTES
from .errors import _bad_frame
from .exact_payload import _ExactJsonBuilder, _ExactPayload
from .fields import ByMember, ExactPayload, Field, PlainPayload, _EveryMember, _is_str
from .json_syntax import (_DECODER, _JsonBuilder, _Syntax, _check_text, _read_plain, _scalar_value,
                          _skip_space, _skip_value)


def _exact_projection(field: Field) -> Field | None:
    """Keep the strict descendants of a value that the frame will discard."""
    inner = field.inner
    if isinstance(inner, ExactPayload):
        return Field(field.check, inner=inner)
    children = inner[0] if isinstance(inner, tuple) else inner
    if not isinstance(children, Mapping):
        return None
    if isinstance(children, _EveryMember):
        strict = _exact_projection(children._field)
        if strict is None:
            return None
        projected = _EveryMember(strict)
    else:
        projected = {
            name: strict for name, child in children.items()
            if (strict := _exact_projection(child)) is not None
        }
        if not projected:
            return None
    return Field(
        field.check, inner=(projected,) if isinstance(inner, tuple) else projected,
        strict_descendants_only=True,
    )


@dataclass(slots=True)
class _ByteBudget:
    remaining: int

    def consume(self, text: str, start: int, end: int) -> None:
        if end - start > self.remaining:
            raise _bad_frame("The core sent a session event over the tool data limit.")
        self.remaining -= len(text[start:end].encode("utf-8"))
        if self.remaining < 0:
            raise _bad_frame("The core sent a session event over the tool data limit.")


# The value of a member that is a container where the frame expects a scalar.
# No check accepts it, and it is never built.
_OPAQUE = object()


def _value(
    text: str, pos: int, field: Field, budget: _ByteBudget | None = None,
) -> tuple[Any, int]:
    pos = _skip_space(text, pos)
    if field.content_limit is not None:
        budget = _ByteBudget(field.content_limit)
    if field.counts_as_content and budget is not None:
        budget.consume(text, pos, _skip_value(text, pos))
    inner = field.inner
    if isinstance(inner, Mapping) and text.startswith("{", pos):
        return _members(text, pos, inner, budget)
    if isinstance(inner, tuple) and text.startswith("[", pos):
        return _items(text, pos, inner[0], budget)
    if isinstance(inner, PlainPayload):
        return _read_plain(text, pos, inner.byte_limit)
    if isinstance(inner, ExactPayload):
        exact = _ExactJsonBuilder(inner.byte_limit)
        end = _skip_value(text, pos, exact)
        return exact.payload(), end
    if inner is True:
        builder = _JsonBuilder()
        end = _skip_value(text, pos, builder)
        return builder.value, end
    if field.strict_descendants_only or text.startswith(("{", "["), pos):
        return _OPAQUE, _skip_value(text, pos)
    value, end = _scalar_value(text, pos)
    if field.unsigned and re.fullmatch(r"(?:0|[1-9][0-9]*)", text[pos:end]) is None:
        raise _Syntax
    return value, end


def _expect(text: str, pos: int, *tokens: str) -> tuple[str, int]:
    """Skip whitespace and consume one of `tokens`."""
    pos = _skip_space(text, pos)
    for token in tokens:
        if text.startswith(token, pos):
            return token, pos + 1
    raise _Syntax


def _at(text: str, pos: int, token: str) -> bool:
    return text.startswith(token, _skip_space(text, pos))


def _key(text: str, pos: int) -> tuple[str, int]:
    """Read a member name and its colon."""
    pos = _skip_space(text, pos)
    if not text.startswith('"', pos):
        raise _Syntax
    key, pos = _DECODER.raw_decode(text, pos)
    return key, _expect(text, pos, ":")[1]


def _store(
    text: str, pos: int, key: str, field: Field | None, members: dict[str, Any],
    budget: _ByteBudget | None = None,
) -> int:
    """Decode a known member into `members`, or skip an unknown one."""
    if field is None:
        return _skip_value(text, _skip_space(text, pos))
    if (field.unique or isinstance(field.inner, ExactPayload)) and key in members:
        raise _Syntax
    _check_text(key)
    members[key], pos = _value(text, pos, field, budget)
    return pos


def _members(
    text: str, pos: int, fields: Mapping[str, Field], budget: _ByteBudget | None,
) -> tuple[dict, int]:
    members: dict[str, Any] = {}
    # A capped object charges the retained values. Only strict descendants
    # need to be decoded in overwritten values.
    pending: dict[str, tuple[int, Field]] | None = {} if budget is not None else None
    _, pos = _expect(text, pos, "{")
    if _at(text, pos, "}"):
        return members, _expect(text, pos, "}")[1]
    while True:
        key, pos = _key(text, pos)
        field = fields.get(key)
        if pending is None or field is None or field.unique or isinstance(field.inner, ExactPayload):
            pos = _store(text, pos, key, field, members, budget)
        else:
            prior = pending.get(key)
            if prior is not None and (strict := _exact_projection(prior[1])) is not None:
                _value(text, prior[0], strict)
            start = _skip_space(text, pos)
            pending[key] = (start, field)
            pos = _skip_value(text, start)
        token, pos = _expect(text, pos, ",", "}")
        if token == "}":
            if pending is not None:
                for key, (start, field) in pending.items():
                    _store(text, start, key, field, members, budget)
            return members, pos


def _items(
    text: str, pos: int, fields: Mapping[str, Field] | None, budget: _ByteBudget | None,
) -> tuple[list, int]:
    items: list[Any] = []
    _, pos = _expect(text, pos, "[")
    if _at(text, pos, "]"):
        return items, _expect(text, pos, "]")[1]
    while True:
        pos = _skip_space(text, pos)
        if fields is None:  # an array of scalars; a container stays opaque
            item, pos = _value(text, pos, _SCALAR)
        elif text.startswith("{", pos):
            item, pos = _members(text, pos, fields, budget)
        else:  # not an object: the checks reject it, so only its syntax matters
            item, pos = _OPAQUE, _skip_value(text, pos)
        items.append(item)
        token, pos = _expect(text, pos, ",", "]")
        if token == "]":
            return items, pos


def _read(text: str, tables: Mapping[str, Mapping[str, Field]]) -> dict | None:
    """Decode the known members of the frame in `text`, or None.

    `tables` maps each frame type to its fields. Members that precede `type`
    are scanned without saving offsets and decoded after the table is known.
    The members of other frame types are unknown.
    """
    members: dict[str, Any] = {}
    fields: Mapping[str, Field] = {}
    deferred: dict[str, tuple[int, ByMember, bool]] = {}
    overwritten: dict[str, tuple[int, Field]] = {}

    def store(key: str, pos: int) -> int:
        field = fields.get(key)
        if field is not None and isinstance(field.inner, ByMember):
            deferred[key] = (pos, field.inner, key in deferred)
            return _skip_value(text, _skip_space(text, pos))
        return _store(text, pos, key, field, members)

    def check_prior(key: str, pos: int) -> int:
        retained = overwritten.get(key)
        if retained is not None and pos < retained[0]:
            return _value(text, pos, retained[1])[1]
        return _skip_value(text, _skip_space(text, pos))

    def revisit(stop: int, project: Callable[[str, int], int]) -> None:
        pos = first
        while pos < stop:
            key, start = _key(text, pos)
            if start >= stop:
                break
            _, pos = _expect(text, project(key, start), ",", "}")

    try:
        _, first = _expect(text, _skip_space(text, 0), "{")
        pos = first
        while True:
            key, start = _key(text, pos)
            if key == "type":
                if key in members:
                    raise _Syntax  # two types
                end = _store(text, start, key, _TYPE, members)
                kind = members["type"]
                fields = tables.get(kind, {}) if isinstance(kind, str) else {}
                revisit(pos, store)
            else:
                end = store(key, start)
            token, pos = _expect(text, end, ",", "}")
            if token == "}":
                break
        if "type" not in members or _skip_space(text, pos) != len(text):
            return None
        for name, (start, choice, repeated) in deferred.items():
            key = members.get(choice.name)
            field = choice.fields.get(key) if isinstance(key, str) else None
            if repeated and field is not None:
                if isinstance(field.inner, ExactPayload):
                    raise _Syntax
                if (strict := _exact_projection(field)) is not None:
                    overwritten[name] = (start, strict)
            _store(text, start, name, field, members)
        if overwritten:
            # Only a resolved strict descendant needs materializing from a discarded value.
            revisit(max(start for start, _ in overwritten.values()), check_prior)
    except (_Syntax, ValueError, RecursionError):
        return None
    return members


# Field checks --------------------------------------------------------------


_SCALAR = Field(lambda value: True)  # an array item, checked by its array
_HELLO, _EVENT, _WINDOW = frames.HELLO, frames.EVENT, frames.WINDOW
_PROVIDER_INFO, _STATUS_ROW, _KEY_VALUES = frames.PROVIDER_INFO, frames.STATUS_ROW, frames.STATUS_KEY_VALUES
# The tables of each operation, by frame type. `finished` differs by operation;
# `truncated` belongs to runs only, so an inventory skips it like any unknown member.
_TABLES = {
    operation: {"hello": _HELLO, "event": _EVENT, "finished": finished}
    for operation, finished in (("run", frames.RUN_FINISHED), ("inventory", frames.INVENTORY_FINISHED))
}
_TYPE = Field(_is_str)


def _validate(values: object, label: str, fields: Mapping[str, Field]) -> None:
    """Check `values` against `fields`, including nested objects and items."""
    if not isinstance(values, dict):
        raise _bad_frame(f"The core sent an invalid {label}.")
    for name, field in fields.items():
        if field.required and name not in values:
            raise _bad_frame(f"The core sent an invalid {label} ({name}).")
    for name, value in values.items():
        field = fields.get(name)
        if field is None:
            continue
        if isinstance(value, _ExactPayload):
            value = value.value()
        if not field.check(value):
            # Free member names, such as usage keys, came from the frame.
            member = f" ({name})" if name in fields else ""
            raise _bad_frame(f"The core sent an invalid {label}{member}.")
        if isinstance(field.inner, Mapping) and isinstance(value, dict):
            _validate(value, name, field.inner)
        elif isinstance(field.inner, tuple) and field.inner[0] and isinstance(value, list):
            for item in value:
                _validate(item, name, field.inner[0])


def parse_frame(
    line: bytes | bytearray,
    operation: str = "run",
    *,
    tables: Mapping[str, Mapping[str, Field]] | None = None,
) -> dict[str, Any]:
    """Decode one line: strict UTF-8 JSON object with a string `type`.

    Decode the frame type's known members from the operation's tables.
    An additional operation may supply its own tables. This step checks
    syntax; the caller checks field values.
    """
    if len(line) + 1 > MAX_INBOUND_FRAME_BYTES:
        raise _bad_frame("The core sent a frame over the 32 MiB limit.")
    try:
        text: str | None = line.decode("utf-8")
    except UnicodeDecodeError:
        text = None
    frame = None if text is None else _read(text, _TABLES[operation] if tables is None else tables)
    if frame is None or not isinstance(frame["type"], str):
        raise _bad_frame("The core sent a frame that is not a typed UTF-8 JSON object.")
    return frame
