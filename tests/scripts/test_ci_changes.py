import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts" / "ci"
sys.path.insert(0, str(SCRIPTS))
import ci_changes  # noqa: E402

NONE = {"node": False, "dotnet": False, "packaging": False}
SDKS = {"node": True, "dotnet": True, "packaging": False}

# One row per rule of scripts/ci/ci_changes.py: path, then the flags it sets.
TABLE = (
    ("README.md", NONE),
    ("docs/protocol/overview.md", NONE),
    ("docs/protocol/transport.md", NONE),
    ("src/sdks/python/src/agent_subprocess/_client.py", NONE),
    ("tests/sdks/python/test_wire.py", NONE),
    ("docs/examples/python/run/main.py", NONE),
    ("tests/scripts/test_package.py", NONE),
    ("tests/conformance/cases/argv/codex.json", SDKS),
    ("src/core/crates/core/src/lib.rs", SDKS),
    ("tests/sdks/python/_binaries.py", SDKS),
    ("tests/sdks/python/public_api_snapshot.json", SDKS),
    ("scripts/ci/ci_changes.py", {**SDKS, "packaging": True}),
    ("scripts/ci/ci_validation.py", {**SDKS, "packaging": True}),
    (".github/workflows/windows-tests.yml", {**SDKS, "packaging": True}),
    (".github/dependabot.yml", {**NONE, "packaging": True}),
    (".github/CODEOWNERS", {**NONE, "packaging": True}),
    ("scripts/release/package.py", {**SDKS, "packaging": True}),
    ("scripts/release/process_tree.py", {**SDKS, "packaging": True}),
    ("scripts/release/release.py", {**SDKS, "packaging": True}),
    ("scripts/release/argument_gate.py", {**SDKS, "packaging": True}),
    ("scripts/release/helpers/module.py", {**SDKS, "packaging": True}),
    (".github/workflows/release-checks.yml", {**SDKS, "packaging": True}),
    (".github/workflows/build-artifacts.yml", {**SDKS, "packaging": True}),
    (".github/workflows/publish-release.yml", {**SDKS, "packaging": True}),
    ("src/core/Cargo.toml", {**SDKS, "packaging": True}),
    ("src/core/Cargo.lock", {**SDKS, "packaging": True}),
    ("src/core/crates/core/Cargo.toml", SDKS),
    ("scripts/release/build-requirements.txt", {**NONE, "packaging": True}),
    ("src/sdks/python/pyproject.toml", {**NONE, "packaging": True}),
    ("src/sdks/python/supported-features.json", {**NONE, "packaging": True}),
    ("src/sdks/nodejs/src/index.ts", {**NONE, "node": True}),
    ("src/sdks/nodejs/package.json", {**NONE, "node": True, "packaging": True}),
    ("src/sdks/nodejs/package-lock.json", {**NONE, "node": True, "packaging": True}),
    ("src/sdks/nodejs/supported-features.json", {**NONE, "node": True, "packaging": True}),
    ("src/sdks/nodejs/tsconfig.build.json", {**NONE, "node": True, "packaging": True}),
    ("package.json", {**NONE, "node": True}),
    ("docs/examples/node/tsconfig.json", {**NONE, "node": True}),
    ("docs/examples/node/tsconfig/other.json", NONE),
    ("src/sdks/csharp/src/AgentSubprocess/AgentSubprocess.csproj", {**NONE, "dotnet": True, "packaging": True}),
    (
        "src/sdks/csharp/src/AgentSubprocess/buildTransitive/a.targets",
        {**NONE, "dotnet": True, "packaging": True},
    ),
    ("src/sdks/csharp/global.json", {**NONE, "dotnet": True, "packaging": True}),
    ("src/sdks/csharp/NuGet.Config", {**NONE, "dotnet": True, "packaging": True}),
    ("src/sdks/csharp/Directory.Build.props", {**NONE, "dotnet": True, "packaging": True}),
    ("src/sdks/csharp/src/AgentSubprocess/packages.lock.json", {**NONE, "dotnet": True, "packaging": True}),
    ("tests/sdks/csharp/supported-features.json", {**NONE, "dotnet": True, "packaging": True}),
    ("tests/sdks/csharp/Tests.csproj", {**NONE, "dotnet": True, "packaging": True}),
    ("tests/sdks/csharp/AgentSubprocess.Tests/packages.lock.json", {**NONE, "dotnet": True, "packaging": True}),
    ("tests/sdks/csharp/buildTransitive/a.targets", {**NONE, "dotnet": True, "packaging": True}),
    ("src/sdks/csharp/src/AgentSubprocess/Client.cs", {**NONE, "dotnet": True}),
    ("global.json", {**NONE, "dotnet": True}),
    ("docs/examples/dotnet/Directory.Build.targets", {**NONE, "dotnet": True}),
    ("docs/examples/dotnet/Run.csproj", {**NONE, "dotnet": True}),
    ("docs/examples/dotnet/Run.csproj.user", NONE),
)


class WorkflowBaseTest(unittest.TestCase):
    """A pull request cannot steer its own classification."""

    def test_the_packaging_gate_uses_the_resolved_base_classifier(self):
        workflow = (SCRIPTS.parents[1] / ".github/workflows/release-checks.yml").read_text("utf-8")
        self.assertIn("EVENT_BASE_SHA: ${{ github.event.pull_request.base.sha }}", workflow)
        gate = workflow.split("  classify:\n")[1].split("  artifacts:\n")[0]
        self.assertIn("BASE_SHA: ${{ needs.candidate.outputs.base_sha }}", gate)
        self.assertIn('git worktree add --quiet --detach "$base_tree" "$BASE_SHA"', gate)
        self.assertIn('python "$classifier" --base "$BASE_SHA"', gate)
        # The executed file is one of two fixed paths of the base checkout.
        self.assertEqual(
            [line.strip() for line in gate.splitlines() if "classifier=" in line],
            ['classifier="$base_tree/scripts/ci/ci_changes.py"',
             '[[ -f "$classifier" ]] || classifier="$base_tree/scripts/ci_changes.py"'],
        )


