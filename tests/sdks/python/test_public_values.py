"""Public classes keep their module, their bases and their pickles.

test_public_api.py holds names and signatures, but not the defining module,
which a pickle stores. public_values.json holds one pickle per public value
class as release 0.17.0 wrote it; exceptions are in test_public_pickle.py.

A new public class needs an entry: run this file with --add. It never replaces
a recorded one.
"""

import base64
import dataclasses
import inspect
import json
import pickle
import sys
import unittest
from pathlib import Path

import agent_subprocess

RECORDED = Path(__file__).with_name("public_values.json")


def public_classes() -> dict[str, type]:
    return {
        name: value for name in agent_subprocess.__all__
        if inspect.isclass(value := getattr(agent_subprocess, name))
    }


def is_value(cls: type) -> bool:
    """Handles, sign-in challenges and exceptions are not dataclasses."""
    return dataclasses.is_dataclass(cls)


def sample(cls: type):
    """A value whose every field holds its own name, so a moved or renamed field shows.

    The name sits in a pair because some classes copy a field with dict().
    """
    if cls is agent_subprocess.ImageInput:
        return cls(b"data")  # accepts bytes only
    value = object.__new__(cls)
    for field in dataclasses.fields(cls):
        object.__setattr__(value, field.name, ((field.name, field.name),))
    return value


def round_trip(value, protocol: int = pickle.DEFAULT_PROTOCOL):
    """A loaded copy: some classes normalize their fields on load."""
    return pickle.loads(pickle.dumps(value, protocol))


def placement(cls: type) -> dict:
    return {"module": cls.__module__, "bases": [f"{base.__module__}.{base.__name__}" for base in cls.__bases__]}


def describe(cls: type) -> dict:
    entry = placement(cls)
    if is_value(cls):
        value = sample(cls)
        entry["repr"] = repr(value)
        entry["pickle"] = base64.b64encode(pickle.dumps(value, protocol=4)).decode("ascii")
    return entry


class PublicValueTest(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        self.recorded = json.loads(RECORDED.read_text("utf-8"))

    def test_every_public_class_keeps_its_module_and_bases(self):
        current = {name: placement(cls) for name, cls in public_classes().items()}
        recorded = {name: {key: entry[key] for key in ("module", "bases")} for name, entry in self.recorded.items()}
        self.assertEqual(current, recorded)

    def test_stored_pickles_load_unchanged(self):
        for name, cls in public_classes().items():
            if not is_value(cls):
                continue
            with self.subTest(name=name):
                restored = pickle.loads(base64.b64decode(self.recorded[name]["pickle"]))
                self.assertIs(type(restored), cls)
                # Equality also covers the fields that repr hides.
                self.assertEqual(restored, round_trip(sample(cls)))
                self.assertEqual(repr(restored), self.recorded[name]["repr"])

    def test_values_survive_every_pickle_protocol(self):
        for name, cls in public_classes().items():
            if not is_value(cls):
                continue
            for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
                with self.subTest(name=name, protocol=protocol):
                    restored = round_trip(sample(cls), protocol)
                    self.assertIs(type(restored), cls)
                    self.assertEqual(restored, round_trip(sample(cls)))
                    self.assertEqual(repr(restored), self.recorded[name]["repr"])


def add_missing() -> None:
    """Record the classes that have no entry yet."""
    recorded = json.loads(RECORDED.read_text("utf-8")) if RECORDED.exists() else {}
    for name, cls in public_classes().items():
        recorded.setdefault(name, describe(cls))
    RECORDED.write_text(json.dumps(recorded, indent=2) + "\n", "utf-8")


if __name__ == "__main__":
    if sys.argv[1:] == ["--add"]:
        add_missing()
    else:
        unittest.main()
