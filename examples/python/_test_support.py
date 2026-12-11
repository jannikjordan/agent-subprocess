"""Core requirement shared by the standalone example suites."""

import os
import unittest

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
