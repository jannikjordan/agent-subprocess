import contextlib
import io
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts" / "ci"
sys.path.insert(0, str(SCRIPTS))
import run_python_tests  # noqa: E402

PASS = """
    import unittest

    class Passing(unittest.TestCase):
        def test_one(self):
            pass

        @unittest.skip("never")
        def test_two(self):
            pass
"""


def module(body: str) -> str:
    """A test module with one test that runs `body`."""
    return f"import os, unittest\nclass One(unittest.TestCase):\n    def test_one(self):\n        {body}\n"


class RunTest(unittest.TestCase):
    """The runner over tiny synthetic suites."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def run_suite(self, modules: dict[str, str], **options) -> tuple[int, str]:
        """Write `modules` into a suite, run it and return the exit code and the output."""
        suite = self.root / "suite"
        suite.mkdir(exist_ok=True)
        for name, source in modules.items():
            (suite / name).write_text(textwrap.dedent(source), "utf-8")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = run_python_tests.run(self.root, ("suite",), options.pop("jobs", 2), **options)
        return code, output.getvalue()

    def test_passing_modules_report_their_counts(self):
        code, output = self.run_suite({"test_a.py": PASS, "test_b.py": PASS})
        self.assertEqual(code, 0, output)
        self.assertIn("ok suite/test_a.py: 2 tests, 1 skipped", output)
        self.assertIn("OK: 2 modules, 0 failed, ran 4 of 4 tests, 2 skipped", output)
        self.assertNotIn("test_one", output, "a passing module's output was printed")

    def test_a_broken_module_fails_the_run_with_its_output(self):
        for name, source, problem, evidence in (
            ("a failing test", module("self.fail('broken here')"), "exit code 1", "broken here"),
            ("an import error", "import no_such_module\n", "exit code 1", "no_such_module"),
            ("a crash", module("os._exit(3)"), "exit code 3", "test_one"),
            ("a silent exit", module("os._exit(0)"), "ended without a test report", "test_one"),
        ):
            with self.subTest(name):
                code, output = self.run_suite({"test_a.py": PASS, "test_broken.py": source})
                self.assertEqual(code, 1, output)
                self.assertIn(f"suite/test_broken.py: {problem}", output)
                self.assertIn(evidence, output)
                self.assertIn("FAILED: 2 modules, 1 failed", output)

    def test_a_hung_module_fails_at_the_time_limit(self):
        code, output = self.run_suite({"test_hang.py": module("__import__('time').sleep(60)")}, timeout=2)
        self.assertEqual(code, 1, output)
        self.assertIn("no end within 2 seconds", output)

    def test_a_count_other_than_discovery_finds_fails(self):
        counts = {"suite/test_a.py": 3}
        with patch.object(run_python_tests, "discover", return_value=counts):
            code, output = self.run_suite({"test_a.py": PASS})
        self.assertEqual(code, 1, output)
        self.assertIn("ran 2 of 3 tests", output)

    def test_discovery_that_the_modules_do_not_add_up_to_fails(self):
        package = self.root / "suite" / "nested"
        package.mkdir(parents=True)
        (package / "__init__.py").write_text("", "utf-8")
        (package / "test_deep.py").write_text(textwrap.dedent(PASS), "utf-8")
        with self.assertRaisesRegex(RuntimeError, "discovery finds 4 tests, its modules hold 2"):
            self.run_suite({"test_a.py": PASS})

    def test_a_suite_without_modules_fails(self):
        self.assertEqual(self.run_suite({})[0], 1)

    def test_modules_that_run_alone_end_before_the_others_start(self):
        # Each module appends its name at its start and end.
        record = """
            import time, unittest
            from pathlib import Path

            def note(word):
                with open(Path(__file__).parent / "order", "a", encoding="utf-8") as order:
                    order.write(f"{Path(__file__).stem} {word}\\n")

            class One(unittest.TestCase):
                def test_one(self):
                    note("start")
                    time.sleep(0.5)
                    note("end")
        """
        modules = dict.fromkeys(("test_a.py", "test_b.py", "test_z.py"), record)
        code, output = self.run_suite(modules, jobs=3, alone={"suite/test_z.py": "shares a file"})
        self.assertEqual(code, 0, output)
        order = (self.root / "suite" / "order").read_text("utf-8").splitlines()
        self.assertEqual(order[:2], ["test_z start", "test_z end"])
        self.assertEqual(len(order), 6)

    def test_the_default_jobs_follow_the_platform_and_the_cpu_count(self):
        for platform, cpus, jobs in (
            ("win32", 8, 2), ("darwin", 8, 3), ("linux", 8, 4), ("linux", 2, 2), ("win32", None, 1),
        ):  # fmt: skip
            with (
                self.subTest(platform=platform, cpus=cpus),
                patch.object(run_python_tests.sys, "platform", platform),
                patch.object(run_python_tests.os, "cpu_count", return_value=cpus),
            ):
                self.assertEqual(run_python_tests.default_jobs(), jobs)

    def test_every_alone_module_exists(self):
        for name, reason in run_python_tests.ALONE.items():
            self.assertTrue((run_python_tests.ROOT / name).is_file(), name)
            self.assertTrue(reason)


if __name__ == "__main__":
    unittest.main()
