"""Reads the constraints across the members of a schema object as neutral `Rule`s.

Fails closed: a keyword no rule stands for is refused.
"""

from .model import Rule

# The keywords of an object node that constrain its members together.
ACROSS = ("allOf", "anyOf", "oneOf", "not", "if", "dependentRequired", "dependentSchemas")
# Read elsewhere, or no constraint.
_IGNORED = {"then", "else", "title", "description", "$comment"}
_TYPES = {"array", "boolean", "integer", "null", "number", "object", "string"}


def across(walker, stem: str, node: dict) -> tuple:
    """The rules of an object node beside its members."""
    stated = {key: node[key] for key in (*ACROSS, "then", "else") if key in node}
    if "allOf" in stated:  # a `$ref` there is merged into the members by the walker
        stated["allOf"] = [entry for entry in stated["allOf"] if "$ref" not in entry and not _variant(entry)]
        if not stated["allOf"]:
            del stated["allOf"]
    if not stated:
        return ()
    rule = condition(walker, stem, stated)
    return rule.args if rule.kind == "all" else (rule,)


def _variant(entry: dict) -> bool:
    """Whether a condition only picks the shape of `data`, which the variant tables say."""
    data = entry.get("then", {}).get("properties", {})
    return data.keys() == {"data"} and "$ref" in data["data"]


def condition(walker, stem: str, node: object) -> Rule:
    """The rule a schema node states."""
    if node is False:
        return Rule("never")
    if "$ref" in node:
        rest = {key: value for key, value in node.items() if key != "$ref"}
        referred = Rule("matches", (walker.field(stem, {"$ref": node["$ref"]}),))
        return _all([referred, condition(walker, stem, rest)]) if rest else referred
    parts, members = [], node.get("properties", {})
    for key, value in node.items():
        if key.startswith("x-") or key in _IGNORED or key == "properties":
            continue
        parts.append(_keyword(walker, stem, node, key, value))
    parts += [Rule("member", (name, condition(walker, stem, child))) for name, child in members.items()]
    return _all([part for part in parts if part is not None])


def _all(parts: list) -> Rule:
    flat = [each for part in parts for each in (part.args if part.kind == "all" else (part,))]
    return flat[0] if len(flat) == 1 else Rule("all", tuple(flat))


def _keyword(walker, stem: str, node: dict, key: str, value) -> Rule | None:
    """The rule of one keyword; None for one that only qualifies another."""
    def rule(child):
        return condition(walker, stem, child)

    combined = {"allOf": "all", "anyOf": "any", "oneOf": "one"}
    if key in combined:
        parts = [rule(child) for child in value]
        return _all(parts) if key == "allOf" else Rule(combined[key], tuple(parts))
    if key == "if":
        return Rule("if", (rule(value), rule(node.get("then", {})), rule(node.get("else", {}))))
    if key == "dependentRequired":
        return _all([Rule("if", (Rule("requires", (name,)), Rule("requires", tuple(needed)), Rule("all")))
                     for name, needed in value.items()])
    if key == "dependentSchemas":
        return _all([Rule("if", (Rule("requires", (name,)), rule(child), Rule("all")))
                     for name, child in value.items()])
    if key == "type" and value in _TYPES:
        # A member list beside `type: object` needs no rule of its own.
        return None if value == "object" and "properties" in node else Rule("is", (value,))
    if key == "required":
        return Rule("requires", tuple(value))
    if key == "const":
        return Rule("in", (value,))
    if key == "enum":
        return Rule("in", tuple(value))
    plain = {"not": "not", "contains": "contains", "items": "items", "propertyNames": "names"}
    if key in plain:
        return Rule(plain[key], (rule(value),))
    counts = {"minLength": "min_length", "maxProperties": "max_members"}
    if key in counts:
        return Rule(counts[key], (value,))
    raise ValueError(f"no rule stands for {key}: {node}")