class ClassifyTest(unittest.TestCase):
    def test_every_rule_sets_exactly_its_flags(self):
        for path, flags in TABLE:
            with self.subTest(path=path):
                self.assertEqual(ci_changes.classify([path]), flags)

    def test_flags_combine_over_paths(self):
        flags = ci_changes.classify(["src/sdks/nodejs/src/index.ts", "src/sdks/python/pyproject.toml"])
        self.assertEqual(flags, {"node": True, "dotnet": False, "packaging": True})
        self.assertEqual(ci_changes.classify([]), NONE)

    def test_a_star_stays_within_one_name(self):
        self.assertIsNone(
            ci_changes.pattern("src/sdks/nodejs/tsconfig*.json").fullmatch("src/sdks/nodejs/tsconfig/a.json")
        )
        self.assertIsNotNone(ci_changes.pattern("**/package.json").fullmatch("package.json"))
        self.assertIsNone(ci_changes.pattern("**/package.json").fullmatch("my-package.json"))


class GitTest(unittest.TestCase):
    """The diff from the merge base, without renames, through the command line."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.repository = Path(temporary.name)
        self.git("init", "--quiet", "--initial-branch", "base")
        self.commit({"src/sdks/nodejs/a.ts": "a", "docs/b.md": "b", "src/core/c.rs": "c"})
        self.base = self.git("rev-parse", "HEAD")

    def git(self, *arguments: str) -> str:
        identity = (
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        )
        return subprocess.run(
            ["git", *identity, *arguments], cwd=self.repository, capture_output=True, text=True, check=True
        ).stdout.strip()

    def commit(self, files: dict[str, str | None]) -> None:
        for name, content in files.items():
            path = self.repository / name
            if content is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, "utf-8")
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message", "change")

    def run_script(self, *arguments: str, output: Path | None = None) -> subprocess.CompletedProcess:
        """Run the script's command line against the test repository."""
        env = {**os.environ, "GITHUB_OUTPUT": str(output or self.repository / "unused")}
        script = "import pathlib, sys, ci_changes; ci_changes.ROOT = pathlib.Path(sys.argv.pop(1)); sys.exit(ci_changes.main())"
        return subprocess.run(
            [sys.executable, "-c", script, str(self.repository), *arguments],
            cwd=SCRIPTS, env=env, capture_output=True, text=True, check=False,
        )  # fmt: skip

    def test_a_move_classifies_its_old_and_new_path(self):
        self.git("checkout", "--quiet", "-b", "head")
        self.commit({"src/sdks/nodejs/a.ts": None, "docs/a.ts": "a"})
        self.assertEqual(sorted(self.changed()), ["docs/a.ts", "src/sdks/nodejs/a.ts"])

    def test_names_git_would_quote_classify_as_they_are(self):
        self.git("checkout", "--quiet", "-b", "head")
        names = ["src/core/caf\u00e9.rs"]
        # Windows file names cannot hold a tab or a newline; Git can on POSIX.
        if os.name != "nt":
            names += ["src/core/tab\there.rs", "src/core/new\nline.rs"]
        self.commit(dict.fromkeys(names, "x"))
        changed = self.changed()
        self.assertEqual(sorted(changed), sorted(names))
        for name in names:
            with self.subTest(name=name):
                self.assertTrue(ci_changes.classify([name])["node"])
        self.assertTrue(ci_changes.classify(["src/sdks/nodejs/a\nb.ts"])["node"])

    def test_a_deletion_classifies_and_the_base_side_is_ignored(self):
        self.git("checkout", "--quiet", "-b", "head")
        self.commit({"src/core/c.rs": None})
        head = self.git("rev-parse", "HEAD")
        self.git("checkout", "--quiet", "base")
        self.commit({"src/sdks/nodejs/later.ts": "x"})
        with patch.object(ci_changes, "ROOT", self.repository):
            self.assertEqual(ci_changes.changed_paths(self.git("rev-parse", "HEAD"), head), ["src/core/c.rs"])

    def changed(self) -> list[str]:
        with patch.object(ci_changes, "ROOT", self.repository):
            return ci_changes.changed_paths(self.base, self.git("rev-parse", "HEAD"))

    def test_the_command_line_prints_and_exports_every_flag(self):
        self.git("checkout", "--quiet", "-b", "head")
        self.commit({"docs/b.md": "changed"})
        output = self.repository.parent / f"{self.repository.name}-output"
        self.addCleanup(output.unlink, missing_ok=True)
        run = self.run_script("--base", self.base, "--head", "HEAD", "--github-output", output=output)
        self.assertEqual(run.returncode, 0, run.stderr)
        expected = "node=false\ndotnet=false\npackaging=false\n"
        self.assertEqual(run.stdout, expected)
        self.assertEqual(output.read_text("utf-8"), expected)

    def test_a_bad_revision_fails(self):
        run = self.run_script("--base", "0" * 40, "--head", "HEAD", "--github-output")
        self.assertEqual(run.returncode, 1)
        self.assertIn("Classification failed", run.stderr)
        self.assertEqual(run.stdout, "")


if __name__ == "__main__":
    unittest.main()
