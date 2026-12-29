"""Locate the built test binaries once per test process, so no test builds its own.

Usage:
  python tests/sdks/python/_binaries.py debug-core [--github-env]
  python tests/sdks/python/_binaries.py fixtures [--github-env]

debug-core prints the debug core's path, building it with cargo unless
AGENT_SUBPROCESS_CORE_PATH names one. --github-env also exports that path
as AGENT_SUBPROCESS_CORE_PATH to later GitHub Actions steps, so the SDK and
example tests in CI start the core the tests resolve.

fixtures builds the debug core, fake-cli and fake-core with cargo, writes
their build identity manifest and prints one VARIABLE=path line per binary.
--github-env exports those variables and AGENT_SUBPROCESS_FIXTURES_MANIFEST
to later steps, which then run in required mode (docs/protocol/runners.md).

Built binaries are copied to `fixtures` next to cargo's `debug` directory:
a plain `cargo build` or `cargo test` replaces the ones in `debug`, with a
core that lacks the schema-fixtures feature.
"""

import argparse
import asyncio
import filecmp
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _repository import REPOSITORY

FAKE_CLI_VARIABLE = "AGENT_SUBPROCESS_FAKE_CLI"
FAKE_CORE_VARIABLE = "AGENT_SUBPROCESS_FAKE_CORE"
DEBUG_CORE_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
# The build identity manifest `fixtures` writes: per fixture variable, the
# binary's path, SHA-256 and cargo profile. The trusted identity of this
# job's debug core.
MANIFEST_VARIABLE = "AGENT_SUBPROCESS_FIXTURES_MANIFEST"
# Fixture variable, cargo target name.
FIXTURES = {
    DEBUG_CORE_VARIABLE: "agent-subprocess-core",
    FAKE_CLI_VARIABLE: "fake-cli",
    FAKE_CORE_VARIABLE: "fake-core",
}
# The release smoke names the tests it deselects in this file, one ID a line.
DESELECTED_VARIABLE = "AGENT_SUBPROCESS_DESELECTED"
NEEDS_DEBUG_CORE = "needs_debug_core: the release smoke has no core with test hooks"
# Set by the release smoke tests, which install a platform wheel and have no
# Rust: the test binaries must then be staged, never skipped.
EXPECT_CORE = os.environ.get("AGENT_SUBPROCESS_EXPECT_CORE") == "1"
# Required mode (CI and the release smoke): every fixture comes from its
# variable; nothing is built or skipped.
REQUIRED = EXPECT_CORE or os.environ.get("AGENT_SUBPROCESS_REQUIRE_CASES") == "1"
_built: dict[str, Path] = {}


class FixtureMissing(unittest.SkipTest):
    """A fixture is unavailable in optional mode; the runners report it as FIXTURE_SKIPPED."""


def copy_binary(source: Path, target: Path) -> None:
    """Copy an executable to `target` as a new file, even when one is already there.

    macOS caches a code signature per file, so overwriting a program that already
    ran can get the next start killed (SIGKILL, "Code Signature Invalid").
    """
    Path(target).unlink(missing_ok=True)
    shutil.copy2(source, target)


def fake_cli() -> Path:
    """The fake CLI: AGENT_SUBPROCESS_FAKE_CLI, else built with cargo, else skipped."""
    return _binary("fake-cli", FAKE_CLI_VARIABLE)


def fake_core() -> Path:
    """The fake core: AGENT_SUBPROCESS_FAKE_CORE, else built with cargo, else skipped."""
    return _binary("fake-core", FAKE_CORE_VARIABLE)


def debug_core() -> Path:
    """The debug core with its test hooks: AGENT_SUBPROCESS_CORE_PATH, else cargo, else skipped.

    Building it also sets AGENT_SUBPROCESS_CORE_PATH, so `Client` runs it.

    Only tests marked `needs_debug_core` call it, so the release smoke never
    reaches it and never falls back to the release core.
    """
    return _binary("agent-subprocess-core", DEBUG_CORE_VARIABLE)


def real_core() -> Path:
    """The core a real-core fixture runs, required on its own, never through a fake.

    The release smoke runs the core its installed wheel bundles; everywhere
    else this is `debug_core`, which also exports it for `Client`. A staged
    fake CLI or fake core therefore never stands in for the core's setup.
    """
    if EXPECT_CORE:
        from agent_subprocess._transport import locate as _locate

        path = _locate.core_path()
        if path is None:
            raise RuntimeError("The release smoke's installed package bundles no core.")
        return path
    return debug_core()


