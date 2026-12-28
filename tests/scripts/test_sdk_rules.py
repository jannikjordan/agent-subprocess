"""Exercise SDK decision detection and shrinking exceptions."""

import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

from scripts.checks import sdk_rules


class SdkRulesTest(unittest.TestCase):
    def test_python_decisions_and_non_decisions(self):
        text = '''from typing import Literal
Provider = Literal["codex", "claude"]
PUBLIC = "codex"
def run(provider: Literal["codex"]):
    """Use codex."""
    send("codex")
    if provider == "codex": pass
    if provider in ("codex", "claude"): pass
    match provider:
        case "codex": pass
    return {"codex": 1}
'''
        self.assertEqual(sdk_rules.python_lines(text, sdk_rules.vocabulary()), {7, 8, 10, 11})

    def test_frames_and_transport_are_not_decisions(self):
        text = """query = {"session": session, "native_tools": value}
if kind == "session": pass
if "tool_inventory" in frame: pass
if "image_input" in hello.features: pass
if "image_input" in negotiated: pass
if set(REQUIRED_FEATURES) <= set(features): pass
"""
        self.assertEqual(sdk_rules.python_lines(text, sdk_rules.vocabulary()), set())

    def test_user_cli_permission(self):
        words = sdk_rules.vocabulary()
        self.assertEqual(sdk_rules.python_lines('if permissions == "user_cli": pass', words), {1})
        self.assertEqual(sdk_rules.brace_lines('if (permissions === "user_cli") {}', words), {1})
        self.assertTrue(any("user_cli" in group for group in sdk_rules.groups()))

    def test_generated_constants(self):
        data = {"CUTOFF_PROVIDER": {"claude"}, "AUTH_GUI_ROUTE": {"claude", "gui"},
                "PUBLIC_AUTH_REASONS": {"unavailable"}, "PROVIDERS": {"claude", "codex"}}
        with patch.object(sdk_rules, "constants", return_value=data):
            words = sdk_rules.vocabulary()
            text = 'if provider == tables.CUTOFF_PROVIDER: pass\nif (provider, method) == tables.AUTH_GUI_ROUTE: pass\nif name in tables.PUBLIC_AUTH_REASONS: pass\nif value not in tables.PROVIDERS: pass\nsend(tables.CUTOFF_PROVIDER)'
            self.assertEqual(sdk_rules.python_lines(text, words), {1, 2})
            self.assertEqual(sdk_rules.brace_lines('if (provider === tables.CUTOFF_PROVIDER) {}', words), {1})

    def test_brace_languages(self):
        words = sdk_rules.vocabulary()
        for text in (
            'if (provider == "codex") {}\nif (features.Contains("image_input")) {}\ncase "claude": break;\nvar m = { ["codex"] = 1 };',
            'if (provider === "codex") {}\nif (features.includes("image_input")) {}\ncase "claude": break;\nconst m = { "codex": 1 };',
        ):
            self.assertEqual(sdk_rules.brace_lines(text, words), {1, 2, 3, 4})
        self.assertEqual(sdk_rules.brace_lines('type Provider = "codex" | "claude";\nconst P = "codex";\nsend("codex");', words), set())

    def test_generated_and_stale(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / 'src/sdks/python/a.py'
            path.parent.mkdir(parents=True)
            path.write_text('"""Do not edit."""\nif p == "codex": pass\n')
            self.assertEqual(sdk_rules.found(root, sdk_rules.vocabulary()), {})
            self.assertIn('lower the entry', sdk_rules.check(root, {'src/sdks/python/a.py': 1})[0])


if __name__ == '__main__':
    unittest.main()
