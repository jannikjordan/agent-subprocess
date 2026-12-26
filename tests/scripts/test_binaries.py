import asyncio
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

SDK_TESTS = Path(__file__).resolve().parents[1] / "sdks" / "python"
sys.path.insert(0, str(SDK_TESTS))
import _binaries  # noqa: E402
import agent_subprocess  # noqa: E402
import _case_outcomes  # noqa: E402
from _case_outcomes import FEATURE_SKIPPED, FIXTURE_SKIPPED, HOST_EXCLUDED, SCOPE_PENDING  # noqa: E402

SCRIPT = SDK_TESTS / "_binaries.py"
FIXTURE_VARIABLES = tuple(_binaries.FIXTURES)


class FixtureExportTest(unittest.TestCase):
    """`_binaries.py` exports the fixtures CI runs the SDK suites with."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def run_script(self, *arguments: str, **env: str) -> tuple[str, str]:
        """Run the command line; return its stdout and what it exported."""
        exports = self.root / "github-env"
        exports.write_text("", "utf-8")
        base = {
            key: value
            for key, value in os.environ.items()
            if key not in (*FIXTURE_VARIABLES, _binaries.MANIFEST_VARIABLE)
        }
        run = subprocess.run(
            [sys.executable, str(SCRIPT), *arguments],
            env={**base, "GITHUB_ENV": str(exports), **env},
            capture_output=True, text=True, check=False,
        )  # fmt: skip
        self.assertEqual(run.returncode, 0, run.stderr)
        return run.stdout, exports.read_text("utf-8")

    def test_debug_core_prints_and_exports_only_the_core(self):
        core = self.root / "core"
        core.write_bytes(b"core")
        stdout, exports = self.run_script(
            "debug-core", "--github-env", **{_binaries.DEBUG_CORE_VARIABLE: str(core)}
        )
        self.assertEqual(stdout, f"{core.resolve()}\n")
        self.assertEqual(exports, f"{_binaries.DEBUG_CORE_VARIABLE}={core.resolve()}\n")

    @unittest.skipIf(shutil.which("cargo") is None, "fixtures builds with cargo")
    def test_fixtures_exports_three_binaries_and_their_identity(self):
        stdout, exports = self.run_script("fixtures", "--github-env")
        printed = dict(line.split("=", 1) for line in stdout.splitlines())
        self.assertEqual(list(printed), list(FIXTURE_VARIABLES))
        exported = dict(line.split("=", 1) for line in exports.splitlines())
        self.assertEqual(list(exported), [*FIXTURE_VARIABLES, _binaries.MANIFEST_VARIABLE])
        manifest = json.loads(Path(exported[_binaries.MANIFEST_VARIABLE]).read_text("utf-8"))
        self.assertEqual(list(manifest), list(FIXTURE_VARIABLES))
        for variable, path in printed.items():
            with self.subTest(variable=variable):
                binary = Path(path)
                self.assertTrue(binary.is_absolute() and binary.is_file())
                self.assertEqual(exported[variable], path)
                self.assertEqual(manifest[variable]["path"], path)
                self.assertEqual(manifest[variable]["sha256"], _binaries.sha256(binary))
        self.assertIs(manifest[_binaries.DEBUG_CORE_VARIABLE]["debug_assertions"], True)

    def test_a_published_fixture_survives_the_next_build(self):
        for name in ("fake-cli", "agent-subprocess-core.exe"):
            with self.subTest(name=name):
                built = self.root / "target" / "debug" / name
                built.parent.mkdir(parents=True, exist_ok=True)
                built.write_bytes(b"with the feature")
                fixture = _binaries._publish(built)
                self.assertEqual(fixture, self.root.resolve() / "target" / "fixtures" / name)
                built.write_bytes(b"plain")
                self.assertEqual(fixture.read_bytes(), b"with the feature")
                self.assertEqual(_binaries._publish(built), fixture)
                self.assertEqual(fixture.read_bytes(), b"plain")
                with patch.object(shutil, "copy2") as copy:
                    _binaries._publish(built)
                copy.assert_not_called()
        self.assertEqual(len(list(fixture.parent.iterdir())), 2, "a stage was left behind")


class SchemaFixturesTest(unittest.TestCase):
    """A core without the schema-fixtures feature stops its tests with one message."""

    def require(self, *reasons: str) -> int:
        """Run the check against a core that gives `reasons`; return the number of requests."""
        async def inspect(client, provider, folder, **options):
            self.assertFalse(folder.exists())
            result = SimpleNamespace(code="error", reason=next(replies))
            requests.append(client._executables[provider])
            raise agent_subprocess.WorkspaceTrustError(result)

        replies, requests = iter(reasons), []
        with (
            patch.object(_binaries, "EXPECT_CORE", False),
            patch.object(_binaries, "debug_core", return_value=Path(sys.executable)),
            patch.object(agent_subprocess.Client, "inspect_workspace_trust", inspect),
        ):
            _binaries.require_schema_fixtures()
        return len(requests)

    def test_a_core_without_the_feature_names_the_build_command(self):
        with self.assertRaisesRegex(RuntimeError, r"schema-fixtures.*_binaries\.py fixtures.*CORE_PATH"):
            self.require("workspace_trust_unqualified", "workspace_trust_path")

    def test_other_outcomes_leave_the_verdict_to_the_tests(self):
        self.assertEqual(self.require("workspace_trust_path"), 1)
        self.assertEqual(self.require("workspace_trust_unqualified", "workspace_trust_unqualified"), 2)

    def test_the_release_smoke_needs_no_debug_core(self):
        with patch.object(_binaries, "EXPECT_CORE", True), patch.object(_binaries, "debug_core") as core:
            _binaries.require_schema_fixtures()
        core.assert_not_called()


class FixtureModeTest(unittest.TestCase):
    """Required mode never builds or skips; optional mode skips with the variable to set."""

    def setUp(self):
        environment = patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        for variable in FIXTURE_VARIABLES:
            os.environ.pop(variable, None)
        cache = patch.dict(_binaries._built, clear=True)
        cache.start()
        self.addCleanup(cache.stop)

    def test_required_mode_fails_on_a_missing_or_relative_fixture(self):
        with patch.object(_binaries, "REQUIRED", True), patch.object(_binaries, "_build") as build:
            with self.assertRaisesRegex(RuntimeError, f"set {_binaries.FAKE_CLI_VARIABLE}"):
                _binaries.fake_cli()
            os.environ[_binaries.FAKE_CORE_VARIABLE] = "relative/fake-core"
            with self.assertRaisesRegex(RuntimeError, "existing absolute file"):
                _binaries.fake_core()
        build.assert_not_called()

    def test_required_mode_ignores_a_cached_build(self):
        _binaries._built["fake-cli"] = Path(sys.executable)
        with patch.object(_binaries, "REQUIRED", True), self.assertRaisesRegex(RuntimeError, "set"):
            _binaries.fake_cli()

    def test_required_mode_checks_every_fixture_before_any_case(self):
        existing = Path(sys.executable).resolve()
        with patch.object(_binaries, "REQUIRED", True):
            for variable in FIXTURE_VARIABLES:
                for value in (None, "relative/binary"):
                    environment = dict.fromkeys(FIXTURE_VARIABLES, str(existing))
                    environment.pop(variable)
                    if value:
                        environment[variable] = value
                    with self.subTest(variable=variable, value=value), patch.dict(os.environ, environment):
                        with self.assertRaisesRegex(RuntimeError, variable):
                            _binaries.require_fixtures()
            # The release smoke runs the wheel's core: only the fakes are variables.
            fakes = {_binaries.FAKE_CLI_VARIABLE: str(existing), _binaries.FAKE_CORE_VARIABLE: str(existing)}
            with patch.dict(os.environ, fakes), patch.object(_binaries, "EXPECT_CORE", True):
                _binaries.require_fixtures()

    def test_a_runner_does_not_load_without_its_fixtures(self):
        existing = str(Path(sys.executable).resolve())
        base = {key: value for key, value in os.environ.items() if key not in FIXTURE_VARIABLES}
        base.update(AGENT_SUBPROCESS_REQUIRE_CASES="1", AGENT_SUBPROCESS_EXPECT_CORE="0")
        for variable in FIXTURE_VARIABLES:
            for value in ("", "relative/binary"):
                environment = {**base, **dict.fromkeys(FIXTURE_VARIABLES, existing), variable: value}
                with self.subTest(variable=variable, value=value):
                    run = subprocess.run(
                        [sys.executable, "-c", "import _case_outcomes"],
                        cwd=SDK_TESTS, env=environment, capture_output=True, text=True, check=False,
                    )  # fmt: skip
                    self.assertNotEqual(run.returncode, 0)
                    self.assertIn(variable, run.stderr)

    def test_optional_mode_skips_a_missing_fixture_naming_its_variable(self):
        with (
            patch.object(_binaries, "REQUIRED", False),
            patch.object(_binaries.shutil, "which", return_value=None),
        ):
            with self.assertRaisesRegex(
                _binaries.FixtureMissing, f"set {_binaries.FAKE_CLI_VARIABLE} or install Rust"
            ):
                _binaries.fake_cli()
        self.assertTrue(issubclass(_binaries.FixtureMissing, unittest.SkipTest))


class OutcomesTest(unittest.TestCase):
    """The exact accounting of docs/protocol/runners.md."""

    def outcomes(self, passed=(), **skipped: set[str]) -> _case_outcomes.Outcomes:
        outcomes = _case_outcomes.Outcomes("test")
        outcomes.loaded(unittest.TestLoader())
        outcomes.passed.update(passed)
        for reason, paths in skipped.items():
            outcomes.skipped[reason].update(paths)
        return outcomes

    def check(self, outcomes, derived, required=True) -> str:
        stderr = io.StringIO()
        with patch.object(_case_outcomes, "REQUIRED", required), redirect_stderr(stderr):
            outcomes.check(derived)
        return stderr.getvalue()

    def test_exactly_the_cases_without_a_reason_must_pass(self):
        derived = {"a": None, "b": None, "h": HOST_EXCLUDED, "f": FEATURE_SKIPPED}
        report = self.check(self.outcomes({"a", "b"}, **{FEATURE_SKIPPED: {"f"}}), derived)
        self.assertIn("passed 2", report)
        for passed, message in (({"a"}, r"did not pass: \['b'\]"), ({"a", "b", "h"}, r"unexpected: \['h'\]")):
            with self.subTest(passed=passed), self.assertRaisesRegex(AssertionError, message):
                self.check(self.outcomes(passed, **{FEATURE_SKIPPED: {"f"}}), derived)
        with self.assertRaisesRegex(AssertionError, "no cases"):
            self.check(self.outcomes(), {})
        for required in (True, False):
            with self.subTest(required=required), self.assertRaisesRegex(AssertionError, "did not pass"):
                self.check(self.outcomes(), {"a": None}, required=required)

    def test_only_a_whole_module_run_or_a_started_case_is_accounted(self):
        for required in (True, False):
            outcomes = _case_outcomes.Outcomes("test")
            loader = unittest.TestLoader()
            loader.testNamePatterns = ["*filtered*"]
            outcomes.loaded(loader)
            with self.subTest(required=required):
                self.assertIn("no case selected, not accounted", self.check(outcomes, {"a": None, "b": None}, required))
                asyncio.run(outcomes.record("a", asyncio.sleep(0)))
                with self.assertRaisesRegex(AssertionError, r"did not pass: \['b'\]"):
                    self.check(outcomes, {"a": None, "b": None}, required)

    def test_a_focused_self_test_run_passes_its_teardown(self):
        environment = {**os.environ, "PYTHONPATH": str(SDK_TESTS.parents[2] / "src/sdks/python/src")}
        for target in ("test_conformance.CaseFilesTest", "test_sdk_conformance.FixtureSkipTest"):
            with self.subTest(target=target):
                run = subprocess.run(
                    [sys.executable, "-m", "unittest", target],
                    cwd=SDK_TESTS, env=environment, capture_output=True, text=True, check=False,
                )  # fmt: skip
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertIn("no case selected, not accounted", run.stderr)

    def test_discovery_filtered_to_self_tests_does_not_account_for_cases(self):
        with tempfile.TemporaryDirectory() as temporary:
            manifest = Path(temporary) / "unpassed"
            environment = {
                **os.environ,
                "PYTHONPATH": str(SDK_TESTS.parents[2] / "src/sdks/python/src"),
                _case_outcomes.UNPASSED_VARIABLE: str(manifest),
            }
            run = subprocess.run(
                [sys.executable, "-m", "unittest", "discover", "-k", "CaseFilesTest", "-k", "FixtureSkipTest"],
                cwd=SDK_TESTS, env=environment, capture_output=True, text=True, check=False,
            )
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertIn("Ran 2 tests", run.stderr)
            self.assertEqual(run.stderr.count("no case selected, not accounted"), 3, run.stderr)
            self.assertFalse(manifest.exists(), "a self-test run wrote a conformance manifest")

    def test_run_time_skips_must_equal_the_rule(self):
        derived = {"a": None, "f": FEATURE_SKIPPED, "s": SCOPE_PENDING}
        for skipped in ({FEATURE_SKIPPED: set(), SCOPE_PENDING: {"s"}}, {FEATURE_SKIPPED: {"f", "a"}, SCOPE_PENDING: {"s"}},
                        {FEATURE_SKIPPED: {"f"}, SCOPE_PENDING: set()}):  # fmt: skip
            with self.subTest(skipped=skipped), self.assertRaisesRegex(AssertionError, "by the rule"):
                self.check(self.outcomes({"a"}, **skipped), derived)
        report = self.check(self.outcomes({"a"}, **{FEATURE_SKIPPED: {"f"}, SCOPE_PENDING: {"s"}}), derived)
        self.assertIn(f"  {FEATURE_SKIPPED}: f\n  {SCOPE_PENDING}: s\n", report)

    def test_a_fixture_skip_excuses_a_case_only_in_optional_mode(self):
        outcomes = self.outcomes({"a"})
        asyncio.run(self.skip_for_fixture(outcomes, "b"))
        self.assertEqual(outcomes.skipped[FIXTURE_SKIPPED], {"b"})
        report = self.check(outcomes, {"a": None, "b": None}, required=False)
        self.assertIn("not a sign-off run", report)
        self.assertIn(f"  {FIXTURE_SKIPPED}: b\n", report)
        with self.assertRaisesRegex(AssertionError, r"fixture-skipped in required mode: \['b'\]"):
            self.check(outcomes, {"a": None, "b": None})

    async def skip_for_fixture(self, outcomes, path):
        async def check():
            raise _binaries.FixtureMissing("set X or install Rust")

        with self.assertRaises(_binaries.FixtureMissing):
            await outcomes.record(path, check())

    def test_the_unpassed_manifest_is_reason_coded(self):
        outcomes = self.outcomes({"a"})
        derived = {
            "a": None,
            "b": None,
            "f": FEATURE_SKIPPED,
            "h": HOST_EXCLUDED,
            "r": _case_outcomes.RELEASE_SKIPPED,
        }
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary) / "unpassed"
            with patch.dict(os.environ, {_case_outcomes.UNPASSED_VARIABLE: str(target)}):
                outcomes.write_unpassed(derived)
            self.assertEqual(target.read_text("utf-8"), "b\tunpassed\nf\tfeature_skipped\nr\tunpassed\n")


if __name__ == "__main__":
    unittest.main()
