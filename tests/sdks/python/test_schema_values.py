"""The public Literal types and setting defaults, held against the protocol schemas.

Type checkers and docs read them from the source, so they are written there.
"""

import dataclasses
import json
import unittest
from typing import get_args

from _repository import SCHEMA_DIR

from agent_subprocess import _models


def schema(name: str, pointer: str) -> dict:
    node = json.loads((SCHEMA_DIR / f"{name}.schema.json").read_text("utf-8"))
    for part in pointer.split("/"):
        node = node[part]
    return node


# Each Literal type of the public models and the enums that list its values.
LITERALS = {
    "Provider": [("common", "$defs/provider")],
    "AuthStatus": [("common", "$defs/provider_info/properties/auth_status")],
    "AuthSource": [("common", "$defs/auth_source")],
    "UsageStatus": [("common", "$defs/provider_info/properties/usage_status")],
    "RateLimitKind": [("common", "$defs/rate_limit_window/properties/kind")],
    "Permission": [("feature-status", "$defs/run_query/properties/permissions")],
    "SessionMode": [("run", "properties/session")],
    "RunStatus": [("common", "$defs/run_status")],
    "EventKind": [("common", "$defs/event_kind")],
    "ReportFieldType": [("run", "properties/reports/properties/reports/items/properties/fields/additionalProperties")],
}


class SchemaValuesTest(unittest.TestCase):
    def test_literal_types_list_the_schema_values(self):
        for name, places in LITERALS.items():
            values = [value for place in places for value in schema(*place)["enum"]]
            if name == "EventKind":
                values.append("finished")  # the SDK's own closing event
            with self.subTest(name):
                self.assertEqual(sorted(get_args(getattr(_models, name))), sorted(values))

    def test_setting_defaults_are_the_schema_defaults(self):
        for kind, selection in ((_models.RunRequest, "selection"), (_models.SessionRequest, "chat_selection")):
            settings = schema("check", f"$defs/{selection}/properties")
            for member in dataclasses.fields(kind):
                if member.default is dataclasses.MISSING or member.name not in settings:
                    continue
                default = settings[member.name]["default"]
                if isinstance(default, dict):
                    default = tuple(default["$tuple"])
                with self.subTest(kind=kind.__name__, setting=member.name):
                    self.assertEqual((type(member.default), member.default), (type(default), default))


if __name__ == "__main__":
    unittest.main()
