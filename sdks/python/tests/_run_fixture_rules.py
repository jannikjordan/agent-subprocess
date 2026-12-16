"""Test-only run evidence shared by fake-core and fake-CLI fixtures."""

import os

from agent_subprocess import _run_rules

HOOK_PREFIX = "AGENT_SUBPROCESS_CORE_TEST_"


def fixture_preflight(request, *, fake_core=False):
    """Use explicit fixture evidence without changing production preflight."""
    def eligible(feature, mode):
        if f"{mode.provider}:{feature}" in os.environ.get(HOOK_PREFIX + "EVIDENCE_OFF", "").split(","):
            return False
        if fake_core:
            return True
        if os.environ.get(HOOK_PREFIX + "FIXTURE_CLI") and mode.permissions == "prompt_only" and mode.retention == "ephemeral":
            return True
        return _run_rules.verified(feature, mode)
    _run_rules.preflight(request, eligible=eligible)
