"""Public classes keep their module, their bases and their pickles.

test_public_api.py holds names and signatures, but not the defining module,
which a pickle stores. public_values.json holds one pickle per public value
class as release 0.17.0 wrote it; exceptions are in test_public_pickle.py.

A new public class needs an entry: run this file with --add. It never replaces
a recorded one. A class that gained fields keeps its recorded pickle: its entry
lists them under "added" and takes the new "repr" and "hidden".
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


# Classes whose fields changed since 0.17.0: the recorded repr is what that
# release's pickle loads as now, which is not what a current value shows.
CHANGED = {"ModelInfo"}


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


def placement(cls: type) -> dict:
    return {"module": cls.__module__, "bases": [f"{base.__module__}.{base.__name__}" for base in cls.__bases__]}


def state(value) -> dict:
    """What a loaded value holds, including the fields its repr hides."""
    hidden = {f.name: repr(getattr(value, f.name)) for f in dataclasses.fields(value) if not f.repr}
    return {"repr": repr(value), "hidden": hidden}


# What an older pickle meant where that is not today's default.
RESTORED = {"SessionRequest": {"model_literal": True}}


def older(cls: type, added: list[str]):
    """The sample as a release without the `added` fields loads here: with their defaults."""
    value = sample(cls)
    for field in dataclasses.fields(cls):
        if field.name in added:
            restored = RESTORED.get(cls.__name__, {}).get(field.name, field.default)
            object.__setattr__(value, field.name, restored)
    return value


def describe(cls: type) -> dict:
    entry = placement(cls)
    if is_value(cls):
        payload = pickle.dumps(sample(cls), protocol=4)
        entry.update(state(pickle.loads(payload)), pickle=base64.b64encode(payload).decode("ascii"))
    return entry


class PublicValueTest(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        self.recorded = json.loads(RECORDED.read_text("utf-8"))

    def test_every_public_class_keeps_its_module_and_bases(self):
        current = {name: placement(cls) for name, cls in public_classes().items()}
        recorded = {name: {key: entry[key] for key in ("module", "bases")} for name, entry in self.recorded.items()}
        self.assertEqual(current, recorded)

    def test_stored_and_current_pickles_load_every_field(self):
        for name, cls in public_classes().items():
            if not is_value(cls):
                continue
            expected = {key: self.recorded[name][key] for key in ("repr", "hidden")}
            payloads = [base64.b64decode(self.recorded[name]["pickle"])]
            payloads += [pickle.dumps(sample(cls), protocol) for protocol in range(pickle.HIGHEST_PROTOCOL + 1)]
            for number, payload in enumerate(payloads):
                with self.subTest(name=name, payload=number):
                    restored = pickle.loads(payload)
                    self.assertIs(type(restored), cls)
                    added = self.recorded[name].get("added")
                    current = number and name in CHANGED
                    stored = number == 0 and added
                    loaded = older(cls, added) if stored else sample(cls) if current else None
                    self.assertEqual(state(restored), expected if loaded is None else state(loaded))


def add_missing() -> None:
    """Record the classes that have no entry yet."""
    recorded = json.loads(RECORDED.read_text("utf-8")) if RECORDED.exists() else {}
    for name, cls in public_classes().items():
        recorded.setdefault(name, describe(cls))
    lines = (f"  {json.dumps(name)}: {json.dumps(entry)}" for name, entry in recorded.items())
    RECORDED.write_text("{\n" + ",\n".join(lines) + "\n}\n", "utf-8")  # one line per class


if __name__ == "__main__":
    if sys.argv[1:] == ["--add"]:
        add_missing()
    else:
        unittest.main()
