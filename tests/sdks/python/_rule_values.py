"""Build requests and provider fakes from tests/conformance/rules/cases.json."""

import json
from itertools import combinations
from pathlib import Path

from _repository import REPOSITORY
from _scenarios import ANSWER, CODEX_ACCOUNT, READ_PROMPT, write_scenario
from agent_subprocess import AppToolsConfig, AppToolsServers, ImageInput, Prompt, ReportSpec, ReportType

RULES = REPOSITORY / "tests" / "conformance" / "rules"
CASES = json.loads((RULES / "cases.json").read_text("utf-8"))
RECORDING = RULES / "recording.json"
PROVIDERS = ("claude", "codex")
# Any small valid bytes: the image is refused or forwarded, never decoded here.
_IMAGE = b"\x89PNG\r\n\x1a\nsynthetic"
_INVALID = {"nan": float("nan"), "inf": float("inf"), "bigint": 10**400, "surrogate": "a\udc80"}
_CLAUDE_ACCOUNT = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}


class Text(str):
    """A str subclass, which some settings accept and others refuse."""


def value(spec, workspace: str):
    """One table value as the Python object an app would pass."""
    if isinstance(spec, list):
        return [value(item, workspace) for item in spec]
    if spec == "$cwd":
        return workspace
    if not isinstance(spec, dict):
        return spec
    kind, content = next(iter(spec.items()))
    if kind == "$text":
        return Text(content)
    if kind == "$tuple":
        return tuple(value(item, workspace) for item in content)
    if kind == "$pairs":
        return {key: value(item, workspace) for key, item in content}
    if kind == "$long":
        return "x" * content
    if kind == "$invalid":
        return _INVALID[content]
    if kind == "$path":
        return Path(value(content, workspace))
    if kind == "$image":
        return Prompt.text(value(content, workspace), images=[ImageInput.from_bytes(_IMAGE)] * spec.get("$count", 1))
    if kind == "$reports":
        return ReportSpec((ReportType("done", {"ok": "boolean"}),) if content else ())
    if kind == "$app":
        return _app(content, workspace)
    if kind == "$servers":
        return AppToolsServers({name: _app(item, workspace) for name, item in content.items()})
    raise ValueError(f"Unknown marker {kind} in cases.json.")


def _app(fields: dict, workspace: str) -> AppToolsConfig:
    command = fields.get("command", str(Path(workspace) / "synthetic-server"))
    rest = {key: value(item, workspace) for key, item in fields.items() if key != "command"}
    return AppToolsConfig(command, **rest)


def request_fields(provider: str, base: dict, chosen: dict, workspace: str) -> dict:
    """The keyword arguments of one request: its base with the chosen settings."""
    fields = {"provider": provider, **base, **chosen}
    result = {name: value(spec, workspace) for name, spec in fields.items()}
    if type(result.get("prompt")) is str:
        result["prompt"] = Prompt.text(result["prompt"])
    return result


def single_cases(operation: str, base: dict):
    """Each setting with each of its values, as (setting, index, chosen)."""
    for name, values in CASES["settings"][operation].items():
        for index, spec in enumerate(values):
            yield name, index, {name: spec}


def pair_cases(operation: str):
    """Every two settings with their representative values, as (key, row, column, chosen)."""
    settings = CASES["settings"][operation]
    for first, second in combinations(settings, 2):
        for row, left in enumerate(settings[first][: CASES["pair_values"]]):
            for column, right in enumerate(settings[second][: CASES["pair_values"]]):
                yield f"{first}+{second}", row, column, {first: left, second: right}


def scenario(provider: str, cli: dict) -> dict:
    """A fake CLI that answers discovery, account and one run."""
    signed_in = cli.get("signed_in", True)
    result = {"version": cli[provider]}
    if provider == "claude":
        account = _CLAUDE_ACCOUNT if signed_in else {"loggedIn": False}
        result["agents"] = {"result": []}
        init = {"type": "system", "subtype": "init", "session_id": "test-session", "model": "test-model",
                "tools": [], "mcp_servers": []}
        done = {"type": "result", "subtype": "success", "is_error": False, "result": "Ready."}
        result["run"] = {"steps": [READ_PROMPT, {"emit": init}, {"emit": done}]}
        # A configured run and a chat talk the control protocol. Refusing its first
        # request ends them at once: the settings have passed every rule by then.
        result["session"] = {
            "select_argv": {"options": {"--input-format": "stream-json"}},
            "allow_unexpected": True,
            "script": [
                {"expect": {"type": "control_request"}},
                {"send": {"type": "control_response", "response": {
                    "request_id": "initialize", "subtype": "error", "error": "synthetic"}}},
            ],
        }
    else:
        account = CODEX_ACCOUNT if signed_in else {"account": None, "requiresOpenaiAuth": True}
        result["run"] = {"steps": [READ_PROMPT, *ANSWER]}
    result["account"] = {"result": account}
    if cli.get("omit_help"):
        result["help"] = {"raw": "Usage: synthetic\n"}
    return result


def executables(root: Path, fake: Path, cli: dict | None, observe: str) -> dict:
    """The override pair for one CLI variant; a missing variant names no file."""
    result = {}
    for provider in PROVIDERS:
        if cli is None:
            result[provider] = str(root / f"absent-{provider}")
            continue
        path = root / f"{observe}.{provider}.json"
        write_scenario(path, scenario(provider, cli), f"{observe}.observations.jsonl")
        result[provider] = (str(fake), str(path))
    return result
