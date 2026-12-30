"""Typed JSON kept with its compact wire bytes."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from decimal import Decimal
from typing import Any

from .._protocol_tables import EXACT_MAX_CONTAINERS, EXACT_MAX_NUMBER_BYTES, EXACT_MAX_VALUES
from .errors import _bad_request
from .json_syntax import (
    _DECODER,
    _JsonBuilder,
    _MAX_INTEGER,
    _MIN_INTEGER,
    _Syntax,
    _read_exact_number,
    _scalar_value,
)


@dataclass(frozen=True, repr=False, slots=True)
class _ExactPayload:
    """Keep the typed JSON and its compact wire bytes out of reprs."""

    _value: Any
    _compact: bytes

    def value(self) -> Any:
        return self._value

    def compact(self) -> bytes:
        return self._compact


class _ExactJsonBuilder(_JsonBuilder):
    """Build typed JSON and emit the same bounded compact form for either input."""

    def __init__(self, byte_limit: int) -> None:
        super().__init__()
        self._data = bytearray()
        self._byte_limit = byte_limit
        self._values_left = EXACT_MAX_VALUES

    def payload(self) -> _ExactPayload:
        return _ExactPayload(self.value, bytes(self._data))

    @property
    def _remaining(self) -> int:
        return self._byte_limit - len(self._data)

    def _write(self, chunk: bytes) -> None:
        if len(chunk) > self._remaining:
            raise _Syntax
        self._data.extend(chunk)

    def _write_string(self, value: str) -> None:
        if len(value) + 2 > self._remaining:
            raise _Syntax
        self._write(json.dumps(value, ensure_ascii=False).encode("utf-8"))

    def _read_string(self, text: str, start: int, end: int) -> str:
        # A JSON escape consumes at most six input bytes per compact byte.
        if end - start > 6 * self._remaining + 2:
            raise _Syntax
        value, _ = _DECODER.raw_decode(text, start)
        return value

    def read_key(self, text: str, start: int, end: int) -> None:
        self.member(self._read_string(text, start, end))

    def member(self, key: str) -> None:
        parent = self.containers[-1]
        if key in parent:
            raise _Syntax
        if parent:
            self._write(b",")
        self._write_string(key)
        self._write(b":")
        self.key = key

    def append(self, value: Any) -> None:
        self._values_left -= 1
        if self._values_left < 0:
            raise _Syntax
        if self.containers and isinstance(parent := self.containers[-1], list) and parent:
            self._write(b",")
        super().append(value)

    def read_scalar(self, text: str, start: int, end: int, is_string: bool) -> None:
        if is_string:
            self.string(self._read_string(text, start, end))
        elif text[start] in "-0123456789":
            if end - start > EXACT_MAX_NUMBER_BYTES:
                raise _Syntax
            self.number(text[start:end])
        else:
            self.literal(_scalar_value(text, start)[0])

    def string(self, value: str) -> None:
        self.append(value)
        self._write_string(value)

    def number(self, token: str) -> None:
        value = _read_exact_number(token)
        self.append(value)
        self._write(b"0" if value == 0 else token.encode("ascii"))

    def literal(self, value: bool | None) -> None:
        self.append(value)
        self._write(json.dumps(value).encode("ascii"))

    def push(self, container: dict | list) -> None:
        if len(self.containers) == EXACT_MAX_CONTAINERS:
            raise _Syntax
        super().push(container)
        self._write(b"[" if isinstance(container, list) else b"{")

    def close(self, delimiter: bytes, count: int = 1) -> None:
        super().close(delimiter, count)
        self._write(delimiter * count)

    def push_arrays(self, count: int) -> None:
        if count > EXACT_MAX_CONTAINERS - len(self.containers):
            raise _Syntax
        super().push_arrays(count)


def _snapshot_exact_object(source: object, byte_limit: int) -> _ExactPayload:
    """Read caller-owned containers once and return a bounded wire snapshot."""
    builder = _ExactJsonBuilder(byte_limit)
    active: set[int] = set()
    # Keep the owners alive so a temporary container's identity cannot be reused.
    memo: dict[int, tuple[object, list[tuple[Any, Any]]]] = {}

    def visit_container(value: Mapping | list | tuple) -> None:
        identity = id(value)
        if identity in active:
            raise _Syntax
        active.add(identity)
        mapping = isinstance(value, Mapping)
        builder.push({} if mapping else [])
        saved = memo.get(identity)
        captured: list[tuple[Any, Any]] = []
        entries = saved[1] if saved is not None else (
            value.items() if mapping else enumerate(value)
        )
        # Capture entries incrementally so the wire limits also bound custom iterators.
        for key, item in entries:
            if saved is None:
                captured.append((key, item))
            if mapping:
                if not isinstance(key, str):
                    raise _Syntax
                builder.member(str.__str__(key))
            visit(item)
        builder.close(b"}" if mapping else b"]")
        if saved is None:
            memo[identity] = (value, captured)
        active.remove(identity)

    def visit(value: object) -> None:
        if isinstance(value, (Mapping, list, tuple)):
            visit_container(value)
        elif isinstance(value, str):
            builder.string(str.__str__(value))
        elif value is None or isinstance(value, bool):
            builder.literal(value)
        elif isinstance(value, int):
            integer = int.__int__(value)
            if not _MIN_INTEGER <= integer <= _MAX_INTEGER:
                raise _Syntax
            builder.number(str(integer))
        elif isinstance(value, float):
            builder.number(float.__repr__(value))
        elif isinstance(value, Decimal):
            # Keep the spelling independent of the caller's context capitals.
            builder.number(Decimal.__format__(value, "G"))
        else:
            raise _Syntax

    try:
        if isinstance(source, Mapping):
            visit(source)
            return builder.payload()
    except Exception:
        # Iterating a custom mapping can execute caller code and raise.
        pass
    raise _bad_request("The request payload must be a strict JSON object within its limits.")
