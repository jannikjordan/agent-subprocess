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
        self.write("scripts/small.py", "x = 1\n")
        self.write(f"{CORE}/small.rs", "mod small {}\n")

    def write(self, name: str, text: str):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def problems(self, files=None, functions=None) -> list[str]:
        """Check with one Python list; the Rust list stays empty."""
        for language, listed in (("python", (files or {}, functions or {})), ("rust", ({}, {}))):
            self.write(f"lists/code_size_{language}.json", json.dumps(dict(zip(code_size.LIMITS, listed))))
        return code_size.check(self.root, self.root / "lists")

    def test_the_repository_matches_its_lists(self):
        self.assertEqual(code_size.check(code_size.ROOT, Path(code_size.__file__).parent), [])

    def test_the_limits_themselves_pass(self):
        self.write(SDK, function("full", 100) + "x = 1\n" * 500)
        self.assertEqual(self.problems(), [])

    def test_a_long_file_and_a_long_function_are_reported(self):
        self.write(SDK, "class A:\n" + textwrap.indent(function("grown", 101), "    ") + "x = 1\n" * 499)
        self.write(f"{CORE}/lib.rs", "impl A {\n" + textwrap.indent(rust_function("grown", 101), "    ") + "}\n")
        self.assertEqual(self.problems(), [
            f"{SDK}: 601 lines, the limit is 600",
            "A.grown: 101 lines, the limit is 100",
            "grown: 101 lines, the limit is 100",
        ])

    def test_an_entry_that_is_too_low_too_high_or_unknown_is_reported(self):
        self.write(SDK, function("grown", 120) + function("shrunk", 110) + function("fixed", 90))
        self.assertEqual(self.problems({"gone.py": [700]}, {"grown": [119], "shrunk": [111], "fixed": [105]}), [
            "gone.py: listed with 700 lines but not over the limit, remove the entry",
            "fixed: listed with 105 lines but not over the limit, remove the entry",
            "grown: grew from 119 to 120 lines",
            "shrunk: shrank from 111 to 110 lines, lower the entry",
        ])

    def test_an_entry_of_another_form_is_reported(self):
        self.assertEqual(self.problems({"a.py": 700}, {"gone": []}), [
            "a.py: an entry is a list of line counts",
            "gone: an entry is a list of line counts",
        ])

    def test_a_move_keeps_a_function_entry_and_a_split_replaces_the_file_entry(self):
        self.write(SDK, function("long", 150) + "x = 1\n" * 550)
        self.assertEqual(self.problems({SDK: [700]}, {"long": [150]}), [])
        (self.root / SDK).unlink()
        self.write("scripts/moved.py", function("long", 150))
        self.write("scripts/rest.py", "x = 1\n" * 550)
        self.assertEqual(self.problems({SDK: [700]}, {"long": [150]}), [
            f"{SDK}: listed with 700 lines but not over the limit, remove the entry",
        ])

    def test_a_language_without_sources_fails(self):
        (self.root / CORE / "small.rs").unlink()
        self.assertEqual(self.problems(), [f"no rust sources found below {self.root}"])

    def test_csharp_and_typescript_have_the_same_limits(self):
        body = "        Step();\n" * 98
        method = "    public async Task<int> Grown(\n        int count)\n    {\n" + body + "    }\n"
        self.write("src/sdks/csharp/App/Client.cs", "class Client\n{\n" + method + "}\n")
        self.write("src/sdks/node/src/client.ts", "export function grown(): void {\n" + "  step();\n" * 99 + "}\n"
                   + "const small = (value: number) => value;\n" * 500)
        self.assertEqual(self.problems(), [
            "Grown: 102 lines, the limit is 100",
            "src/sdks/node/src/client.ts: 601 lines, the limit is 600",
            "grown: 101 lines, the limit is 100",
        ])

    def test_typescript_methods_with_an_open_list_count_and_values_do_not(self):
        body = "    step();\n" * 99
        open_list = "  grown(first: string,\n        second: number) {\n" + body + "  }\n"
        arrow = "const spread = (first: string,\n                second: number) => {\n" + body + "};\n"
        value = "const total = (first + second) * 2;\n" + "  add(total,\n      first);\n" * 60
        self.write("src/sdks/node/src/client.ts", "class Client {\n" + open_list + "}\n" + arrow + value)
        found = sorted(problem.split(":")[0] for problem in self.problems())
        self.assertEqual(found, ["grown", "spread"])

    def test_generated_built_and_test_files_of_an_sdk_are_not_counted(self):
        long = "x;\n" * 700
        self.write("src/sdks/csharp/App/Generated/Tables.g.cs", "// <auto-generated>\n// Do not edit.\n" + long)
        for name in ("csharp/App/obj/Info.cs", "node/node_modules/a/index.ts", "node/dist/index.ts",
                     "node/src/client.test.ts", "node/index.d.ts"):
            self.write(f"src/sdks/{name}", long)
        self.assertEqual(self.problems(), [])

    def test_rust_test_code_and_generated_files_are_not_counted(self):
        long = textwrap.indent(rust_function("long", 700), "    ")
        self.write("tests/live/test_live.py", function("long", 700))
        self.write(SDK, '"""Generated. Do not edit."""\n' + function("long", 700))
        self.write(f"{CORE}/table.rs", "//! Do not edit.\n" + long)
        for name in ("tests.rs", "tests/case.rs", "image_tests.rs", "test_cleanup.rs", "run_test.rs"):
            self.write(f"{CORE}/{name}", long)
        self.write(f"{CORE}/lib.rs", f"""#[cfg(test)]
use crate::Thing;
struct A {{
    #[cfg(test)]
    gate: u8,
}}
#[cfg(all(test, unix))]
// why
fn fixture() -> Result<(), ()> {{
{long}}}
#[tokio::test]
async fn case() {{
{long}}}
""" + "const X: u8 = 1;\n" * 596)
        self.assertEqual(self.problems(), [])

    def test_a_test_statement_over_several_lines_ends_at_its_semicolon(self):
        statement = "    #[cfg(test)]\n    let gate = GATE\n        .ok()\n        .flatten();\n\n"
        fields = "#[cfg(test)] gate: u8,\n#[cfg(test)] seen: u8,\n"
        self.write(f"{CORE}/lib.rs", f"{fields}fn main() {{\n{statement}    step();\n}}\n" + "const X: u8 = 1;\n" * 597)
        self.assertEqual(self.problems(), [f"{CORE}/lib.rs: 601 lines, the limit is 600"])

    def test_a_rust_function_with_any_abi_is_measured(self):
        self.write(f"{CORE}/lib.rs", 'unsafe extern "system" ' + rust_function("handler", 101))
        self.assertEqual(self.problems(), ["handler: 101 lines, the limit is 100"])

    def test_a_rust_function_without_a_found_end_is_an_error(self):
        self.write(f"{CORE}/lib.rs", "fn open() {\n    step();\n")
        with self.assertRaisesRegex(ValueError, "lib.rs:1: no end found"):
            self.problems()

    def test_a_python_script_without_suffix_is_counted(self):
        self.write("tests/live/live-run", "#!/usr/bin/env python3\n" + "x = 1\n" * 600)
        self.write("tests/live/notes", "x\n" * 700)
        self.assertEqual(self.problems(), ["tests/live/live-run: 601 lines, the limit is 600"])


if __name__ == "__main__":
    unittest.main()
