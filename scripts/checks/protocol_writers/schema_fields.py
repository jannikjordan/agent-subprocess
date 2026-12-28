"""Turns a schema node into the source of one `Field` of the Python SDK.

A schema says most of it. What it does not say is an annotation beside the node:
`x-integer` (whole, token or unsigned), `x-check` (a named check of the SDK),
`x-max-bytes`, `x-payload`, `x-unique`,
`x-unique-items`, `x-distinct`, `x-closed`, `x-forbidden` and `x-frame`. A
constraint it does not translate is refused, not dropped.
"""

import re

NULL = {"type": "null"}
# The schema keywords that narrow a value, and those each translated kind reads. The
# rules across the members of an object (`if`, `not`, `allOf`, `anyOf`) stay code.
CONSTRAINTS = frozenset("""pattern minLength maxLength minimum maximum exclusiveMinimum exclusiveMaximum
    multipleOf minItems maxItems uniqueItems contains prefixItems additionalItems minProperties maxProperties
    patternProperties propertyNames dependentRequired dependentSchemas format not const enum""".split())
# The constraints each named check of the SDK stands for. A check may read looser than its schema, which
# the annotation says; a new kind of constraint beside it is refused. `executable_path` takes its lengths
# from the schema, and `prompt_text` implements exactly the values below.
COVERED = {
    "is_str": {"const", "enum", "minLength", "pattern", "not"},
    "is_nonempty_str": {"format", "pattern"},
    "is_protocol_token": {"const"},
    "executable_path": {"minLength", "maxLength"},
    "prompt_text": {"minLength", "maxLength", "pattern"},
}
PROMPT_TEXT = {"minLength": 1, "maxLength": 1_048_576, "pattern": "^[^\\x00]*$"}
TRANSLATED = {
    "string": {"pattern", "minLength", "maxLength", "not", "const", "enum", "format"},  # a time is parsed later
    "integer": {"minimum", "maximum", "const", "enum"},
    "number": {"minimum", "maximum"},
    "boolean": {"const", "enum"},
    "object": {"not", "dependentRequired", "dependentSchemas"},  # across members
    "array": {"minItems", "maxItems", "uniqueItems", "const"},
    None: {"const", "enum"},
}


class Tree:
    """A literal that breaks into one entry per line where it does not fit."""

    def __init__(self, opening: str, entries: list, closing: str):
        self.opening, self.entries, self.closing = opening, entries, closing

    def holds_mapping(self) -> bool:
        return self.opening.endswith("{") or any(
            isinstance(value, Tree) and value.holds_mapping() for _, value in self.entries)

    def flat(self) -> str:
        """The literal on one line."""
        line = ", ".join(head + (value if isinstance(value, str) else value.flat()) for head, value in self.entries)
        single = "," if self.opening == "(" and len(self.entries) == 1 else ""
        return f"{self.opening}{line}{single}{self.closing}"

    def render(self, indent: str = "", prefix: str = "", width: int = 118) -> str:
        line = self.flat()
        # A table keeps one line per member; only a short one of plain members stays on one.
        dictionary = self.opening.endswith("{")
        plain = all(isinstance(value, str) for _, value in self.entries)
        if (plain or not dictionary) and not any(
                isinstance(value, Tree) and value.holds_mapping() for _, value in self.entries) \
                and len(indent) + len(prefix) + len(line) < width:
            return line
        inner = indent + "    "
        lines = [self.opening]
        for head, value in self.entries:
            text = value if isinstance(value, str) else value.render(inner, head, width)
            lines.append(f"{inner}{head}{text},")
        return "\n".join(lines + [indent + self.closing])


def call(name: str, *arguments, **keywords):
    """The source of a call; a default keyword value of None is left out."""
    entries = [("", value) for value in arguments]
    entries += [(f"{key}=", value) for key, value in keywords.items() if value is not None]
    return Tree(f"{name}(", entries, ")")


def mapping(entries: dict, wrapper: str = "") -> Tree:
    opening, closing = (f"{wrapper}({{", "})") if wrapper else ("{", "}")
    return Tree(opening, [(f"{name!r}: ", value) for name, value in entries.items()], closing)


