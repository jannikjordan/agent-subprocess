"""Locate the built test binaries once per test process, so no test builds its own."""

import json
import os
import shutil
import subprocess
import unittest
from pathlib import Path

from _repository import REPOSITORY

FAKE_CLI_VARIABLE = "AGENT_SUBPROCESS_FAKE_CLI"
_fake_cli: Path | None = None


def write_scenario(path: Path, scenario: dict, observe: str) -> None:
    """Write a fake CLI scenario whose observations land at `observe`, relative to it."""
    path.write_text(json.dumps({**scenario, "observe": observe}), "utf-8")


def fake_cli() -> Path:
    """Locate or build the fake CLI once per test process.

    Set AGENT_SUBPROCESS_FAKE_CLI to an absolute path to use a prebuilt binary.
    Without it and without cargo, the test is skipped.
    """
    global _fake_cli
    if _fake_cli is not None:
        return _fake_cli
    if configured := os.environ.get(FAKE_CLI_VARIABLE):
        path = Path(configured)
        if not path.is_absolute() or not path.is_file():
            raise RuntimeError(f"{FAKE_CLI_VARIABLE} must name an existing absolute file.")
        _fake_cli = path.resolve()
        return _fake_cli
    cargo = shutil.which("cargo")
    if cargo is None:
        raise unittest.SkipTest(
            f"cargo is not on PATH. Install Rust or set {FAKE_CLI_VARIABLE} "
            "to a built fake-cli binary to run the tests that need the fake CLI."
        )
    build = subprocess.run(
        [cargo, "build", "--quiet", "--package", "fake-cli", "--message-format", "json"],
        cwd=REPOSITORY / "core",
        capture_output=True,
        text=True,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError(f"Building fake-cli failed:\n{build.stderr}")
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "fake-cli"
            and message.get("executable")
        ):
            _fake_cli = Path(message["executable"]).resolve()
            return _fake_cli
    raise RuntimeError("cargo did not report the fake-cli executable.")
