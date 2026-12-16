"""Frozen approval policies and closed automatic action checks."""

from pathlib import Path
from . import _protocol_tables as tables


def refusal(data: dict) -> str | None:
    """Choose only an explicitly offered refusal, in contract order."""
    return next((x for x in ("deny", "decline", "cancel") if x in data["decisions"]), None)


def eligible(data: dict) -> str | None:
    """Require a complete one-use action with no extra authority."""
    if not data["preview_complete"] or data.get("truncated") or refusal(data) is None:
        return None
    action, kind = data["action"], data["kind"]
    fields = set(action)
    if kind == "tool":
        valid = (fields == {"tool", "input", "paths"} and bool(action["tool"])
                 and isinstance(action["input"], dict))
        choice = "allow"
    elif kind == "command":
        cwd = action.get("cwd", "")
        valid = ({"command", "cwd"} <= fields <= {"command", "cwd", "reason", "command_actions"}
                 and bool(action["command"].strip())
                 and Path(cwd).is_absolute())
        choice = "accept"
    elif kind == "file_change":
        valid = ({"changes", "grant_root"} <= fields <= {"changes", "grant_root", "reason"} and action["grant_root"] is None
                 and bool(action["changes"]))
        choice = "accept"
    else:
        return None
    return choice if valid and choice in data["decisions"] else None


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
        return "unsupported_setting", config["unavailable"]
    return None
