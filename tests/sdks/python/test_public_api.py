"""Compare the public API with its reviewed snapshot.

The snapshot lists `__all__` and, for every exported name, its kind, docstring,
signature and defaults. Only a deliberate, documented API change updates it:
review the reported members, then regenerate it with make_api_snapshot.py.
"""

import dataclasses
import inspect
import json
import re
import typing
from types import UnionType
import unittest
from pathlib import Path

import agent_subprocess

SNAPSHOT = Path(__file__).with_name("public_api_snapshot.json")
# Session handles are obtained from the client.
UNLISTED_CONSTRUCTORS = {"AssistantSession", "AuthSession", "Session"}


def public_names(text: str) -> str:
    """Spell types the same on every supported Python and by their public module.

    Private defining modules, the `typing.` prefix of nested generics and the
    private module of `pathlib.Path` (3.13 and later) vary, the API does not.
    """
    text = re.sub(r"agent_subprocess\._\w+\.", "agent_subprocess.", text)
    return text.replace("typing.", "").replace("pathlib._local.", "pathlib.")


def annotation(value) -> str:
    """Use one spelling for equivalent typing and native unions across Python versions."""
    if typing.get_origin(value) in (typing.Union, UnionType):
        return " | ".join(annotation(item) for item in typing.get_args(value))
    if value is type(None):
        return "None"
    return public_names(inspect.formatannotation(value))


class RenderedAnnotation:
    """Give inspect the canonical annotation without turning it into a quoted forward reference."""

    def __init__(self, value):
        self.text = annotation(value)

    def __repr__(self):
        return self.text


def signature(target) -> str:
    original = inspect.signature(target)
    def canonical(value):
        return value if value is inspect.Signature.empty else RenderedAnnotation(value)
    stable = original.replace(
        parameters=[item.replace(annotation=canonical(item.annotation)) for item in original.parameters.values()],
        return_annotation=canonical(original.return_annotation),
    )
    return public_names(str(stable))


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
    # Inherited SDK members count. Built-in signatures can vary by Python version.
    names = {member for base in cls.__mro__ if base.__module__ != "builtins" for member in vars(base)}
    members = {member: inspect.getattr_static(cls, member) for member in sorted(names)}
    methods = {
        member: describe_callable(value)
        for member, value in members.items()
        if not member.startswith("_") and callable(getattr(value, "__func__", value))
    }
    methods.update({
        member: {"kind": "property", "doc": inspect.getdoc(value), "signature": signature(value.fget)}
        for member, value in members.items()
        if not member.startswith("_") and isinstance(value, property)
    })
    # A dataclass's generated constructor is already covered by its signature.
    if (
        "__init__" in members
        and name not in UNLISTED_CONSTRUCTORS
        and not dataclasses.is_dataclass(cls)
    ):
        methods["__init__"] = describe_callable(members["__init__"])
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
    if typing.get_origin(value) in (typing.Union, UnionType):
        return {"kind": "union", "members": [annotation(member) for member in typing.get_args(value)]}
    raise TypeError(f"{name} is neither a class nor a Literal alias: describe it here.")


def snapshot() -> dict:
    """The public API of the importable package, as JSON-compatible data."""
    return {
        "all": list(agent_subprocess.__all__),
        "members": {name: describe(name) for name in agent_subprocess.__all__},
    }


def render(data: dict) -> str:
    """The snapshot file's text."""
    return json.dumps(data, indent=2) + "\n"


def differences(reviewed: dict, current: dict) -> dict[str, list[str]]:
    """Exported names added, removed and changed since the reviewed snapshot.

    A changed `__all__` order shows as a change of `__all__`.
    """
    old, new = reviewed["members"], current["members"]
    changed = sorted(name for name in old.keys() & new.keys() if old[name] != new[name])
    kept = [name for name in reviewed["all"] if name in new]
    if kept != [name for name in current["all"] if name in old]:
        changed.insert(0, "__all__")
    return {"added": sorted(new.keys() - old.keys()), "removed": sorted(old.keys() - new.keys()), "changed": changed}


class PublicApiTest(unittest.TestCase):
    maxDiff = None

    def test_matches_the_reviewed_snapshot(self):
        reviewed = json.loads(SNAPSHOT.read_text("utf-8"))
        self.assertEqual(
            differences(reviewed, snapshot()),
            {"added": [], "removed": [], "changed": []},
            "review these members, then run make_api_snapshot.py",
        )
        self.assertEqual(SNAPSHOT.read_text("utf-8"), render(snapshot()))

    def test_union_spellings_preserve_types_and_argument_order(self):
        choice = typing.Literal["run", "interactive"]
        self.assertEqual(annotation(typing.Optional[choice]), "Literal['run', 'interactive'] | None")
        self.assertEqual(annotation(typing.Union[choice, str]), "Literal['run', 'interactive'] | str")
        self.assertNotEqual(annotation(typing.Union[choice, str]), annotation(typing.Union[str, choice]))
        def optional(value: typing.Optional[choice]):
            pass
        self.assertEqual(signature(optional), "(value: Literal['run', 'interactive'] | None)")

    def test_differences_are_reported_by_kind(self):
        reviewed = {"all": ["A", "B", "C"], "members": {"A": 1, "B": 2, "C": 3}}
        current = {"all": ["C", "A", "D"], "members": {"A": 1, "C": 4, "D": 5}}
        self.assertEqual(
            differences(reviewed, current),
            {"added": ["D"], "removed": ["B"], "changed": ["__all__", "C"]},
        )

    def test_nothing_is_public_outside_all(self):
        public = {name for name in vars(agent_subprocess) if not name.startswith("_")}
        modules = {name for name in public if inspect.ismodule(getattr(agent_subprocess, name))}
        self.assertEqual(public - modules, set(agent_subprocess.__all__))


if __name__ == "__main__":
    unittest.main()
