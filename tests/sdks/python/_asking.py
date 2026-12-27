"""Ask the real core what a run entry does with a request before it has a handle."""

import os
from unittest.mock import patch

from _binaries import real_core
from _run_fixture_rules import HOOK_PREFIX

from agent_subprocess import RunError, RunRequest, SessionRequest
from agent_subprocess._core_operations import RunOperation, SessionOperation
from agent_subprocess._run_check import check_now, raise_refusal, refusal_result
from agent_subprocess._run_rules import host_os


def own_rows(*systems: str) -> tuple[str]:
    """The row of `systems` for the system this test runs on. The core decides for
    its own system, so the other rows run on theirs."""
    host = host_os()
    assert host in systems, f"no row for {host}"
    return (host,)


def preflight(request: RunRequest) -> None:
    """Raise the core's refusal of `request` as `Client.run` and `start` do."""
    operation = RunOperation("asking", request, None)
    answer = check_now(real_core(), "asking", operation.check_frame(), request.deadline_seconds)
    if isinstance(answer, RunError) or refusal_result(answer) and answer.refusal["raise_as"] == "result":
        raise AssertionError(f"not an entry answer: {answer!r}")
    raise_refusal(answer)


def chat_refusal(request: SessionRequest) -> RunError | None:
    """What the core refuses this chat with, however `open_session` shows it."""
    operation = SessionOperation("asking", request, None)
    answer = check_now(real_core(), "asking", operation.check_frame(), 30)
    assert not isinstance(answer, RunError), answer
    return refusal_result(answer)


def evidence_off(*rows: str):
    """The debug core without the evidence of the "provider:feature" rows."""
    return patch.dict(os.environ, {HOOK_PREFIX + "EVIDENCE_OFF": ",".join(rows)})