def require_schema_fixtures() -> None:
    """Fail with the build command if the debug core lacks the schema-fixtures feature.

    A configured core can be any build. Only one with the feature accepts a
    synthetic CLI for workspace trust, so a test class calls this once
    instead of failing in every test. The release smoke deselects those tests.
    """
    if EXPECT_CORE:
        return
    core = debug_core()
    if asyncio.run(_refuses_synthetic_cli(core)):
        raise RuntimeError(
            f"{core} was built without the schema-fixtures feature these tests need. "
            "Run `python tests/sdks/python/_binaries.py fixtures` and set "
            f"{DEBUG_CORE_VARIABLE} to the core it prints, or unset the variable."
        )


async def _refuses_synthetic_cli(core: Path) -> bool:
    """True if `core` refuses a CLI with a script argument but accepts the same CLI alone.

    The workspace is missing, so an accepted CLI ends in a path error before
    anything is launched. The second request rules out a host on which the
    core refuses every CLI.
    """
    from agent_subprocess import Client, WorkspaceTrustError

    cli = str(Path(sys.executable).resolve())
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary).resolve()

        async def reason(*argv: str) -> str | None:
            client = Client(executables={"claude": argv})
            client._core = core
            try:
                await client.inspect_workspace_trust("claude", root / "missing", maintenance_window=True)
            except WorkspaceTrustError as error:
                return error.result.reason
            return None

        with patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(root),
            "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI": cli,
            "HOME": str(root),
            "USERPROFILE": str(root),
        }):
            os.environ.pop("CLAUDE_CONFIG_DIR", None)
            return (
                await reason(cli, str(root / "cli.py")) == "workspace_trust_unqualified"
                and await reason(cli) == "workspace_trust_path"
            )


def needs_debug_core(test):
    """Mark a test that needs the debug core's hooks.

    The release smoke deselects it and records its ID, so the smoke log
    names every test it left out.
    """
    if not EXPECT_CORE:
        return test
    if deselected := os.environ.get(DESELECTED_VARIABLE):
        with open(deselected, "a", encoding="utf-8") as names:
            names.write(f"{test.__module__}.{test.__qualname__}\n")
    return unittest.skip(NEEDS_DEBUG_CORE)(test)


def _binary(name: str, variable: str) -> Path:
    """Use the absolute path in `variable`, or build the core and the fakes once.

    In required mode the variable must be set; in optional mode a missing
    fixture without cargo skips the test.
    """
    # An override wins even after a build cached both binaries for the other.
    if REQUIRED or os.environ.get(variable):
        return _configured(variable)
    if name in _built:
        return _built[name]
    cargo = shutil.which("cargo")
    if cargo is None:
        raise FixtureMissing(f"{name} is missing: set {variable} or install Rust.")
    _build(cargo)
    if name not in _built:
        raise RuntimeError(f"cargo did not report the {name} executable.")
    return _built[name]


def _configured(variable: str) -> Path:
    """The fixture `variable` names, which must be an existing absolute file."""
    configured = os.environ.get(variable)
    if not configured:
        raise RuntimeError(f"Required mode: set {variable} to its fixture.")
    path = Path(configured)
    if not path.is_absolute() or not path.is_file():
        raise RuntimeError(f"{variable} must name an existing absolute file.")
    return path.resolve()


def require_fixtures() -> None:
    """In required mode, fail unless every fixture variable names its file.

    The conformance runners call it when they load, so a missing fixture
    stops the run before any case. The release smoke runs the core its
    installed wheel bundles, so there only the fakes are variables.
    """
    if not REQUIRED:
        return
    variables = [variable for variable in FIXTURES if not (EXPECT_CORE and variable == DEBUG_CORE_VARIABLE)]
    problems = []
    for variable in variables:
        try:
            _configured(variable)
        except RuntimeError as error:
            problems.append(str(error))
    if problems:
        raise RuntimeError(" ".join(problems))