class Walker:
    """Reads schema nodes, following `$ref`, with `load(stem)` as the reader."""

    def __init__(self, load):
        self.load = load

    def node(self, stem: str, path: str) -> tuple[str, dict]:
        found = self.load(stem)
        for part in path.strip("/").split("/") if path else ():
            found = found[int(part)] if isinstance(found, list) else found[part]
        return self.resolve(stem, found)

    def resolve(self, stem: str, node: dict) -> tuple[str, dict]:
        """`node` with what it refers to merged in: its own members come first, and its own word wins."""
        ref = next((entry["$ref"] for entry in (node, *node.get("allOf", ())) if "$ref" in entry), None)
        if ref is None:
            return stem, node
        target, _, path = ref.partition("#")
        target_stem, referred = self.node(target.removesuffix(".schema.json") or stem, path)
        own = {key: value for key, value in node.items() if key not in ("$ref", "allOf")}
        merged = {**referred, **own}
        if "properties" in referred and "properties" in own:
            # A member beside `$ref` follows the referred ones; beside `allOf` it precedes them.
            first, then = (referred, own) if "$ref" in node else (own, referred)
            merged["properties"] = {**first["properties"], **then["properties"], **own["properties"]}
            merged["required"] = list(dict.fromkeys([*own.get("required", ()), *referred.get("required", ())]))
        # The home of the references inside what is left.
        return (stem if "properties" in own else target_stem), merged

    def members(self, stem: str, node: dict, unique: bool = False) -> dict:
        """The member name and `Field` source of every property of an object node."""
        required = set(node.get("required", ()))
        unique = unique or node.get("x-unique", False)
        return {
            name: self.field(stem, child, name in required, unique)
            for name, child in node.get("properties", {}).items() if name != "type" or "x-check" in child
        }

    def table(self, stem: str, path: str, wrapper: str = "") -> Tree:
        stem, node = self.node(stem, path)
        return mapping(self.members(stem, node), wrapper)

    def field(self, stem: str, node: dict, required: bool = True, unique: bool = False):
        """The source of one member."""
        if node.get("x-forbidden"):
            return "_FORBIDDEN"
        stem, node = self.resolve(stem, node)
        check, inner, extra = self.shape(stem, node)
        keywords = dict(required=None if required else "False", inner=inner, **extra)
        if unique or node.get("x-unique"):
            keywords["unique"] = "True"
        return call("Field", check, **keywords)

    def shape(self, stem: str, node: dict) -> tuple:
        """(check, inner, further `Field` keywords) of one node."""
        nullable, stem, node = self.unnull(stem, node)
        check, inner, extra = self.value(stem, node)
        if nullable:
            plain = {"_is_str": "_is_optional_str", "_is_object": "_is_optional_object"}.get(check)
            check = plain or call("_optional", check)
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
                    return True, stem, {**other, **own}
                return True, stem, {**own, key: others}
        if None in node.get("enum", ()):
            return True, stem, {**node, "enum": [value for value in node["enum"] if value is not None]}
        return False, stem, node

    def value(self, stem: str, node: dict) -> tuple:
        """The shape of a node that does not admit null."""
        if "x-frame" in node:  # the frame takes another shape than the schema says
            stem, node = self.resolve(stem, node["x-frame"])
        if "x-payload" in node:
            self.refuse(CONSTRAINTS & node.keys(), node)
            return self.payload(node)
        if "x-check" in node:
            return self.named(stem, node)
        kind = node.get("type")
        self.translatable(kind, node)
        if "x-max-bytes" in node:
            return call("_content", str(self.limit(node["x-max-bytes"]))), None, {}
        if "const" in node or "enum" in node:
            return self.choice(node)
        if "anyOf" in node and "type" not in node:
            values = [value for entry in node["anyOf"] for value in self.resolve(stem, entry)[1]["enum"]]
            return self.choice({"enum": values})
        if kind == "object":
            return self.object(stem, node)
        if kind == "array":
            return self.array(stem, node)
        if kind == "string":
            return self.string(node), None, {}
        if kind == "number" and {"minimum", "maximum"} <= node.keys():
            return call("_number", str(node["minimum"]), str(node["maximum"])), None, {}
        if kind == "boolean":
            return "_is_bool", None, {}
        if kind == "integer":
            return self.integer(node)
        raise ValueError(f"a schema node needs an x-check annotation: {node}")

    def named(self, stem: str, node: dict) -> tuple:
        """A check the SDK implements by hand, under its name in `x-check`."""
        name = node["x-check"]
        check, inner = f"_{name}", None
        stated = {key: node[key] for key in CONSTRAINTS & node.keys()}
        self.refuse(stated.keys() - COVERED.get(name, set()), node)
        if node.get("type") == "array":  # the check reads the whole list
            items = node.get("items", {})
            inner = Tree("(", [("", mapping(self.members(*self.resolve(stem, items))))], ")") if items else "(None,)"
            return check, inner, {}
        if name == "prompt_text" and stated != PROMPT_TEXT:
            raise ValueError(f"the prompt text check implements {PROMPT_TEXT}: {node}")
        if name == "executable_path" and stated:
            if stated.keys() != COVERED[name]:
                raise ValueError(f"an executable path states both lengths: {node}")
            check = call("_both", call("_text", str(node["minLength"]), str(node["maxLength"])), check)
        return check, inner, {}

    @staticmethod
    def refuse(extra: set, node: dict) -> None:
        if extra:
            raise ValueError(f"the tables do not translate {', '.join(sorted(extra))}: {node}")

    def translatable(self, kind: str | None, node: dict) -> None:
        extra = CONSTRAINTS & node.keys() - TRANSLATED.get(kind, set())
        if "x-max-bytes" in node:  # at most that many characters and bytes, and nothing else
            limit = self.limit(node["x-max-bytes"])
            extra = CONSTRAINTS & node.keys() - ({"maxLength"} if node.get("maxLength") == limit else set())
        if {"const", "enum"} & node.keys():  # the values are the whole rule
            extra |= CONSTRAINTS & node.keys() - {"const", "enum"}
        self.refuse(extra, node)

    def limit(self, name: str | None) -> int:
        limits = self.load("common")["x-limits"]
        if name not in limits:
            raise ValueError(f"unknown limit: {name}")
        return limits[name]

    def payload(self, node: dict) -> tuple:
        if node["x-payload"] == "json":
            return {"object": "_is_object", "array": "_is_list", None: "_anything"}[node.get("type")], "True", {}
        name = {"exact": "ExactPayload", "plain": "PlainPayload"}[node["x-payload"]]
        return "_is_object", call(name, str(self.limit(node.get("x-max-bytes")))), {}

    def choice(self, node: dict) -> tuple:
        if "const" not in node:
            return call("_one_of", *map(repr, node["enum"])), None, {}
        constant = node["const"]
        if constant is True:
            return "_is_true", None, {}
        if isinstance(constant, list):
            return call("_equals", repr(constant)), "(None,)", {}
        return call("_one_of", repr(constant)), None, {}

    def object(self, stem: str, node: dict) -> tuple:
        closed = node.get("x-closed", node.get("additionalProperties") is False)
        if "properties" in node:
            return "_is_object", mapping(self.members(stem, node), "_ClosedMembers" if closed else ""), {}
        if isinstance(node.get("additionalProperties"), dict):
            every = self.field(stem, node["additionalProperties"])
            return "_is_object", call("_EveryMember", every), {}
        return "_is_object", None, {}

    def array(self, stem: str, node: dict) -> tuple:
        least, most = node.get("minItems", 0), node.get("maxItems")
        bounds = dict(least=str(least) if least else None, most=None if most is None else str(most))
        items = node.get("items", {})
        item_stem, item = self.resolve(stem, items.get("x-frame", items))
        unique = "True" if node.get("x-distinct", node.get("uniqueItems")) else None
        if "properties" in item:
            if unique:
                raise ValueError(f"the tables do not compare the objects of an array: {node}")
            entries = self.members(item_stem, item, node.get("x-unique-items", False))
            closed = item.get("x-closed", item.get("additionalProperties") is False)
            inner = Tree("(", [("", mapping(entries, "_ClosedMembers" if closed else ""))], ")")
            check = call("_array", **bounds) if least or most is not None else "_is_list"
            return check, inner, {}
        each = self.shape(item_stem, item)[0]
        return call("_array", each, unique=unique, **bounds), "(None,)", {}

    def string(self, node: dict):
        least, most, pattern = node.get("minLength", 0), node.get("maxLength"), node.get("pattern")
        if pattern is not None:
            pattern = pattern.removeprefix("^").removesuffix("$")
        if most is not None:
            check = call("_text", str(least), str(most), pattern=None if pattern is None else repr(pattern))
        elif pattern is not None:
            if least > 1 or least and re.fullmatch(pattern, ""):
                raise ValueError(f"the tables do not translate minLength beside this pattern: {node}")
            check = call("_matches", call("re.compile", repr(pattern)))
        elif least > 1:
            raise ValueError(f"the tables do not translate minLength without maxLength: {node}")
        else:
            check = "_is_nonempty_str" if least else "_is_str"
        excluded = node.get("not")
        if excluded is None:
            return check
        if excluded.keys() == {"enum"}:
            return call("_excluding", check, repr(tuple(excluded["enum"])))
        if excluded.keys() == {"pattern"}:
            return call("_lacking", check, call("re.compile", repr(excluded["pattern"])))
        raise ValueError(f"the tables do not translate this `not`: {node}")

    def integer(self, node: dict) -> tuple:
        form = node.get("x-integer")
        if form is None:
            raise ValueError(f"an integer needs x-integer (whole, token or unsigned): {node}")
        if form == "token":
            if CONSTRAINTS & node.keys() - {"const"}:
                raise ValueError(f"a protocol token has no bounds: {node}")
            return "_is_protocol_token", None, {}
        largest = self.load("common")["$defs"]["usage_count"]["maximum"]  # `_whole` assumes it
        least, most = node["minimum"], node.get("maximum", largest)
        bounds = [str(least)] if most == largest else [str(least), str(most)]
        if form == "unsigned":
            return call("_uint", str(least), str(most)), None, {"unsigned": "True"}
        return call("_whole", *bounds), None, {}
