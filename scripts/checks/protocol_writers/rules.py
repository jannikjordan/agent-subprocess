"""Reads the constraints across the members of a schema object as neutral `Rule`s.

Fails closed: a keyword no rule stands for is refused.
"""

from .model import Rule

# The keywords of an object node that constrain its members together.
ACROSS = ("allOf", "anyOf", "oneOf", "not", "if", "dependentRequired", "dependentSchemas")
# Read elsewhere, or no constraint.
_IGNORED = {"then", "else", "title", "description", "$comment"}
TYPES = {"array", "boolean", "integer", "null", "number", "object", "string"}


def across(walker, stem: str, node: dict) -> tuple:
    """The rules of an object node beside its members."""
    stated = {key: node[key] for key in (*ACROSS, "then", "else") if key in node}
    if "allOf" in stated and node is walker.load("session-event"):  # its variant tables say these
        stated["allOf"] = [entry for entry in stated["allOf"] if not variant(entry)]
        if not stated["allOf"]:
            del stated["allOf"]
    extra = beyond(walker, stem, node.get("properties", {}))
    if not stated:
        return extra
    rule = condition(walker, stem, stated)
    return (*(rule.args if rule.kind == "all" else (rule,)), *extra)


def variant(entry: dict) -> bool:
    """Whether a condition only picks the shape of `data`, which the variant tables say:
    exactly `if` one `kind` `then` `data` is one `$ref`. Any other shape becomes a rule."""
    if entry.keys() != {"if", "then"} or entry["if"].keys() != {"properties"} or entry["then"].keys() != {"properties"}:
        return False
    chosen, data = entry["if"]["properties"], entry["then"]["properties"]
    return (chosen.keys() == {"kind"} and chosen["kind"].keys() == {"const"}
            and data.keys() == {"data"} and data["data"].keys() == {"$ref"})


# A named check of these reads any such value; what its schema says more is a rule.
_LOOSE_CHECKS = {"is_str", "is_nonempty_str", "is_protocol_token"}
_ARRAY_RULES = ("minItems", "maxItems", "prefixItems", "if", "then")


def beyond(walker, stem: str, properties: dict) -> tuple:
    """The rules of members whose schema says more than their `Field`."""
    parts = []
    for name, node in properties.items():
        if name == "type" and "x-check" not in node:
            continue  # the head says it
        home, merged = walker.resolve(stem, node)
        rule = _loose(walker, stem, node) if merged.get("x-check") in _LOOSE_CHECKS else None
        if merged.get("type") in ("array", ["array", "null"]) and "x-check" not in merged:
            rule = _array(walker, home, merged)
        if rule is not None:
            parts.append(Rule("member", (name, rule)))
    return tuple(parts)


def _loose(walker, stem: str, node: dict) -> Rule | None:
    """The values a schema allows where the named check reads more."""
    stated = {key: node[key] for key in ("$ref", "allOf", "oneOf", "anyOf", "const", "enum", "not") if key in node}
    return condition(walker, stem, stated) if stated else None


def _array(walker, stem: str, node: dict) -> Rule | None:
    """What an array states beside its length, its item table and the distinct scalars its check compares."""
    stated = {key: node[key] for key in _ARRAY_RULES if key in node}
    prefix = stated.get("prefixItems", [])
    if prefix:  # the item table reads each entry, so only what a position adds is left
        stated["prefixItems"] = [{key: value for key, value in entry.items() if key != "$ref"} for entry in prefix]
    if "if" not in stated and not prefix:  # the `array` check or the item table holds the length
        stated = {}
    parts = [condition(walker, stem, stated)] if stated else []
    items = node.get("items", {})
    if "x-frame" in items:
        parts.append(_replaced_items(walker, stem, items))
    if node.get("uniqueItems") and node.get("x-distinct") is False:  # the check of the list leaves it out
        parts.append(Rule("distinct"))
    return _all(parts) if parts else None


def _replaced_items(walker, stem: str, items: dict) -> Rule:
    """What the schema of an item says beside the shape the frame takes instead."""
    frame = items["x-frame"]
    target, _, path = items["$ref"].partition("#")
    stem = target.removesuffix(".schema.json") or stem
    node = walker.stated(stem, path)
    if node.get("unevaluatedProperties") is False and not walker.closed(frame):
        raise ValueError(f"the frame shape of these items is not closed: {items}")
    own = {key: node[key] for key in ("properties", "if", "then", "else") if key in node}
    return Rule("items", (condition(walker, stem, own),))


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
    if key == "type" and value in TYPES:  # kept beside a member list: the others pass any value
        return Rule("is", (value,))
    if key == "required":
        return Rule("requires", tuple(value))
    if key == "const":
        return Rule("in", (value,))
    if key == "enum":
        return Rule("in", tuple(value))
    plain = {"not": "not", "contains": "contains", "items": "items", "propertyNames": "names"}
    if key in plain:
        return Rule(plain[key], (rule(value),))
    if key == "prefixItems":
        return Rule("prefix", tuple(rule(child) for child in value))
    counts = {"minLength": "min_length", "maxProperties": "max_members",
              "minItems": "min_items", "maxItems": "max_items"}
    if key in counts:
        return Rule(counts[key], (value,))
    raise ValueError(f"no rule stands for {key}: {node}")
