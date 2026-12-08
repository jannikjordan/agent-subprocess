"""Locate the built test binaries once per test process, so no test builds its own."""

import json
import os
import shutil
import subprocess
import unittest
from pathlib import Path

from _repository import REPOSITORY

FAKE_CLI_VARIABLE = "AGENT_SUBPROCESS_FAKE_CLI"
FAKE_CORE_VARIABLE = "AGENT_SUBPROCESS_FAKE_CORE"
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


def _binary(name: str, variable: str) -> Path:
    """Use the absolute path in `variable`, or build the fake-cli package once.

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
    _build_fakes(cargo)
    if name not in _built:
        raise RuntimeError(f"cargo did not report the {name} executable.")
    return _built[name]


def _build_fakes(cargo: str) -> None:
    """Build both binaries of the fake-cli package and remember where they are."""
    build = subprocess.run(
        [cargo, "build", "--locked", "--quiet", "--package", "fake-cli", "--message-format", "json"],
        cwd=REPOSITORY / "core",
        capture_output=True,
        text=True,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError(f"Building fake-cli failed:\n{build.stderr}")
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message.get("executable"):
            _built.setdefault(message["target"]["name"], Path(message["executable"]).resolve())
