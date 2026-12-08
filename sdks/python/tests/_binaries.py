"""Locate the built test binaries once per test process, so no test builds its own.

Usage:
  python sdks/python/tests/_binaries.py debug-core [--github-env]

debug-core prints the debug core's path, building it with cargo unless
AGENT_SUBPROCESS_CORE_PATH names one. --github-env also exports that path
as AGENT_SUBPROCESS_CORE_PATH to later GitHub Actions steps, so the SDK and
example tests in CI start the core the tests resolve.
"""

import argparse
import json
import os
import shutil
import subprocess
import unittest
from pathlib import Path

from _repository import REPOSITORY

FAKE_CLI_VARIABLE = "AGENT_SUBPROCESS_FAKE_CLI"
FAKE_CORE_VARIABLE = "AGENT_SUBPROCESS_FAKE_CORE"
DEBUG_CORE_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"
# The release smoke names the tests it deselects in this file, one ID a line.
DESELECTED_VARIABLE = "AGENT_SUBPROCESS_DESELECTED"
NEEDS_DEBUG_CORE = "needs_debug_core: the release smoke has no core with test hooks"
# Set by the release smoke tests, which install a platform wheel and have no
# Rust: the test binaries must then be staged, never skipped.
EXPECT_CORE = os.environ.get("AGENT_SUBPROCESS_EXPECT_CORE") == "1"
_built: dict[str, Path] = {}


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
        from agent_subprocess import _core

        path = _core.core_path()
        if path is None:
            raise RuntimeError("The release smoke's installed package bundles no core.")
        return path
    return debug_core()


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

    Without either, the test is skipped, unless the release smoke expects the
    binaries to be staged.
    """
    # An override wins even after a build cached both binaries for the other.
    if configured := os.environ.get(variable):
        path = Path(configured)
        if not path.is_absolute() or not path.is_file():
            raise RuntimeError(f"{variable} must name an existing absolute file.")
        return path.resolve()
    if name in _built:
        return _built[name]
    if EXPECT_CORE:
        raise RuntimeError(f"The release smoke must stage {name} and set {variable}.")
    cargo = shutil.which("cargo")
    if cargo is None:
        raise unittest.SkipTest(
            f"cargo is not on PATH. Install Rust or set {variable} "
            f"to a built {name} binary to run the tests that need it."
        )
    _build(cargo)
    if name not in _built:
        raise RuntimeError(f"cargo did not report the {name} executable.")
    return _built[name]


def _build(cargo: str) -> None:
    """Build the debug core and the fake-cli binaries and remember where they are."""
    build = subprocess.run(
        [
            cargo, "build", "--locked", "--quiet", "--package", "agent-subprocess-core",
            "--package", "fake-cli", "--message-format", "json",
        ],
        cwd=REPOSITORY / "core",
        capture_output=True,
        text=True,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError(f"Building the test binaries failed:\n{build.stderr}")
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message.get("executable"):
            _built.setdefault(message["target"]["name"], Path(message["executable"]).resolve())
    # The SDK under test, and every host process a test starts, resolve the
    # core through the deployment override, so a checkout without a bundled
    # core runs the debug core it just built.
    os.environ.setdefault(DEBUG_CORE_VARIABLE, str(_built["agent-subprocess-core"]))


def main() -> int:
    """Run the command line; see the module docstring."""
    class Parser(argparse.ArgumentParser):
        def format_help(self) -> str:
            # The scripts' shared header: summary, then Usage.
            summary = __doc__.split("\n\n", 1)[0]
            return f"{summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"

    parser = Parser(prog="_binaries.py")
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("debug-core", help="print the debug core's path, building it if needed")
    command.add_argument("--github-env", action="store_true", help="also export it to later workflow steps")
    args = parser.parse_args()
    core = debug_core()
    if args.github_env:
        with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as exports:
            exports.write(f"{DEBUG_CORE_VARIABLE}={core}\n")
    print(core)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
