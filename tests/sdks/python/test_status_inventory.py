"""`feature_status` of an inventory whose core or system is not the current one,
and of a `ProviderInfo` no core made."""

import unittest

from _binaries import real_core
from agent_subprocess import ProviderInfo


class HandBuiltTest(unittest.TestCase):
    """No core made the value, so no core advertised anything for it."""

    @classmethod
    def setUpClass(cls):
        real_core()

    def test_a_run_question_names_the_feature_a_worker_must_advertise(self):
        for operation, provider, feature, advertised in (
                ("run", "codex", "user_cli", "run_user_cli"),
                ("interactive", "claude", "text", "interactive")):
            with self.subTest(operation=operation):
                rows = {row.name: row for row in ProviderInfo(provider).feature_status(
                    operation=operation, permissions="user_cli")}
                self.assertFalse(rows[feature].available)
                self.assertIn(f"needs a worker advertising {advertised}.", rows[feature].message)


if __name__ == "__main__":
    unittest.main()
