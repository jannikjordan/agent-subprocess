"""Check that the generator refuses invalid authentication transport facts."""

import unittest

from scripts.checks import gen_protocol_tables as generator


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
