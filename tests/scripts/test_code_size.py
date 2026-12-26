"""The size check reports every exception that no longer matches the code."""

import json
import tempfile
import textwrap
import unittest
from pathlib import Path

from scripts.checks import code_size

SDK = "src/sdks/python/src/agent_subprocess/module.py"
CORE = "src/core/crates/core/src"


def function(name: str, lines: int) -> str:
    return f"def {name}():\n" + "    pass\n" * (lines - 1)


def rust_function(name: str, lines: int) -> str:
    return f"fn {name}() {{\n" + "    step();\n" * (lines - 2) + "}\n"


class CodeSizeTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def write(self, name: str, text: str):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def problems(self, python=None, rust=None) -> list[str]:
        for language, listed in (("python", python), ("rust", rust)):
            self.write(f"lists/code_size_{language}.json", json.dumps(listed or {"files": {}, "functions": {}}))
        return code_size.check(self.root, self.root / "lists")

    def test_the_repository_matches_its_lists(self):
        self.assertEqual(code_size.check(code_size.ROOT, Path(code_size.__file__).parent), [])

    def test_the_limits_themselves_pass(self):
        self.write(SDK, function("full", 100) + "x = 1\n" * 500)
        self.assertEqual(self.problems(), [])

    def test_a_long_file_and_a_long_function_are_reported(self):
        self.write(SDK, function("grown", 101) + "x = 1\n" * 500)
        self.write(f"{CORE}/lib.rs", rust_function("grown", 101) + "const X: u8 = 1;\n" * 500)
        self.assertEqual(self.problems(), [
            f"{SDK}: 601 lines, the limit is 600",
            "grown: 101 lines, the limit is 100",
            f"{CORE}/lib.rs: 601 lines, the limit is 600",
            "grown: 101 lines, the limit is 100",
        ])

    def test_an_entry_that_is_too_low_too_high_or_unknown_is_reported(self):
        self.write(SDK, function("grown", 120) + function("shrunk", 110) + function("fixed", 90))
        listed = {"files": {"gone.py": 700}, "functions": {"grown": [119], "shrunk": [111], "fixed": [105]}}
        self.assertEqual(self.problems(python=listed), [
            "gone.py: listed with 700 lines but not over the limit, remove the entry",
            "fixed: listed with 105 lines but not over the limit, remove the entry",
            "grown: grew from 119 to 120 lines",
            "shrunk: shrank from 111 to 110 lines, lower the entry",
        ])

    def test_a_move_keeps_a_function_entry_and_a_split_replaces_entries(self):
        listed = {"files": {SDK: 700}, "functions": {"long": [150]}}
        self.write(SDK, function("long", 150) + "x = 1\n" * 550)
        self.assertEqual(self.problems(python=listed), [])
        (self.root / SDK).unlink()
        self.write("scripts/moved.py", function("long", 150))
        self.write("scripts/rest.py", "x = 1\n" * 550)
        self.assertEqual(self.problems(python=listed), [
            f"{SDK}: listed with 700 lines but not over the limit, remove the entry",
        ])
        self.write("scripts/moved.py", function("first", 80) + function("second", 101))
        self.assertEqual(self.problems(python={"files": {}, "functions": {"long": [150]}}), [
            "long: listed with 150 lines but not over the limit, remove the entry",
            "second: 101 lines, the limit is 100",
        ])

    def test_functions_are_named_by_their_scope_not_their_file(self):
        self.write(SDK, "class A:\n" + textwrap.indent(function("run", 101), "    "))
        self.write(f"{CORE}/lib.rs", "impl<F: Fn() -> u8> Trait for Box<F> {\n" + rust_function("run", 101) + "}\n")
        self.assertEqual(self.problems(), [
            "A.run: 101 lines, the limit is 100",
            "Box::run: 101 lines, the limit is 100",
        ])

    def test_test_code_and_generated_files_are_not_counted(self):
        long = rust_function("long", 700)
        self.write("tests/live/test_live.py", function("long", 700))
        self.write(SDK, '"""Generated. Do not edit."""\n' + function("long", 700))
        self.write(f"{CORE}/table.rs", "//! Do not edit.\n" + long)
        self.write(f"{CORE}/lib.rs", f"""#[cfg(test)]
#[path = "lib/outer.rs"]
mod outer;

#[cfg(test)]
pub(crate) fn fixture<T>() -> Result<T, ()> {{
{long}}}

#[cfg(test)]
mod tests {{
{long}}}
""")
        self.write(f"{CORE}/lib/outer.rs", '#[path = "inner.rs"]\nmod inner;\n' + long)
        self.write(f"{CORE}/lib/inner.rs", long)
        self.assertEqual(self.problems(), [])

    def test_braces_in_comments_and_literals_do_not_end_a_function(self):
        quoted = 'fn quoted<\'a>() {\n    let _ = (\'{\', \'\\\'\', "}", r#"}"#); // }\n    /* /* } */ } */\n'
        self.write(f"{CORE}/lib.rs", quoted + "    step();\n" * 100 + "}\n")
        self.assertEqual(self.problems(), ["quoted: 104 lines, the limit is 100"])

    def test_a_python_script_without_suffix_is_counted(self):
        self.write("tests/live/live-run", "#!/usr/bin/env python3\n" + "x = 1\n" * 600)
        self.write("tests/live/notes", "x\n" * 700)
        self.assertEqual(self.problems(), ["tests/live/live-run: 601 lines, the limit is 600"])


if __name__ == "__main__":
    unittest.main()
