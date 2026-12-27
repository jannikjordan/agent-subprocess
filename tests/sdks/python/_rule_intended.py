"""Answers that differ from the recording because a bug was fixed.

One row per case: the recording stays as it is, the case has to give the new
answer, and no unlisted case may differ. A later fix adds its row here. The
answers to an older core are not rows; `_rule_older_core` has their rule.
"""

from typing import NamedTuple


class Change(NamedTuple):
    case: str
    #: The exception class the recording holds, so a stale row is noticed.
    was: str
    answer: list
    reason: str


CHANGES = (
    Change("status listing bad 3", "AttributeError",
           ["raise", "ValueError", "Use a trusted codex or claude command with an absolute executable path."],
           "Executable overrides that are no mapping are refused like any bad override."),
)


def apply(expected: dict) -> None:
    """Put the new answers into the recorded ones of one system."""
    for change in CHANGES:
        recorded = expected.get(change.case)
        if recorded is None or recorded[:2] != ["raise", change.was]:
            raise AssertionError(f"The recording no longer holds the old answer of {change.case!r}.")
        expected[change.case] = change.answer
