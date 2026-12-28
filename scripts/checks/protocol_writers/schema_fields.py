"""Turns a schema node into the neutral `Field` of `model`.

A schema says most of it. What it does not say is an annotation beside the node:
`x-integer` (whole, token or unsigned), `x-check` (a named check of the SDK),
`x-max-bytes`, `x-payload`, `x-unique`,
`x-unique-items`, `x-distinct`, `x-closed`, `x-forbidden` and `x-frame`. `schema_rules`
refuses what none of them translates.
"""

import re

from . import rules
from .model import FORBIDDEN, Check, EveryMember, Field, Items, Payload, Table
from .schema_rules import FRAME_SCHEMAS

NULL = {"type": "null"}
# Prose about a node; the one beside a reference wins.
_PROSE = {"title", "description", "$comment"}


def merged_node(referred: object, own: object) -> object:
    """Two nodes that both apply to one value: every constraint of both, or a refusal."""
    if referred == own:
        return own
    if not isinstance(referred, dict) or not isinstance(own, dict):
        raise ValueError(f"the tables do not join {referred} and {own}")
    merged = {**referred, **own}
    for key in referred.keys() & own.keys() - _PROSE:
        first, then = referred[key], own[key]
        if key == "allOf":
            merged[key] = [*first, *then]
        elif key == "required":
            merged[key] = list(dict.fromkeys([*then, *first]))
        elif key == "properties":
            merged[key] = {**first, **then, **{name: merged_node(first[name], then[name]) for name in first.keys() & then.keys()}}
        elif key in ("dependentRequired", "dependentSchemas") and not first.keys() & then.keys():
            merged[key] = {**first, **then}
        elif key == "type":
            merged[key] = _narrower(first, then)
        elif first != then:
            raise ValueError(f"the tables do not join {key} of a reference and its own: {then}")
    return merged


def _narrower(first: object, then: object) -> object:
    """The one of two `type`s that admits no more than the other."""
    one, other = ({kind} if isinstance(kind, str) else set(kind) for kind in (first, then))
    if other <= one:
        return then
    if one <= other:
        return first
    raise ValueError(f"the tables do not join the types {first} and {then}")


def declared(node: dict, read: tuple = ()) -> dict:
    """`node`, refused where it requires a member it does not declare: no table would hold it.
    `read` names the members that the caller reads itself."""
    unknown = set(node.get("required", ())) - node.get("properties", {}).keys() - set(read)
    if unknown:
        raise ValueError(f"no table holds the required member {', '.join(sorted(unknown))}: {node}")
    return node


