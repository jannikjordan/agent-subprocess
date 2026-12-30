"""The generated tables of feature status and native tools, a part of `gen_protocol_tables.py`.

Each function takes the generator's schema reader or evidence file, so there is one of each.
"""

import json
import re
from pathlib import Path

# A minimum version as a route names it: three numbers, nothing after them.
RELEASE = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+")


def discovery_scopes(load) -> dict:
    """The discovery features that not every run or chat status lists: `run` or
    `chat` alone, or only where a question selects them."""
    common = load("common")
    scopes = common["x-discovery-scopes"]
    if not set(scopes) <= set(common["x-discovery-features"]) or not set(scopes.values()) <= {"run", "chat", "selected"}:
        raise ValueError("Invalid discovery feature scope")
    return scopes


def model_operation(load) -> str:
    """The inventory operation that a request for models without one, or with it, is asked as."""
    inventory = load("list-providers")
    operation = inventory["x-model-operations"]["asked_without_or_with"]
    if operation not in inventory["properties"]["operation"]["enum"]:
        raise ValueError(f"x-model-operations names no inventory operation: {operation}")
    return operation


# The provider and profiles that a launch and decoder mapping exist for.
NATIVE_TOOL_MAPPINGS = {
    "web_search": ("claude", ("prompt_only", "workspace_read")),
    "image_generation": ("codex", ("prompt_only",)),
}


def native_tool_candidates(load, evidence: Path) -> tuple:
    """Routes approved for runtime checks: key, minimum version, live status."""
    keys = ("tool", "provider", "os", "operation", "permissions", "retention")
    rows = json.loads(evidence.read_text(encoding="utf-8"))["native_tool_candidates"]
    candidates = {}
    for row in rows:
        key = tuple(row[name] for name in keys)
        tool, provider, os, operation, permissions, retention = key
        minimum, receipt = row.get("minimum"), row.get("receipt")
        mapped, profiles = NATIVE_TOOL_MAPPINGS.get(tool, (None, ()))
        # A registry row cannot activate a tool without a launch and decoder mapping.
        if (provider != mapped or provider not in native_tool_rules(load)["tools"].get(tool, ())
                or os not in ("darwin", "linux", "win32") or operation != "run"
                or permissions not in profiles
                or (permissions == "workspace_read" and os != "darwin")
                or retention != "ephemeral" or set(row) - {*keys, "minimum", "receipt"}
                or minimum is not None and not RELEASE.fullmatch(minimum)
                or receipt is not None and not receipt.strip()
                or key in candidates):
            raise ValueError(f"Invalid native tool route: {key}")
        candidates[key] = (None if minimum is None else tuple(map(int, minimum.split("."))), receipt is not None)
    return tuple((*key, *facts) for key, facts in candidates.items())


def native_tool_rules(load) -> dict:
    """Read the shared native tool catalog and check its selector domain."""
    rules = load("common")["x-native-tool-rules"]
    names = load("common")["$defs"]["native_tools"]["items"]["enum"]
    if list(rules["tools"]) != names or any(
        not set(providers) <= {"codex", "claude"} for providers in rules["tools"].values()
    ):
        raise ValueError("Native tool catalog and selector domain disagree")
    return rules