def _build(cargo: str) -> Path:
    """Build the debug core and the fake binaries, remember them and write their manifest.

    Returns the manifest's path. When no core was configured, the built core
    and its manifest are exported to this process, so `Client` runs that core
    and the conformance runner can prove its identity.
    """
    build = subprocess.run(
        [
            cargo, "build", "--locked", "--quiet", "--package", "agent-subprocess-core",
            "--features", "agent-subprocess-core/schema-fixtures",
            "--package", "fake-cli", "--message-format", "json",
        ],
        cwd=REPOSITORY / "src" / "core",
        capture_output=True,
        text=True,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError(f"Building the test binaries failed:\n{build.stderr}")
    profiles = {}
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message.get("executable"):
            name = message["target"]["name"]
            _built[name] = _publish(Path(message["executable"]))
            profiles.setdefault(name, message["profile"])
    manifest = _built["agent-subprocess-core"].parent / "fixtures.json"
    manifest.write_text(json.dumps(identities(profiles), indent=2) + "\n", "utf-8")
    if DEBUG_CORE_VARIABLE not in os.environ:
        os.environ[DEBUG_CORE_VARIABLE] = str(_built["agent-subprocess-core"])
        os.environ.setdefault(MANIFEST_VARIABLE, str(manifest))
    return manifest


def _publish(built: Path) -> Path:
    """Copy a built binary to the `fixtures` directory next to its profile's; return the copy.

    An unchanged copy stays in place, since other test processes may run it.
    """
    directory = built.resolve().parent.parent / "fixtures"
    directory.mkdir(exist_ok=True)
    fixture = directory / built.name
    if not fixture.is_file() or not filecmp.cmp(built, fixture, shallow=False):
        stage = directory / f"{built.name}.{os.getpid()}"
        try:
            shutil.copy2(built, stage)
            stage.replace(fixture)
        finally:
            stage.unlink(missing_ok=True)
    return fixture


def identities(profiles: dict[str, dict]) -> dict[str, dict]:
    """The manifest entries of the built fixtures: path, SHA-256 and cargo profile."""
    return {
        variable: {
            "path": str(_built[name]),
            "sha256": sha256(_built[name]),
            "debug_assertions": profiles[name]["debug_assertions"],
            "opt_level": profiles[name]["opt_level"],
        }
        for variable, name in FIXTURES.items()
    }


def sha256(path: Path) -> str:
    """Hex SHA-256 of a file."""
    return hashlib.sha256(path.read_bytes()).hexdigest()


def identity_problem(core: Path) -> str | None:
    """Why `core` is not this job's debug core by the build identity manifest, or None.

    A missing manifest raises `FixtureMissing` in optional mode; in required
    mode it is a problem like any other.
    """
    configured = os.environ.get(MANIFEST_VARIABLE)
    manifest = Path(configured) if configured else None
    if manifest is None or not manifest.is_file():
        reason = f"no build identity manifest: set {MANIFEST_VARIABLE} (run `_binaries.py fixtures`)"
        if not REQUIRED:
            raise FixtureMissing(reason)
        return reason
    entry = json.loads(manifest.read_text("utf-8")).get(DEBUG_CORE_VARIABLE, {})
    if entry.get("debug_assertions") is not True:
        return f"{manifest} records no debug build of the core"
    if entry.get("sha256") != sha256(core):
        return f"{core} is not the core {manifest} records"
    return None


def main() -> int:
    """Run the command line; see the module docstring."""
    class Parser(argparse.ArgumentParser):
        def format_help(self) -> str:
            # The scripts' shared header: summary, then Usage.
            summary = __doc__.split("\n\n", 1)[0]
            return f"{summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"

    parser = Parser(prog="_binaries.py")
    commands = parser.add_subparsers(dest="command", required=True)
    for name, text in (
        ("debug-core", "print the debug core's path, building it if needed"),
        ("fixtures", "build the fixtures, write their manifest and print their variables"),
    ):
        command = commands.add_parser(name, help=text)
        command.add_argument("--github-env", action="store_true", help="also export them to later workflow steps")
    args = parser.parse_args()
    if args.command == "debug-core":
        exports = {DEBUG_CORE_VARIABLE: debug_core()}
        lines = [str(exports[DEBUG_CORE_VARIABLE])]
    else:
        exports = fixtures()
        lines = [f"{variable}={exports[variable]}" for variable in FIXTURES]
    if args.github_env:
        with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as environment:
            environment.writelines(f"{variable}={path}\n" for variable, path in exports.items())
    print("\n".join(lines))
    return 0


def fixtures() -> dict[str, Path]:
    """Build every fixture with cargo and return the variables to export, the manifest included."""
    cargo = shutil.which("cargo")
    if cargo is None:
        raise RuntimeError("fixtures builds with cargo: install Rust.")
    manifest = _build(cargo)
    return {**{variable: _built[name] for variable, name in FIXTURES.items()}, MANIFEST_VARIABLE: manifest}


if __name__ == "__main__":
    raise SystemExit(main())
