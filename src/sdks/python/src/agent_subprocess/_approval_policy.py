"""Frozen approval policies and the answer the core gives to a card."""

from . import _protocol_tables as tables


def offered_decision(data: dict) -> str | None:
    """The core's answer to a card under the policy, if the card offers it."""
    choice = data.get("policy_decision")
    return choice if choice in data["decisions"] else None


def check(policy, *, operation, provider, mode, retention, os=None):
    """Return the shared static failure before any transport or discovery."""
    from ._run_rules import host_os
    config = tables.APPROVAL_POLICY
    if policy is None:
        return None
    if type(policy) is not str or policy not in config["values"]:
        return "invalid_request", config["invalid"]
    if mode not in config["modes"]:
        return "unsupported_setting", config["elevated"]
    row = (operation, provider, host_os() if os is None else os, mode, retention, policy)
    if row not in tables.POLICY_EVIDENCE:
        return "unsupported_setting", tables.POLICY_DISABLED.get(row, config["unavailable"])
    return None