class Walker:
    """Reads schema nodes, following `$ref`, with `load(stem)` as the reader."""

    def __init__(self, load):
        self.load = load

    def node(self, stem: str, path: str) -> tuple[str, dict]:
        return self.resolve(stem, self.stated(stem, path))

    def stated(self, stem: str, path: str) -> dict:
        """The node at `path` as its schema writes it, with no reference followed."""
        if stem not in FRAME_SCHEMAS:
            raise ValueError(f"add {stem} to FRAME_SCHEMAS, whose constraints are checked")
        found = self.load(stem)
        for part in path.strip("/").split("/") if path else ():
            found = found[int(part)] if isinstance(found, list) else found[part]
        return found

    def resolve(self, stem: str, node: dict) -> tuple[str, dict]:
        """`node` with what it refers to merged in: its own members come first, and its own word wins."""
        refs = [entry["$ref"] for entry in (node, *node.get("allOf", ())) if "$ref" in entry]
        if not refs:
            return stem, node
        if len(refs) > 1 or any("$ref" in entry and len(entry) > 1 for entry in node.get("allOf", ())):
            raise ValueError(f"the tables merge one plain reference only: {node}")
        ref = refs[0]
        target, _, path = ref.partition("#")
        target_stem, referred = self.node(target.removesuffix(".schema.json") or stem, path)
        own = {key: value for key, value in node.items() if key not in ("$ref", "allOf")}
        merged = merged_node(referred, own)
        conditions = [*referred.get("allOf", ()), *(entry for entry in node.get("allOf", ()) if "$ref" not in entry)]
        if conditions:
            merged["allOf"] = conditions
        if "properties" in referred and "properties" in own:
            # A member beside `$ref` follows the referred ones; beside `allOf` it precedes them.
            first, then = (referred, own) if "$ref" in node else (own, referred)
            order = {**first["properties"], **then["properties"]}
            merged["properties"] = {name: merged["properties"][name] for name in order}
        # The home of the references inside what is left.
        return (stem if "properties" in own else target_stem), merged

    def head(self, node: dict) -> dict:
        """The member `type` by whose constant a reader picks the table."""
        stated = node.get("properties", {}).get("type", {})
        if "const" not in stated or "x-check" in stated:
            return {}
        return {"type": Field(Check("one_of", (stated["const"],)))}

    def members(self, stem: str, node: dict, unique: bool = False) -> dict:
        """The member name and `Field` of every property of an object node."""
        required = set(node.get("required", ()))
        unique = unique or node.get("x-unique", False)
        return {
            name: self.field(stem, child, name in required, unique)
            for name, child in node.get("properties", {}).items() if name != "type" or "x-check" in child
        }

    def closed(self, node: dict) -> bool:
        """Whether an object refuses a further member of these properties."""
        return node.get("x-closed", node.get("additionalProperties") is False)

    def record(self, stem: str, node: dict, entries: dict | None = None, closed: bool | None = None) -> Table:
        """The `Table` of an object node, with `entries` where a caller built them."""
        declared(node)
        return Table(self.members(stem, node) if entries is None else entries,
                     self.closed(node) if closed is None else closed, rules.across(self, stem, node), self.head(node))

    def table(self, stem: str, path: str, closed: bool = False) -> Table:
        stem, node = self.node(stem, path)
        return self.record(stem, node, closed=closed)

    def field(self, stem: str, node: dict, required: bool = True, unique: bool = False) -> Field:
        """One member."""
        if node.get("x-forbidden"):
            return FORBIDDEN
        stem, node = self.resolve(stem, node)
        check, inner, extra = self.shape(stem, node)
        return Field(check, required, inner, unique=bool(unique or node.get("x-unique")), **extra)

    def shape(self, stem: str, node: dict) -> tuple:
        """(check, inner, further `Field` values) of one node."""
        nullable, stem, node = self.unnull(stem, node)
        check, inner, extra = self.value(stem, node)
        if nullable:
            plain = {"is_str": "is_optional_str", "is_object": "is_optional_object"}.get(check.kind)
            check = Check(plain) if plain and not check.args else Check("optional", (check,))
        return check, inner, extra

    def unnull(self, stem: str, node: dict) -> tuple[bool, str, dict]:
        """Whether the node admits null, and the node without it."""
        kinds = node.get("type")
        if isinstance(kinds, list) and "null" in kinds:
            return True, stem, {**node, "type": next(kind for kind in kinds if kind != "null")}
        for key in ("oneOf", "anyOf"):
            if NULL in node.get(key, ()):
                others = [entry for entry in node[key] if entry != NULL]
                own = {name: value for name, value in node.items() if name != key}
                if len(others) == 1:
                    stem, other = self.resolve(stem, others[0])
                    return True, stem, merged_node(other, own)
                return True, stem, {**own, key: others}
        if None in node.get("enum", ()):
            return True, stem, {**node, "enum": [value for value in node["enum"] if value is not None]}
        return False, stem, node

    def value(self, stem: str, node: dict) -> tuple:
        """The shape of a node that does not admit null."""
        if "x-frame" in node:  # the frame takes another shape than the schema says
            stem, node = self.resolve(stem, node["x-frame"])
        if "x-payload" in node:
            return self.payload(stem, node)
        if "x-check" in node:
            return self.named(stem, node)
        if "x-max-bytes" in node:
            return Check("content", (self.limit(node["x-max-bytes"]),)), None, {}
        if "const" in node or "enum" in node:
            return self.choice(node)
        if "anyOf" in node and "type" not in node:
            values = [value for entry in node["anyOf"] for value in self.resolve(stem, entry)[1]["enum"]]
            return self.choice({"enum": values})
        kind = node.get("type")
        if kind == "object":
            return self.object(stem, node)
        if kind == "array":
            return self.array(stem, node)
        if kind == "string":
            return self.string(node), None, {}
        if kind == "number" and {"minimum", "maximum"} <= node.keys():
            return Check("number", (node["minimum"], node["maximum"])), None, {}
        if kind == ["string", "number", "boolean"]:
            return Check("is_scalar"), None, {}
        if kind == "boolean":
            return Check("is_bool"), None, {}
        if kind == "integer":
            return self.integer(node)
        raise ValueError(f"a schema node needs an x-check annotation: {node}")

    def named(self, stem: str, node: dict) -> tuple:
        """A check an SDK implements by hand, under its name in `x-check`."""
        name = node["x-check"]
        check, inner = Check(name), None
        if node.get("type") == "array":  # the check reads the whole list
            items = node.get("items", {})
            if not items:
                return check, Items(), {}
            stem, items = self.resolve(stem, items)
            return check, Items(self.record(stem, items, closed=False)), {}
        if name == "executable_path":
            check = Check("both", (Check("text", (node["minLength"], node["maxLength"], None)), check))
        return check, inner, {}

    def limit(self, name: str | None) -> int:
        limits = self.load("common")["x-limits"]
        if name not in limits:
            raise ValueError(f"unknown limit: {name}")
        return limits[name]

    def payload(self, stem: str, node: dict) -> tuple:
        conditions = [key for key in rules.ACROSS if key in node]
        if conditions:  # no table reads inside a payload for them, so they would be lost
            raise ValueError(f"the tables do not translate {', '.join(conditions)} on a payload: {node}")
        if node["x-payload"] == "json":
            name = {"object": "is_object", "array": "is_list", None: "anything"}[node.get("type")]
            return Check(name), True, {}
        plain = {"exact": False, "plain": True}[node["x-payload"]]
        # A closed one is described; the open ones are larger documents with readers of their own.
        shape = self.record(stem, node) if not plain and "properties" in node and self.closed(node) else None
        return Check("is_object"), Payload(plain, self.limit(node.get("x-max-bytes")), shape), {}

    def choice(self, node: dict) -> tuple:
        if "const" not in node:
            return Check("one_of", tuple(node["enum"])), None, {}
        constant = node["const"]
        if constant is True:
            return Check("is_true"), None, {}
        if isinstance(constant, list):
            return Check("equals", (constant,)), Items(), {}
        return Check("one_of", (constant,)), None, {}

    def object(self, stem: str, node: dict) -> tuple:
        if "properties" in node:
            return Check("is_object"), self.record(stem, node), {}
        if any(key in node for key in (*rules.ACROSS, "required")):
            raise ValueError(f"the tables do not translate rules on an object without members: {node}")
        if isinstance(node.get("additionalProperties"), dict):
            every = self.field(stem, node["additionalProperties"])
            return Check("is_object"), EveryMember(every), {}
        return Check("is_object"), None, {}

    def array(self, stem: str, node: dict) -> tuple:
        least, most = node.get("minItems", 0), node.get("maxItems")
        items = node.get("items", {})
        item_stem, item = self.resolve(stem, items.get("x-frame", items))
        unique = bool(node.get("x-distinct", node.get("uniqueItems")))
        if "properties" in item:
            if unique:
                raise ValueError(f"the tables do not compare the objects of an array: {node}")
            entries = self.members(item_stem, item, node.get("x-unique-items", False))
            bounded = least or most is not None
            check = Check("array", (None, least, most, False)) if bounded else Check("is_list")
            return check, Items(self.record(item_stem, item, entries)), {}
        each = self.shape(item_stem, item)[0]
        return Check("array", (each, least, most, unique)), Items(), {}

    def string(self, node: dict) -> Check:
        least, most, pattern = node.get("minLength", 0), node.get("maxLength"), node.get("pattern")
        if pattern is not None:
            pattern = pattern.removeprefix("^").removesuffix("$")
        if most is not None:
            check = Check("text", (least, most, pattern))
        elif pattern is not None:
            if least > 1 or least and re.fullmatch(pattern, ""):
                raise ValueError(f"the tables do not translate minLength beside this pattern: {node}")
            check = Check("matches", (pattern,))
        elif least > 1:
            raise ValueError(f"the tables do not translate minLength without maxLength: {node}")
        else:
            check = Check("is_nonempty_str" if least else "is_str")
        excluded = node.get("not")
        if excluded is None:
            return check
        if excluded.keys() == {"enum"}:
            return Check("excluding", (check, tuple(excluded["enum"])))
        if excluded.keys() == {"pattern"}:
            return Check("lacking", (check, excluded["pattern"]))
        raise ValueError(f"the tables do not translate this `not`: {node}")

    def largest(self) -> int:
        """The unsigned 64-bit maximum, which `_whole` assumes."""
        return self.load("common")["$defs"]["usage_count"]["maximum"]

    def integer(self, node: dict) -> tuple:
        form = node.get("x-integer")
        if form is None:
            raise ValueError(f"an integer needs x-integer (whole, token or unsigned): {node}")
        if form == "token":
            return Check("is_protocol_token"), None, {}
        largest = self.largest()
        least, most = node["minimum"], node.get("maximum", largest)
        if form == "unsigned":
            return Check("uint", (least, most)), None, {"unsigned": True}
        return Check("whole", (least, None if most == largest else most)), None, {}
