"""Answers that differ from the recording because a bug was fixed.

One row per case, or one rule over case names: the recording stays as it is, the case has to give the new
answer, and no unlisted case may differ. A later fix adds its row here. The
answers to an older core are not rows; `_rule_older_core` has their rule.
"""

import json
from types import SimpleNamespace
from typing import NamedTuple

from _rule_older_core import failed_auth
from _rule_public import reduce
from _rule_values import CASES
from agent_subprocess import RunError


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


# A core result that contradicts itself is refused as an invalid frame. Each case
# names its contradiction, which the recorded result has to hold.
_CONTRADICTIONS = {
    "a failed result that names timeout":
        lambda old: old["outcome"] == "failed" and old["error"]["code"] == "timeout",
    "a cancellation of an operation that is no sign-in":
        lambda old: old["action"] != "sign_in" and old["cancellation"] is not None,
    "a plan without an account":
        lambda old: old["plan"] is not None and old["status"] in ("unknown", "signed_out"),
}
_CONTRADICTING_CASES = 18
_REFUSAL = "The core sent an invalid authentication frame."


def _contradicting() -> dict:
    """{case: (route, contradiction)} of the replayed results that contradict themselves."""
    failed, cancelled, plan = _CONTRADICTIONS
    found = {}
    for route in CASES["replay"]["auth"]["routes"]:
        provider, action, method = route
        name = f"replay auth {provider}/{action}/{method}"
        found[f"{name}/timeout as failed"] = (route, failed)
        if action == "sign_in":
            continue
        found[f"{name}/cancellation"] = (route, cancelled)
        # A sign-out that succeeded with another status was refused before.
        for status in ("signed_out",) if action == "sign_out" else ("signed_out", "unknown"):
            found[f"{name}/succeeded {status} plus"] = (route, plan)
    if len(found) != _CONTRADICTING_CASES:
        raise AssertionError(f"{len(found)} contradicting cases, {_CONTRADICTING_CASES} expected.")
    return found


def _refused(route: list) -> object:
    provider, action, method = route
    # A GUI sign-in reports every unreadable frame as a protocol error.
    code = "protocol_error" if method == "gui" else "core_error"
    answer = failed_auth(provider, action, RunError(code, _REFUSAL), stream=action == "sign_in")
    return json.loads(json.dumps(reduce(SimpleNamespace(scrub=lambda text: text), answer)))


def apply(expected: dict) -> None:
    """Put the new answers into the recorded ones of one system."""
    for change in CHANGES:
        recorded = expected.get(change.case)
        if recorded is None or recorded[:2] != ["raise", change.was]:
            raise AssertionError(f"The recording no longer holds the old answer of {change.case!r}.")
        expected[change.case] = change.answer
    for case, (route, contradiction) in _contradicting().items():
        recorded = expected.get(case)
        old = recorded[-1] if isinstance(recorded, list) else recorded
        if old is None or not _CONTRADICTIONS[contradiction](old):
            raise AssertionError(f"The recording no longer holds {contradiction} in {case!r}.")
        expected[case] = _refused(route)
