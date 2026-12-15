"""Load conformance case files and account for which of them actually passed.

Both conformance runners name a test after its case path and record the
path only once the case's check passed, so a skip raised mid-test, a failure
or a test that never ran all leave it out. At the end of a run each runner
derives one exclusion reason per case and `Outcomes.check` requires the
passed set to equal the rest exactly (docs/sdk-conformance.md S5), in
every mode, whenever the run loaded the unfiltered runner or started a case.
Only outside required mode (CI and the release smoke) may a missing fixture
excuse a case, and the case is then named as fixture-skipped.
"""

import json
import os
import sys
import unittest
from collections import defaultdict
from pathlib import Path

from _binaries import REQUIRED, FixtureMissing, require_fixtures
from _repository import SCHEMA_DIR, SUPPORTED_FEATURES_FILE

# Both conformance runners import this module: a required run without its
# fixtures stops here, before any case.
require_fixtures()

# The release smoke names a file here; the process runner writes to it the
# wire cases it did not pass, one `<case path>\t<reason>` a line.
UNPASSED_VARIABLE = "AGENT_SUBPROCESS_UNPASSED_CASES"
# The values `requires` may name: the opt-in features of `hello.features`,
# read from the case schema so the vocabulary is written once.
WIRE_FEATURES = frozenset(
    json.loads((SCHEMA_DIR / "conformance-case.schema.json").read_text("utf-8"))["$defs"]["feature"]["enum"]
)
# The features whose public API this SDK has merged.
SUPPORTED_FEATURES = frozenset(json.loads(SUPPORTED_FEATURES_FILE.read_text("utf-8")))
# Exclusion reasons in precedence order: a case gets the first that applies.
HOST_EXCLUDED = "host_excluded"
RELEASE_SKIPPED = "release_skipped"
FEATURE_SKIPPED = "feature_skipped"
SCOPE_PENDING = "scope_pending"
# Recorded at run time only, in optional mode, when a fixture is missing.
FIXTURE_SKIPPED = "fixture_skipped"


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


def missing_features(case: dict) -> list[str]:
    """The features the case requires that this SDK does not support yet.

    Raises `ValueError` for a value outside the wire vocabulary, which no
    SDK could ever support.
    """
    requires = set(case.get("requires", ()))
    if unknown := requires - WIRE_FEATURES:
        raise ValueError(f"unknown required features {sorted(unknown)}")
    return sorted(requires - SUPPORTED_FEATURES)


class Outcomes:
    """The case paths of one tree that passed, or were skipped while running."""

    def __init__(self, label: str):
        self.label = label
        self.passed: set[str] = set()
        self.started: set[str] = set()
        self.whole_module = False
        self.skipped: defaultdict[str, set[str]] = defaultdict(set)

    def loaded(self, loader: unittest.TestLoader) -> None:
        """Record an unfiltered module load, which must account for every case."""
        self.whole_module = not loader.testNamePatterns

    @property
    def accounted(self) -> bool:
        """Whether the whole module or any started case requires exact accounting."""
        return self.whole_module or bool(self.started)

    def skip(self, reason: str, path: str, message: str):
        """Record that the running case is skipped for `reason` and skip it."""
        self.started.add(path)
        self.skipped[reason].add(path)
        raise unittest.SkipTest(message)

    async def record(self, path: str, check) -> None:
        """Await the case's check; record it as passed, or as fixture-skipped."""
        self.started.add(path)
        try:
            await check
        except FixtureMissing:
            self.skipped[FIXTURE_SKIPPED].add(path)
            raise
        self.passed.add(path)

    def check(self, derived: dict[str, str | None], *, module_accounted: bool = False) -> None:
        """Fail unless exactly the cases without an exclusion reason passed.

        `derived` maps every case path of the tree to its exclusion reason,
        None when the case must pass. Skips recorded at run time must equal
        the derived ones; a fixture skip only excuses a case outside required
        mode, where it is recorded by case ID. Accounting applies to an
        unfiltered run or one that started a case. `module_accounted` extends
        that check to this scope when another scope started a case.
        """
        if not derived:
            raise AssertionError(f"{self.label}: no cases")
        if not (self.accounted or module_accounted):
            print(f"{self.label}: no case selected, not accounted", file=sys.stderr)
            return
        fixture = self.skipped[FIXTURE_SKIPPED]
        by_reason = defaultdict(set)
        for path, reason in derived.items():
            by_reason[reason].add(path)
        expected = by_reason[None] - fixture
        counts = ", ".join(f"{reason or 'expected'} {len(by_reason[reason])}" for reason in sorted(by_reason, key=str))
        sign_off = "" if not fixture else f"; {len(fixture)} fixture-skipped: not a sign-off run"
        print(f"{self.label}: {counts}, passed {len(self.passed)}{sign_off}", file=sys.stderr)
        # Even a quiet run names every case it excused, so a skip is never only a count.
        affected = {reason: paths for reason, paths in by_reason.items() if reason not in (None, HOST_EXCLUDED)}
        if fixture:
            affected[FIXTURE_SKIPPED] = fixture
        for reason in sorted(affected):
            print(f"  {reason}: {', '.join(sorted(affected[reason]))}", file=sys.stderr)
        problems = [
            f"{reason} at run time {sorted(self.skipped[reason])}, by the rule {sorted(by_reason[reason])}"
            for reason in (FEATURE_SKIPPED, SCOPE_PENDING)
            if self.skipped[reason] != by_reason[reason]
        ]
        if REQUIRED and fixture:
            problems.append(f"fixture-skipped in required mode: {sorted(fixture)}")
        if self.passed != expected:
            missing, unexpected = sorted(expected - self.passed), sorted(self.passed - expected)
            problems.append(f"did not pass: {missing}; unexpected: {unexpected}")
        if problems:
            raise AssertionError(f"{self.label} cases: " + "; ".join(problems))

    def write_unpassed(self, derived: dict[str, str | None]) -> None:
        """Write the reason-coded manifest of the host's cases that did not pass, when asked.

        A feature skip keeps its reason, so `package.py smoke --pre-feature`
        can check it; every other case is `unpassed`.
        """
        if self.accounted and (target := os.environ.get(UNPASSED_VARIABLE)):
            lines = (
                f"{path}\t{'feature_skipped' if reason == FEATURE_SKIPPED else 'unpassed'}\n"
                for path, reason in sorted(derived.items())
                if reason != HOST_EXCLUDED and path not in self.passed
            )
            Path(target).write_text("".join(lines), "utf-8")
