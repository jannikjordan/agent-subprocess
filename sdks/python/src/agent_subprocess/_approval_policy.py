"""Frozen approval policies and core-qualified choice selection."""

from . import _protocol_tables as tables


def refusal(data: dict) -> str | None:
    """Choose only an explicitly offered refusal, in contract order."""
    return next((x for x in ("deny", "decline", "cancel") if x in data["decisions"]), None)


def eligible(data: dict) -> str | None:
    """Select the sole one-use choice qualified and offered by the core."""
    if refusal(data) is None:
        return None
    choices = [choice for choice in ("allow", "accept") if choice in data["decisions"]]
    return choices[0] if len(choices) == 1 else None


def decision(policy: str, data: dict) -> str | None:
    """Resolve an explicit standing decision without a default grant."""
    return (eligible(data) if policy == "auto_approve" else None) or refusal(data)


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
