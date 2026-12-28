"""The generator keeps every constraint of the sign-in frames, or fails."""

import json
import unittest
from copy import deepcopy
from decimal import Decimal
from unittest.mock import patch

from _description import Token, _is_type
from _policy_cells import load_generator

from agent_subprocess import _protocol_tables
from agent_subprocess._codec import fields

generator = load_generator()
from protocol_writers.model import Rule  # noqa: E402

EXTRA = {"required": ["sample"]}
# One constraint of each kind across members, as a schema node states it.
CONSTRAINTS = {
    "allOf": {"allOf": [EXTRA]},
    "variant": {"allOf": [{"if": {"properties": {"kind": {"const": "started"}}},
                           "then": {"properties": {"data": {"$ref": "common.schema.json#/$defs/wire_id"}}}}]},
    "anyOf": {"anyOf": [EXTRA]},
    "oneOf": {"oneOf": [EXTRA]},
    "not": {"not": EXTRA},
    "if": {"if": EXTRA, "then": {"required": ["other"]}},
    "dependentRequired": {"dependentRequired": {"sample": ["other"]}},
    "dependentSchemas": {"dependentSchemas": {"sample": {"required": ["other"]}}},
    "required": {"required": ["sample"]},
    "required type": {"required": ["type"]},
}


def changed(stem: str, path: tuple, keywords: dict):
    """A loader whose `stem` states `keywords` at `path` too."""
    schema = deepcopy(generator.load(stem))
    node = schema
    for key in path:
        node = node[key]
    for key, value in keywords.items():
        node[key] = [*node.get(key, []), *value] if key in ("allOf", "required") else deepcopy(value)
    return patch.object(generator, "load", lambda name, load=generator.load: schema if name == stem else load(name))


def objects(node: object, path: tuple = ()):
    """The path of every object schema that describes a member, at any depth."""
    if isinstance(node, dict):
        if path[-2:-1] == ("properties",) or path[-2:-1] == ("anyOf",):
            if node.get("type") == "object":
                yield path
        for key, value in node.items():
            yield from objects(value, (*path, key))
    elif isinstance(node, list):
        for index, value in enumerate(node):
            yield from objects(value, (*path, index))


def description() -> str:
    return repr(generator.describe_frames())


class SignInGeneratorTest(unittest.TestCase):
    def test_no_constraint_of_a_sign_in_event_or_finished_branch_disappears(self):
        original = description()
        events = generator.load("auth-event")["oneOf"]
        places = [("auth-event", ())] + [("auth-event", ("oneOf", index)) for index in range(len(events))]
        result = ("$defs", "result")
        places += [("auth", result)]
        places += [("auth", (*result, *path)) for path in objects(generator.load("auth")["$defs"]["result"])]
        places += [("auth-event", path) for path in objects(generator.load("auth-event"))]
        # The root and its branches, `data` at the root and in each branch, the result, its error
        # and the error that a condition of the result asks for.
        self.assertEqual(len(places), 1 + len(events) + 1 + len(events) + 3)
        cases = [(stem, path, name) for stem, path in places for name in CONSTRAINTS
                 # The event's root has its branches as `oneOf`, and requires `type` already.
                 if not (name in ("oneOf", "required type") and (stem, path) == ("auth-event", ()))]
        cases += [("finished", ("oneOf", index), "not")
                  for index, branch in enumerate(generator.load("finished")["oneOf"])
                  if branch.get("additionalProperties") is False]
        for stem, path, name in cases:
            with self.subTest(place=(stem, *path), constraint=name), changed(stem, path, CONSTRAINTS[name]):
                try:
                    self.assertNotEqual(description(), original)
                except ValueError:
                    pass

    def test_rules_of_a_nested_sign_in_table_are_refused(self):
        error = ("$defs", "result", "properties", "error", "anyOf", 0)
        cases = {
            "AUTH_FINISHED.auth.error": ("auth", error),
            "AUTH_DATA.browser_challenge": ("auth-event", ("oneOf", 1, "properties", "data")),
            "AUTH_DATA.device_challenge": ("auth-event", ("oneOf", 2, "properties", "data")),
            "AUTH_FINISHED": ("finished", ("oneOf", 0)),
        }
        for place, (stem, path) in cases.items():
            with self.subTest(place=place), changed(stem, path, CONSTRAINTS["not"]), \
                    self.assertRaisesRegex(ValueError, f"sign-in table: {place}$"):
                generator.render_frames({})

    def test_the_sdk_rules_read_types_and_values_as_json_does(self):
        writer = generator.python_writer
        values = (None, True, False, 0, 1, 1.0, 1.5, float("inf"), Decimal(1), Decimal("1.5"), "1", [1], {"a": 1})
        for kind in sorted(writer.TYPES):
            check = eval(writer.rule_source(Rule("is", (kind,))).flat(), vars(fields))
            for value in values:
                with self.subTest(kind=kind, value=value):
                    # The reference reader keeps a fraction as its own type of `Decimal`.
                    read = Token(str(value)) if type(value) is Decimal else value
                    expected = False if kind == "integer" and value == float("inf") else _is_type(read, kind)
                    self.assertEqual(check(value), expected)
        for choice, admitted, refused in ((1, (1, 1.0), (True, "1")), (True, (True,), (1, 1.0)),
                                          (0, (0, 0.0), (False,)), (False, (False,), (0,)),
                                          ([1], ([1.0],), ([True],)), ({"a": 0}, ({"a": 0},), ({"a": False},))):
            check = eval(writer.rule_source(Rule("in", (choice,))).flat(), vars(fields))
            with self.subTest(choice=choice):
                self.assertTrue(all(map(check, admitted)))
                self.assertFalse(any(map(check, refused)))
        with self.assertRaisesRegex(ValueError, "no function for this rule"):
            writer.rule_source(Rule("is", ("date",)))

    def test_csharp_gets_the_challenge_kinds_and_address_rules(self):
        source = generator.RENDERERS["csharp_tables"](generator.tables())
        browser, device = generator.host_tables.addresses(generator.load)
        for method, kind in generator.load("auth-event")["x-sign-in-kinds"].items():
            self.assertIn(f"[{json.dumps(method)}] = {json.dumps(kind)}", source)
        for value in (browser["prefix"], *browser["redirect_uris"], browser["refused"], browser["refused_escaped"],
                      device["url"], device["code_punctuation"]):
            self.assertIn(json.dumps(value), source)
        self.assertIn(f"MaxLength = {browser['max_length']};", source)
        self.assertIn(f"CodeMax = {device['code_max']};", source)

    def test_tables_without_a_python_reader_go_to_the_other_languages_only(self):
        csharp = generator.RENDERERS["csharp_tables"](generator.tables())
        for name in generator.host_tables.NOT_IN_PYTHON:
            with self.subTest(name=name):
                self.assertFalse(hasattr(_protocol_tables, name))
                self.assertIn("class " + "".join(word.title() for word in name.split("_")), csharp)


if __name__ == "__main__":
    unittest.main()
