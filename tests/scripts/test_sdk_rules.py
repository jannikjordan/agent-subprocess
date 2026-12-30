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

    def test_a_table_that_answers_is_no_decision(self):
        words = sdk_rules.vocabulary()
        text = """found = (provider, method) in tables.AUTH_TERMINAL_ROUTES
if url not in tables.INSTALL_SETUP_PAGES[provider]: pass
if kind in tables.AUTH_EVENT_KINDS[method]: pass
if operation not in tuple(tables.INVENTORY_OPERATIONS): pass
"""
        self.assertEqual(sdk_rules.python_lines(text, words), set())

    def test_only_a_collection_read_by_the_sdks_own_value_answers(self):
        words = sdk_rules.vocabulary()
        for decision in (
            'if permissions in (tables.APP_TOOLS_PERMISSION,): pass',
            'if permissions in tables.APP_TOOLS_PERMISSION: pass',
            'if permissions == tables.APP_TOOLS_PERMISSION: pass',
            'if tables.APP_TOOLS_PERMISSION in tables.AUTH_TERMINAL_ROUTES: pass',
            'if "claude" in tables.AUTH_TERMINAL_ROUTES: pass',
            'if url in tables.INSTALL_SETUP_PAGES["claude"]: pass',
            'if url in tables.INSTALL_SOURCES[provider][0]: pass',
            'if kind in tables.AUTH_EVENT_KINDS["gui"]: pass',
            'if name in tables.INVENTORY_OPT_INS.get(operation, tables.DISCOVERY_FEATURES): pass',
            'if kind in tables.AUTH_EVENT_KINDS.get(method, ("gui",)): pass',
            'if kind in tables.AUTH_EVENT_KINDS.get(method, tables.APP_TOOLS_PERMISSION): pass',
            'if url in (None, tables.INSTALL_SOURCES[provider][1]): pass',
            'if tables.AUTH_TERMINAL_ROUTES: pass',
            'from .. import _protocol_tables as _tables\nif permissions in (_tables.APP_TOOLS_PERMISSION,): pass',
            'from . import _protocol_tables as other\nif provider == other.APP_TOOLS_PERMISSION: pass',
            'from .._protocol_tables import APP_TOOLS_PERMISSION as APP\nif permissions in (APP,): pass',
        ):
            with self.subTest(decision):
                self.assertEqual(sdk_rules.python_lines(decision, words), {decision.count("\n") + 1})

    def test_policies_features_and_imported_constants(self):
        words = sdk_rules.vocabulary()
        for text in ('if policy == "auto_deny": pass', 'if name == "output_schema": pass',
                     'if "interrupt" in wanted: pass',
                     'from .._protocol_tables import CUTOFF_PROVIDER as CUT\nif provider == CUT: pass'):
            with self.subTest(text), patch.object(sdk_rules, "constants", return_value={"CUTOFF_PROVIDER": {"claude"}}):
                self.assertEqual(sdk_rules.python_lines(text, words), {text.count("\n") + 1})
        text = "from .._protocol_tables import PROVIDERS\nif value not in PROVIDERS: pass"
        self.assertEqual(sdk_rules.python_lines(text, words), set())

    def test_generated_csharp_names(self):
        words = sdk_rules.vocabulary()
        self.assertEqual(sdk_rules.brace_lines("if (method == AuthMethods.Gui) {}", words), {1})

    def test_an_event_kind_or_a_member_name_is_no_decision(self):
        words = sdk_rules.vocabulary()
        text = """if kind == "usage": pass
if frame["kind"] == "sub_agents": pass
if frame["text"] is None: pass
if frame.keys() & {"text", "usage"}: pass
"""
        self.assertEqual(sdk_rules.python_lines(text, words), set())
        self.assertEqual(sdk_rules.brace_lines('if (kind == "sub_agents") {}', words), set())

    def test_only_a_frame_member_read_is_exempt_from_subscripts(self):
        words = sdk_rules.vocabulary()
        self.assertEqual(sdk_rules.python_lines('if support["codex"]: pass', words), {1})
        self.assertEqual(sdk_rules.python_lines('if frame["data"]["sub_agents"]: pass', words), set())
        self.assertEqual(sdk_rules.python_lines('if frame.get("kind") == "sub_agents": pass', words), set())

    def test_a_value_compared_with_a_read_member_is_a_decision(self):
        words = sdk_rules.vocabulary()
        self.assertEqual(sdk_rules.python_lines('if error["code"] == "browser": pass', words), {1})

    def test_brace_languages(self):
        words = sdk_rules.vocabulary()
        for text in (
            'if (provider == "codex") {}\nif (features.Contains("image_input")) {}\ncase "claude": break;\nvar m = { ["codex"] = 1 };',
            'if (provider === "codex") {}\nif (features.includes("image_input")) {}\ncase "claude": break;\nconst m = { "codex": 1 };',
        ):
            self.assertEqual(sdk_rules.brace_lines(text, words), {1, 2, 3, 4})
        self.assertEqual(sdk_rules.brace_lines('type Provider = "codex" | "claude";\nconst P = "codex";\nsend("codex");', words), set())

    def test_planted_limits(self):
        python = """_MOST = 64 * 1024
if len(value) > _MOST: pass
if not 0 < count <= 4: pass
if len(value) > MAX_PROMPT_BYTES or index > 1: pass
"""
        self.assertEqual(sdk_rules.python_limits(python), {2, 3})
        for text in ("if (value.Length > 4) {}", "if (value.length >= 1_048_576) {}", "if (64 < count) {}"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_limits(text), {1})
        self.assertEqual(sdk_rules.brace_limits("Func<int> f = x => 4; if (count > 0 && a << 8 != 0) {}"), set())

    def test_planted_texts(self):
        python = """raise ValueError("Attach at most four images.")
raise _bad_request(f"The {name} is too long.")
return RunError("core_error", "The core stopped early.")
raise ValueError(tables.INPUT_MESSAGES["image_count"])
log("Not an error text.")
"""
        self.assertEqual(sdk_rules.python_texts(python), {1, 2, 3})
        for text in ('throw new ArgumentException("Attach at most four images.");',
                     'throw new Error(`Attach at most ${count} images.`);'):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_texts(text), {1})
        self.assertEqual(sdk_rules.brace_texts('throw new ArgumentNullException(nameof(value));'), set())

    def test_each_way_to_write_a_python_limit(self):
        for text in ("LIMIT: int = 4\nif n > LIMIT: pass", "if n > 2 ** 20: pass", "if n > 1 << 20: pass",
                     "if n < -308: pass", "check(v, maximum=64)", "check(v, byte_limit=1024)"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.python_limits(text), {text.count("\n") + 1})

    def test_python_numbers_that_are_no_limit(self):
        for text in ("if n > -1: pass", "if n == 64: pass", "check(v, maximum=1)", "wait(seconds=30)",
                     "check(v, maximum=tables.MAX_PROMPT_BYTES)", "LIMIT: int\nif n > LIMIT: pass"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.python_limits(text), set())

    def test_each_way_to_word_a_python_error(self):
        for text in ('_TEXT = "Too many values."\nraise ValueError(_TEXT)',
                     'raise ValueError("{} invalid".format(name))', 'raise ValueError(f"{name} invalid")',
                     '_TEXT: str = "Too many {0}."\nraise ValueError(_TEXT.format(n))'):
            with self.subTest(text):
                self.assertEqual(sdk_rules.python_texts(text), {text.count("\n") + 1})

    def test_python_values_that_are_no_text(self):
        for text in ('raise ValueError(f"{name}.{part}")', 'raise ValueError(f"trust_{reason}")',
                     'raise ValueError("{}:{}".format(a, b))', '_CODE = "core_error"\nraise RunError(_CODE)',
                     'raise ValueError(tables.MESSAGES["a b"].format(name=name))'):
            with self.subTest(text):
                self.assertEqual(sdk_rules.python_texts(text), set())

    def test_a_constant_of_another_sdk_module_counts_and_a_generated_one_not(self):
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory) / "src/sdks/python/p"
            (package / "sub").mkdir(parents=True)
            (package / "_bounds.py").write_text('MOST = 4096\nTEXT = "Too many values."\n')
            (package / "_tables.py").write_text('"""Do not edit."""\nMOST = 4096\n')
            text = ("from .._bounds import MOST as CAP, TEXT\nfrom .._tables import MOST\n"
                    "if n > CAP: raise ValueError(TEXT)\nif n > MOST: pass\n")
            self.assertEqual(sdk_rules.python_limits(text, package / "sub/a.py"), {3})
            self.assertEqual(sdk_rules.python_texts(text, package / "sub/a.py"), {3})

    def test_named_constants_of_the_brace_languages(self):
        for text in ("const int Limit = 4;\nif (n > Limit) {}", "static readonly long Most = 1 << 20;\nif (Most < n) {}",
                     "const LIMIT: number = 1_048_576;\nif (n >= LIMIT) {}"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_limits(text), {2})
        for text in ('const Text = "Too many values.";\nthrow new ArgumentException(Text);',
                     "const TEXT = 'Too many values.';\nthrow new Error(TEXT);"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_texts(text), {2})

    def test_strings_and_comments_of_the_brace_languages_are_no_code(self):
        for text in ('var usage = "use n > 4";', "count++; // at most > 4", "Run(); /* n > 4 */",
                     "const int One = 1;\nif (n > One) {}"):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_limits(text), set())
        for text in ('throw new ArgumentNullException(nameof(v)); // "never reached here"',
                     'throw new Error(code); /* "the old text" */', 'Log("never throw this away");'):
            with self.subTest(text):
                self.assertEqual(sdk_rules.brace_texts(text), set())

    def test_every_script_suffix_is_read(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            folder = root / "src/sdks/typescript"
            folder.mkdir(parents=True)
            for suffix in ("js", "mts", "cts"):
                (folder / f"a.{suffix}").write_text("if (n > 9) {}\n")
            self.assertEqual(len(sdk_rules.check(root, {}, "limits")), 3)

    def test_planted_lines_are_found_in_every_language(self):
        files = {"python/a.py": 'if len(v) > 9: raise ValueError("Too many values.")\n',
                 "csharp/A.cs": 'if (v.Length > 9) throw new ArgumentException("Too many values.");\n',
                 "typescript/a.ts": 'if (v.length > 9) throw new Error("Too many values.");\n'}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, text in files.items():
                path = root / "src/sdks" / name
                path.parent.mkdir(parents=True)
                path.write_text(text)
            for kind in ("limits", "texts"):
                with self.subTest(kind):
                    self.assertEqual(len(sdk_rules.check(root, {}, kind)), len(files))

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
