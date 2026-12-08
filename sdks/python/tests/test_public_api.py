"""Compare the public API with the snapshot taken at the pinned revision.

The snapshot lists `__all__` and, for every exported name, its kind, docstring,
signature and defaults. Only a deliberate, documented API change updates it.

Usage: python test_public_api.py write OUTPUT

`write` prints nothing and replaces OUTPUT with the snapshot of the package
that is importable, so run it against a checkout of PINNED_REVISION:
`git archive 7dff480 src | tar -x -C DIR`, then `PYTHONPATH=DIR/src`.
"""

import dataclasses
import inspect
import json
import re
import sys
import typing
import unittest
from pathlib import Path

import agent_subprocess

PINNED_REVISION = "7dff480f7832caa03c6c3dd9f8e084adf8480ed6"
SNAPSHOT = Path(__file__).with_name("public_api_snapshot.json")
# A session is obtained from Client.start; its constructor is not an entry point.
UNLISTED_CONSTRUCTORS = {"Session"}


def public_names(text: str) -> str:
    """Spell types the same on every supported Python and by their public module.

    Private defining modules, the `typing.` prefix of nested generics and the
    private module of `pathlib.Path` (3.13 and later) vary, the API does not.
    """
    text = re.sub(r"agent_subprocess\._\w+\.", "agent_subprocess.", text)
    return text.replace("typing.", "").replace("pathlib._local.", "pathlib.")


def annotation(value) -> str:
    return public_names(inspect.formatannotation(value))


def signature(target) -> str:
    return public_names(str(inspect.signature(target)))


def describe_callable(function) -> dict:
    if isinstance(function, (classmethod, staticmethod)):
        kind, function = type(function).__name__, function.__func__
    elif inspect.isasyncgenfunction(function):
        kind = "async generator"
    elif inspect.iscoroutinefunction(function):
        kind = "coroutine"
    else:
        kind = "function"
    return {
        "kind": kind,
        "signature": signature(function),
        "doc": inspect.getdoc(function),
    }


def describe_field(field: dataclasses.Field) -> dict:
    default = None if field.default is dataclasses.MISSING else repr(field.default)
    return {
        "name": field.name,
        "type": annotation(field.type),
        "default": default,
        "default_factory": field.default_factory is not dataclasses.MISSING,
        "repr": field.repr,
    }


def describe_class(name: str, cls: type) -> dict:
    # Static lookup over the MRO: inherited methods count, no descriptor runs.
    names = {member for base in cls.__mro__[:-1] for member in vars(base)}
    members = {member: inspect.getattr_static(cls, member) for member in sorted(names)}
    methods = {
        member: describe_callable(value)
        for member, value in members.items()
        if not member.startswith("_") and callable(getattr(value, "__func__", value))
    }
    # A dataclass's generated constructor is already covered by its signature.
    if (
        "__init__" in vars(cls)
        and name not in UNLISTED_CONSTRUCTORS
        and not dataclasses.is_dataclass(cls)
    ):
        methods["__init__"] = describe_callable(vars(cls)["__init__"])
    description = {"kind": "class", "doc": inspect.getdoc(cls), "methods": methods}
    if dataclasses.is_dataclass(cls):
        parameters = cls.__dataclass_params__
        description["dataclass"] = {
            "frozen": parameters.frozen,
            "slots": "__slots__" in vars(cls),
            "signature": signature(cls),
            "fields": [describe_field(field) for field in dataclasses.fields(cls)],
        }
    return description


def describe(name: str):
    value = getattr(agent_subprocess, name)
    if inspect.isclass(value):
        return describe_class(name, value)
    if typing.get_origin(value) is typing.Literal:
        return {"kind": "literal", "values": list(typing.get_args(value))}
    raise TypeError(f"{name} is neither a class nor a Literal alias: describe it here.")


def snapshot() -> dict:
    """The public API of the importable package, as JSON-compatible data."""
    return {
        "pinned_revision": PINNED_REVISION,
        "all": list(agent_subprocess.__all__),
        "members": {name: describe(name) for name in agent_subprocess.__all__},
    }


class PublicApiTest(unittest.TestCase):
    maxDiff = None

    def test_matches_the_snapshot_of_the_pinned_revision(self):
        pinned = json.loads(SNAPSHOT.read_text("utf-8"))
        self.assertEqual(snapshot(), pinned)

    def test_nothing_is_public_outside_all(self):
        public = {name for name in vars(agent_subprocess) if not name.startswith("_")}
        modules = {name for name in public if inspect.ismodule(getattr(agent_subprocess, name))}
        self.assertEqual(public - modules, set(agent_subprocess.__all__))


if __name__ == "__main__":
    if sys.argv[1:2] == ["write"] and len(sys.argv) == 3:
        Path(sys.argv[2]).write_text(json.dumps(snapshot(), indent=2) + "\n", "utf-8")
    else:
        unittest.main()
