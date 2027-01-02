"""The public Literal types and setting defaults, held against the protocol schemas.

Type checkers and docs read them from the source, so they are written there. Every
Literal of the package and every default of a request setting is compared here or
named with its reason, so a new or removed one fails.
"""

import ast
import dataclasses
import json
import typing
import unittest
from pathlib import Path

from _repository import SCHEMA_DIR

import agent_subprocess
from agent_subprocess import LocalOnlyStatus, RunRequest, SessionRequest

PACKAGE = Path(agent_subprocess.__file__).parent


def schema(name: str, pointer: str) -> dict:
    node = json.loads((SCHEMA_DIR / f"{name}.schema.json").read_text("utf-8"))
    for part in pointer.split("/"):
        node = node[int(part)] if isinstance(node, list) else node[part]
    return node


# Each Literal, by its module and names, and the schema node that lists its values.
LITERALS = {
    "_auth.AuthMethod": ("auth", "$defs/method"),
    "_auth.AuthAction": ("auth", "$defs/action"),
    "_auth.AuthState": ("auth", "$defs/state"),
    "_auth.AuthOutcome": ("auth", "$defs/outcome"),
    "_auth.AuthCancellation": ("auth", "$defs/cancellation"),
    "_self_test.SelfTestFeature": ("self-test", "$defs/feature"),
    "_local_only.LocalOnlyFunction.state": ("local-only", "properties/functions/items/properties/state"),
    "_local_only.LocalOnlyStatus.source": ("local-only", "properties/source"),
    "_client.Client.list_providers.operation": ("list-providers", "properties/operation"),
    "_models.Provider": ("common", "$defs/provider"),
    "_models.AuthStatus": ("common", "$defs/provider_info/properties/auth_status"),
    "_models.AuthSource": ("common", "$defs/auth_source"),
    "_models.UsageStatus": ("common", "$defs/provider_info/properties/usage_status"),
    "_models.RateLimitKind": ("common", "$defs/rate_limit_window/properties/kind"),
    "_models.Permission": ("feature-status", "$defs/run_query/properties/permissions"),
    "_models.SessionMode": ("run", "properties/session"),
    "_models.RunStatus": ("common", "$defs/run_status"),
    "_models.EventKind": ("common", "$defs/event_kind"),
    "_models.ReportFieldType": (
        "run", "properties/reports/properties/reports/items/properties/fields/additionalProperties"),
    "_models.RunRequest.approval_policy": ("run", "properties/approval_policy"),
    "_models.RunRequest.on_unavailable": ("run", "properties/on_unavailable"),
    "_models.SessionRequest.permissions": ("open-session", "properties/permissions"),
    "_models.SessionRequest.approval_policy": ("open-session", "properties/approval_policy"),
    "_models.SessionRequest.sub_agents": ("open-session", "properties/sub_agents/oneOf/0"),
    "_models.ProviderInfo.feature_status.operation": ("list-providers", "properties/operation"),
    "_models.AppToolEvent.phase": ("common", "$defs/app_tool/properties/phase"),
    "_models.RunResult.limits_hit": ("common", "$defs/run_result/properties/limits_hit"),
}
# Values the SDK adds to a schema's list.
SDK_VALUES = {"_models.EventKind": ["finished"]}  # its own closing event
NO_COUNTERPART = {
    "_models.RunRequest.auth": "the plan, which a frame states by leaving `auth` out",
    "_codec.fields.Inner": "a type annotation of the codec, not a public value",
    "_models.ProviderInfo.feature_status.permissions": "repeats one value of Permission, which is compared",
}
# The schema lists null among these values; the SDK states it as `| None` beside them.
NULLABLE = {"_local_only.LocalOnlyStatus.source": (LocalOnlyStatus, "source")}
# Each session event class names its own kind; together they are the schema's kinds.
EVENT_KINDS = "_session_events."
# The settings without a default.
REQUIRED = {RunRequest: {"provider", "cwd", "prompt"}, SessionRequest: {"provider", "cwd"}}


def literals(node: ast.AST, names: tuple = ()):
    """(names, values) of every Literal below `node`."""
    for child in ast.iter_child_nodes(node):
        if isinstance(child, ast.Subscript) and getattr(child.value, "id", None) == "Literal":
            values = ast.literal_eval(child.slice)
            yield ".".join(names), list(values) if isinstance(values, tuple) else [values]
            continue
        name = getattr(child, "name", None) or getattr(child, "arg", None)
        if isinstance(child, (ast.Assign, ast.AnnAssign)):
            target = child.targets[0] if isinstance(child, ast.Assign) else child.target
            name = getattr(target, "id", None)
        yield from literals(child, (*names, name) if isinstance(name, str) else names)


def package_literals() -> dict[str, list]:
    found = {}
    for path in sorted(PACKAGE.rglob("*.py")):
        if path.name.startswith("_protocol_"):
            continue  # generated from the schemas
        module = ".".join(path.relative_to(PACKAGE).with_suffix("").parts)
        for names, values in literals(ast.parse(path.read_text("utf-8"))):
            found.setdefault(f"{module}.{names}", []).extend(values)
    return found


class SchemaValuesTest(unittest.TestCase):
    def test_literal_types_list_the_schema_values(self):
        found = package_literals()
        kinds = [value for name in [n for n in found if n.startswith(EVENT_KINDS)] for value in found.pop(name)]
        self.assertEqual(sorted(kinds), sorted([*schema("session-event", "properties/kind")["enum"], "finished"]))
        self.assertEqual(sorted(found), sorted([*LITERALS, *NO_COUNTERPART]))
        for name, place in LITERALS.items():
            node = schema(*place)
            values = node["enum"] if "enum" in node else node["const"]
            values = values if isinstance(values, list) else [values]
            with self.subTest(name):
                stated = found[name]
                if name in NULLABLE:
                    owner, member = NULLABLE[name]
                    self.assertIn(type(None), typing.get_args(typing.get_type_hints(owner)[member]))
                    stated = [*stated, None]
                # By repr, since a schema can list null beside its texts.
                self.assertEqual(sorted(stated, key=repr), sorted([*values, *SDK_VALUES.get(name, [])], key=repr))

    def test_setting_defaults_are_the_schema_defaults(self):
        for kind, selection in ((RunRequest, "selection"), (SessionRequest, "chat_selection")):
            settings = schema("check", f"$defs/{selection}/properties")
            self.assertEqual(sorted(settings), sorted(member.name for member in dataclasses.fields(kind)))
            for member in dataclasses.fields(kind):
                with self.subTest(kind=kind.__name__, setting=member.name):
                    if member.name in REQUIRED[kind]:
                        self.assertIs(member.default, dataclasses.MISSING)
                        continue
                    default = settings[member.name]["default"]
                    if isinstance(default, dict):
                        default = tuple(default["$tuple"])
                    self.assertEqual((type(member.default), member.default), (type(default), default))


if __name__ == "__main__":
    unittest.main()
