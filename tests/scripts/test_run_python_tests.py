import contextlib
import io
import subprocess
import time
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

    def run_suite(self, modules: dict[str, str], *, jobs: int = 2, **options) -> tuple[int, str]:
        """Write `modules` into a new suite, run it and return the exit code and the output.

        A new folder each time: two sources of equal length written within a
        second would share one cached bytecode file.
        """
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        suite = self.root / "suite"
        suite.mkdir()
        for name, source in modules.items():
            (suite / name).parent.mkdir(exist_ok=True)
            (suite / name).write_text(textwrap.dedent(source), "utf-8")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = run_python_tests.run(self.root, ("suite",), jobs, **options)
        return code, output.getvalue()

    def test_passing_modules_report_their_counts(self):
        code, output = self.run_suite({"test_a.py": PASS, "test_b.py": PASS})
        self.assertEqual(code, 0, output)
        self.assertIn("ok suite/test_a.py: 2 tests, 1 skipped", output)
        self.assertIn("OK: 2 modules, 0 failed, ran 4 of 4 tests, 2 skipped", output)
        self.assertNotIn("test_one", output, "a passing module's output was printed")

    def test_a_broken_module_fails_the_run_with_its_output(self):
        forged = "print('Ran 1 test in 0.000s\\n\\nOK', flush=True); os._exit(0)"
        unexpected = module("self.fail()").replace("    def test_one", "    @unittest.expectedFailure\n    def test_one")
        for name, source, problem, evidence in (
            ("a failing test", module("self.fail('broken here')"), "exit code 1", "broken here"),
            ("an unexpected success", unexpected.replace("self.fail()", "pass"), "exit code 1", "unexpected success"),
            ("an import error", "import no_such_module\n", "discovery cannot load it", "no_such_module"),
            ("a module without a test", "import unittest\n", "", "holds no test"),
            ("a crash", module("os._exit(3)"), "exit code 3", "test_one"),
            ("a silent exit", module("os._exit(0)"), "exit code 0", "test_one"),
            ("an exit after the record", module("__import__('atexit').register(os._exit, 0)"), "exit code 0", "test_one"),
            ("a forged report", module(forged), "exit code 0", "Ran 1 test"),
        ):
            with self.subTest(name):
                code, output = self.run_suite({"test_a.py": PASS, "test_broken.py": source})
                self.assertEqual(code, 1, output)
                self.assertIn(f"suite/test_broken.py: {problem}", output)
                self.assertIn(evidence, output)
                self.assertIn("FAILED: 2 modules, 1 failed", output)

    def test_a_test_that_starts_without_finishing_fails(self):
        unfinished = """
            import unittest

            class One(unittest.TestCase):
                def test_one(self):
                    pass

            class Unfinished(unittest.TestSuite):
                def run(self, result, debug=False):
                    for test in self:
                        result.startTest(test)
                    return result

            def load_tests(loader, tests, pattern):
                return Unfinished([One("test_one")])
        """
        code, output = self.run_suite({"test_a.py": unfinished})
        self.assertEqual(code, 1, output)
        self.assertIn("did not finish ['test_a.One.test_one']", output)

    def test_a_record_that_cannot_be_parsed_fails_the_module(self):
        def cut_short(command, root, log, timeout):
            Path(command[-2]).write_text('{"ids": [', "utf-8")
            log.write(b"cut short while writing")
            return run_python_tests.PASSED

        with patch.object(run_python_tests, "run_tree", cut_short):
            code, output = self.run_suite({"test_a.py": PASS})
        self.assertEqual(code, 1, output)
        self.assertIn("suite/test_a.py: ended without a readable test record", output)
        self.assertIn("cut short while writing", output)

    def test_a_module_whose_processes_cannot_be_ended_fails_and_the_others_still_run(self):
        real = run_python_tests.run_tree
        for failure in (
            PermissionError(1, "cannot end process group 7: 8 helper"),
            subprocess.TimeoutExpired("ps", 5),
        ):

            def unkillable(command, root, log, timeout, failure=failure):
                if "test_a.py" not in command:
                    return real(command, root, log, timeout)
                log.write(b"output before the kill")
                raise failure

            with self.subTest(failure=failure), patch.object(run_python_tests, "run_tree", unkillable):
                code, output = self.run_suite({"test_a.py": PASS, "test_b.py": PASS}, jobs=1)
                self.assertEqual(code, 1, output)
                self.assertIn(f"suite/test_a.py: could not run or clean up: {failure}", output)
                self.assertIn("output before the kill", output)
                self.assertIn("ok suite/test_b.py", output)

    def test_a_hung_module_fails_at_the_time_limit_and_takes_its_processes_along(self):
        hang = """
            import subprocess, sys, time, unittest
            from pathlib import Path

            class One(unittest.TestCase):
                def test_one(self):
                    late = Path(__file__).parent / "survived"
                    code = f"import time; time.sleep(8); open({str(late)!r}, 'w').close()"
                    subprocess.Popen([sys.executable, "-c", code])
                    (late.parent / "spawned").touch()
                    time.sleep(60)
        """
        started = time.monotonic()
        code, output = self.run_suite({"test_hang.py": hang}, timeout=5)
        self.assertEqual(code, 1, output)
        self.assertIn("no end within 5 seconds", output)
        self.assertTrue((self.root / "suite" / "spawned").is_file(), output)
        time.sleep(max(0, started + 16 - time.monotonic()))
        self.assertFalse((self.root / "suite" / "survived").exists(), "a child outlived its module")

    def test_tests_other_than_discovery_finds_fail(self):
        found = run_python_tests.discover
        for name, change in (
            ("missing from the run", lambda ids: ids + ["test_a.Passing.test_three"]),
            ("started twice", lambda ids: ids[1:]),
            ("another test", lambda ids: ["test_a.Passing.test_three", *ids[1:]]),
        ):
            def changed(root, suite, change=change):
                modules = found(root, suite)
                for details in modules.values():
                    details["ids"] = change(details["ids"])
                return modules

            with self.subTest(name), patch.object(run_python_tests, "discover", changed):
                code, output = self.run_suite({"test_a.py": PASS})
                self.assertEqual(code, 1, output)
                self.assertIn("suite/test_a.py: did not finish", output)
                self.assertIn("finished beyond discovery", output)

    def test_discovery_that_the_modules_do_not_add_up_to_fails(self):
        modules = {"test_a.py": PASS, "nested/__init__.py": "", "nested/test_deep.py": PASS}
        with self.assertRaisesRegex(RuntimeError, "discovery finds 4 tests, its modules hold 2"):
            self.run_suite(modules)

    def test_an_empty_suite_fails_beside_a_full_one(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        for suite in ("full", "empty"):
            (root / suite).mkdir()
        (root / "full" / "test_a.py").write_text(textwrap.dedent(PASS), "utf-8")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.assertEqual(run_python_tests.run(root, ("full", "empty"), 2), 1)
        self.assertIn("No test module found in empty.", output.getvalue())

    def test_two_modules_run_at_the_same_time(self):
        # Each waits for the other one's mark, which a serial run never shows it.
        meet = """
            import time, unittest
            from pathlib import Path

            class One(unittest.TestCase):
                def test_one(self):
                    folder, me = Path(__file__).parent, Path(__file__).stem
                    (folder / f"{me}.here").touch()
                    other = folder / ("test_b.here" if me == "test_a" else "test_a.here")
                    deadline = time.monotonic() + 60
                    while not other.exists():
                        self.assertLess(time.monotonic(), deadline, "the other module never started")
                        time.sleep(0.05)
        """
        code, output = self.run_suite({"test_a.py": meet, "test_b.py": meet})
        self.assertEqual(code, 0, output)

    def test_modules_that_run_alone_go_first_one_by_one_in_their_declared_order(self):
        # A file per mark: appends of two processes to one file lose lines on Windows.
        def marking(*before: str) -> str:
            return f"""
                import unittest
                from pathlib import Path

                class One(unittest.TestCase):
                    def test_one(self):
                        folder = Path(__file__).parent
                        self.assertEqual(sorted(path.stem for path in folder.glob("*.done")), {sorted(before)!r})
                        (folder / f"{{Path(__file__).stem}}.done").touch()
            """

        modules = {
            "test_z.py": marking(),
            "test_y.py": marking("test_z"),
            "test_a.py": marking("test_y", "test_z"),
        }
        code, output = self.run_suite(modules, alone={"suite/test_z.py": "first", "suite/test_y.py": "second"})
        self.assertEqual(code, 0, output)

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
        self.assertEqual(next(iter(run_python_tests.ALONE)), "tests/scripts/test_binaries.py")


if __name__ == "__main__":
    unittest.main()
