"""Check that the generator refuses invalid authentication transport facts."""

import copy
import unittest

from scripts.checks import gen_protocol_tables as generator
from scripts.checks.gen_protocol_tables import python_writer


class TransportFactsTest(unittest.TestCase):
    def assert_refused(self, facts, message):
        def load(name):
            schema = generator.load(name)
            return {**schema, "x-auth-transport": facts} if name == "auth" else schema

        with self.assertRaisesRegex(ValueError, message):
            generator.host_tables._transport_facts(load)

    def test_missing_and_unknown_keys(self):
        facts = generator.load("auth")["x-auth-transport"]
        for key in facts:
            with self.subTest(key=key):
                self.assert_refused({k: v for k, v in facts.items() if k != key}, "must contain exactly")
        self.assert_refused({**facts, "unknown": True}, "must contain exactly")

    def test_transport_flags_must_be_booleans(self):
        facts = generator.load("auth")["x-auth-transport"]
        for key in ("kill_core_at_expiry", "trace_frames"):
            for value in (0, 1, "false", None):
                with self.subTest(key=key, value=value):
                    self.assert_refused({**facts, key: value}, f"{key} must be a boolean")

    def test_cleanup_routes_must_be_nonempty_unique_known_pairs(self):
        facts = generator.load("auth")["x-auth-transport"]
        route = facts["unverifiable_cleanup_routes"][0]
        for routes, message in (
            ([], "nonempty list"),
            (None, "nonempty list"),
            ([route, route], "duplicate route"),
            ([["unknown", route[1]]], "unknown route"),
            ([[route[0], "unknown"]], "unknown route"),
            ([[route[0]]], "unknown route"),
            (["gui"], "unknown route"),
        ):
            with self.subTest(routes=routes):
                self.assert_refused({**facts, "unverifiable_cleanup_routes": routes}, message)


def changed(name, change):
    """The schema reader with `change` applied to a copy of one schema."""
    def load(wanted):
        schema = copy.deepcopy(generator.load(wanted))
        if wanted == name:
            change(schema)
        return schema

    return load


def chat_selection(schema):
    return schema["$defs"]["chat_selection"]


class SdkTableFactsTest(unittest.TestCase):
    def test_refused_facts(self):
        cases = [(python_writer.opt_in_lines, name, change) for name, change in (
            ("run", lambda s: s.update({"x-sdk-opt-ins": []})),
            ("run", lambda s: s["x-sdk-opt-ins"].append("run_usage")),
            ("run", lambda s: s.update({"x-sdk-opt-ins": ["provider"]})),
            ("run", lambda s: s["required"].append("run_usage")),
            ("run", lambda s: s["properties"].update(run_usage={"const": 1})),
            ("run", lambda s: s["properties"].update(run_usage={"type": "boolean", "const": False})),
            ("run", lambda s: s["properties"].update(run_usage={"type": "boolean", "enum": [False]})),
            ("list-providers", lambda s: s.update({"x-sdk-opt-ins": {"run": ["windows_install"]}})),
        )] + [(python_writer.chat_request_lines, name, change) for name, change in (
            ("check", lambda s: chat_selection(s)["x-left-out-while-unset"].append("sub_agents")),
            ("check", lambda s: chat_selection(s).update({"x-left-out-while-unset": ["session"]})),
            ("check", lambda s: chat_selection(s)["properties"]["session"].update(default="other")),
        )] + [(python_writer.policy_reply_lines, "session-command",
               lambda s: s["x-policy-reply"].update(message="")),
              (python_writer.policy_reply_lines, "session-command",
               lambda s: s["x-policy-reply"].update(message=1)),
              (generator.host_tables.event_kinds, "auth-event",
               lambda s: s["x-sign-in-kinds"].update(browser="device_challenge")),
              (generator.host_tables.event_kinds, "auth-event",
               lambda s: s["x-sign-in-kinds"].update(gui="unknown"))]
        for number, (table, name, change) in enumerate(cases):
            with self.subTest(number=number, schema=name), self.assertRaises(ValueError):
                table(changed(name, change))
