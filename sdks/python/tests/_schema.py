"""Check a JSON value against the protocol schemas without a third-party package.

It implements the JSON Schema 2020-12 keywords that protocol/schema uses and
fails on any other, so a schema change cannot be ignored silently. The Rust
schema test validates the schemas themselves.
"""

import json
import re
from functools import cache

from _repository import REPOSITORY

SCHEMAS = REPOSITORY / "protocol" / "schema"
_ANNOTATIONS = {"$schema", "$id", "$defs", "title", "description", "format"}
_TYPES = {
    "object": lambda value: isinstance(value, dict),
    "array": lambda value: isinstance(value, list),
    "string": lambda value: isinstance(value, str),
    "boolean": lambda value: isinstance(value, bool),
    "null": lambda value: value is None,
    "integer": lambda value: _number(value) and float(value).is_integer(),
    "number": lambda value: _number(value),
}


def _number(value: object) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


@cache
def _document(name: str) -> dict:
    return json.loads((SCHEMAS / name).read_text("utf-8"))


def _resolve(reference: str, base: str) -> tuple[dict, str]:
    name, _, pointer = reference.partition("#")
    name = name or base
    node = _document(name)
    for part in filter(None, pointer.split("/")):
        node = node[part]
    return node, name


def is_valid(value: object, schema: str = "message.schema.json") -> bool:
    """Whether `value` matches the named schema file."""
    return _valid(value, _document(schema), schema)


def _valid(value: object, schema: dict | bool, base: str) -> bool:
    if isinstance(schema, bool):
        return schema
    return all(_keyword(key, rule, value, schema, base) for key, rule in schema.items())


def _keyword(key: str, rule, value, schema: dict, base: str) -> bool:
    if key in _ANNOTATIONS or key in ("then", "else"):
        return True
    if key == "$ref":
        target, name = _resolve(rule, base)
        return _valid(value, target, name)
    if key == "type":
        return any(_TYPES[name](value) for name in ([rule] if isinstance(rule, str) else rule))
    if key == "const":
        return value == rule and type(value) is type(rule)
    if key == "enum":
        return any(value == item and type(value) is type(item) for item in rule)
    if key == "not":
        return not _valid(value, rule, base)
    if key == "allOf":
        return all(_valid(value, item, base) for item in rule)
    if key == "anyOf":
        return any(_valid(value, item, base) for item in rule)
    if key == "oneOf":
        return sum(_valid(value, item, base) for item in rule) == 1
    if key == "if":
        branch = "then" if _valid(value, rule, base) else "else"
        return _valid(value, schema.get(branch, True), base)
    if isinstance(value, dict):
        return _object_keyword(key, rule, value, schema, base)
    if isinstance(value, list):
        return _array_keyword(key, rule, value, schema, base)
    if isinstance(value, str):
        return _string_keyword(key, rule, value)
    if _number(value):
        return _number_keyword(key, rule, value)
    return _known(key)


def _object_keyword(key: str, rule, value: dict, schema: dict, base: str) -> bool:
    if key == "required":
        return all(name in value for name in rule)
    if key == "properties":
        return all(_valid(value[name], sub, base) for name, sub in rule.items() if name in value)
    if key == "additionalProperties":
        extra = [name for name in value if name not in schema.get("properties", {})]
        return all(_valid(value[name], rule, base) for name in extra)
    return _known(key)


def _array_keyword(key: str, rule, value: list, schema: dict, base: str) -> bool:
    if key == "minItems":
        return len(value) >= rule
    if key == "maxItems":
        return len(value) <= rule
    if key == "prefixItems":
        return all(_valid(item, sub, base) for item, sub in zip(value, rule))
    if key == "items":
        rest = value[len(schema.get("prefixItems", ())) :]
        return all(_valid(item, rule, base) for item in rest)
    return _known(key)


def _string_keyword(key: str, rule, value: str) -> bool:
    if key == "minLength":
        return len(value) >= rule
    if key == "pattern":
        return re.search(rule, value) is not None
    return _known(key)


def _number_keyword(key: str, rule, value) -> bool:
    if key == "minimum":
        return value >= rule
    if key == "maximum":
        return value <= rule
    if key == "exclusiveMinimum":
        return value > rule
    return _known(key)


_KNOWN = {
    "required", "properties", "additionalProperties", "minItems", "maxItems",
    "prefixItems", "items", "minLength", "pattern", "minimum", "maximum", "exclusiveMinimum",
}  # fmt: skip


def _known(key: str) -> bool:
    """A keyword for another type does not apply; an unknown one is an error."""
    if key not in _KNOWN:
        raise ValueError(f"The schema keyword {key} is not supported.")
    return True
