"""Core requirement shared by the standalone example suites."""

import os
import unittest
from pathlib import Path

import agent_subprocess


def require_core() -> None:
    """Skip without a core locally and fail when CI requires one."""
    if agent_subprocess._core_path() is not None:
        return
    message = "No core: install a platform wheel or set AGENT_SUBPROCESS_CORE_PATH to a built core."
    if any(
        os.environ.get(name) == "1"
        for name in ("AGENT_SUBPROCESS_REQUIRE_CASES", "AGENT_SUBPROCESS_EXPECT_CORE")
    ):
        raise RuntimeError(message)
    raise unittest.SkipTest(message)


def scripted_provider(directory, events):
    """Reuse the example CLI's probes and prompt checks with chosen native events."""
    shared = Path(__file__).resolve().parent / "analysis_job"
    script = Path(directory) / "scripted_provider.py"
    script.write_text(
        f"import sys\nsys.path.insert(0, {str(shared)!r})\nimport fake_provider as fake\n"
        f"def response():\n    for event in {events!r}:\n        fake.emit(**event)\n"
        "fake.codex = fake.claude = response\nraise SystemExit(fake.main())\n",
        encoding="utf-8",
    )
    return script
