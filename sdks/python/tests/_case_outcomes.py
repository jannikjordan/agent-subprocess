"""Load conformance case files and account for which of them actually passed.

Both conformance runners name a test after its case path and record the
path only once the case's check passed, so a skip raised mid-test, a failure
or a test that never ran all leave it out. In required mode (CI and the
release smoke) a runner whose passed set differs from the cases it must run
fails, even when it ran none of them.
"""

import json
import os
from pathlib import Path

from _binaries import EXPECT_CORE

REQUIRE_VARIABLE = "AGENT_SUBPROCESS_REQUIRE_CASES"
# The release smoke names a file here; the process runner writes to it the
# wire cases it did not pass, one case path a line, to compare with Rust's.
UNPASSED_VARIABLE = "AGENT_SUBPROCESS_UNPASSED_CASES"
REQUIRED = EXPECT_CORE or os.environ.get(REQUIRE_VARIABLE) == "1"


def load(root: Path) -> list[tuple[str, str, dict]]:
    """(test name, case path, case) for every case file under `root`, in a stable order.

    The case path is the file's path below `root` without `.json`, with `/`
    separators. Raises `ValueError` when two paths would give one test name.
    """
    cases = []
    for file in sorted(root.rglob("*.json")):
        relative = file.relative_to(root).with_suffix("")
        cases.append(("test_" + "_".join(relative.parts), relative.as_posix(), json.loads(file.read_text("utf-8"))))
    names = [name for name, _, _ in cases]
    if len(set(names)) != len(names):
        clashes = sorted({name for name in names if names.count(name) > 1})
        raise ValueError(f"case paths that share a test name: {clashes}")
    return cases


def check(label: str, expected: set[str], passed: set[str]) -> None:
    """Fail when the passed cases differ from `expected`; outside required mode only if any ran."""
    if not REQUIRED and not passed:
        return
    if passed != expected:
        raise AssertionError(
            f"{label} cases that did not pass: {sorted(expected - passed)}; "
            f"unexpected: {sorted(passed - expected)}"
        )


def write_unpassed(paths: set[str]) -> None:
    """Record the case paths that did not pass, when the release smoke asks for them."""
    if target := os.environ.get(UNPASSED_VARIABLE):
        Path(target).write_text("".join(f"{path}\n" for path in sorted(paths)), "utf-8")
