"""Build requests and provider fakes from tests/conformance/rules/cases.json."""

import json
import time
from itertools import combinations
from pathlib import Path

from _repository import REPOSITORY
from _scenarios import ANSWER, CODEX_ACCOUNT, READ_PROMPT, write_scenario
from agent_subprocess import AppToolsConfig, AppToolsServers, ImageInput, Prompt, ReportSpec, ReportType
from test_admission import png

RULES = REPOSITORY / "tests" / "conformance" / "rules"
CASES = json.loads((RULES / "cases.json").read_text("utf-8"))
RECORDING = RULES / "recording.json"
PROVIDERS = ("claude", "codex")
_IMAGE = png()
_INVALID = {"nan": float("nan"), "inf": float("inf"), "bigint": 10**400, "surrogate": "a\udc80"}
_CLAUDE_ACCOUNT = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}


class Text(str):
    """A str subclass, which some settings accept and others refuse."""


_READS = 50


def _write_once(path: Path, data: bytes) -> None:
    """Every case of one size names the same file: writing it again would truncate
    it under a reader, which Windows refuses."""
    if not path.exists():
        path.write_bytes(data)


def _image_of(path: Path, written: bool) -> ImageInput:
    """The image of a file, asked again where Windows refused to open it because
    another case's process was writing into one of its folders at that moment."""
    for _ in range(_READS - 1 if written else 0):
        try:
            return ImageInput.from_path(path)
        except OSError:
            time.sleep(0.1)
    return ImageInput.from_path(path)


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
        return {value(key, workspace): value(item, workspace) for key, item in content}
    if kind == "$long":
        return "x" * content
    if kind == "$wide":
        # Two bytes each, so the byte limit is reached before the character one.
        return "\u00e9" * content
    if kind == "$odd":
        # One byte more than `$wide`, to sit exactly one over a byte limit.
        return "\u00e9" * content + "x"
    if kind == "$invalid":
        return _INVALID[content]
    if kind == "$path":
        return Path(value(content, workspace))
    if kind == "$image":
        image = bytes(spec["$bytes"]) if "$bytes" in spec else _IMAGE
        return Prompt.text(value(content, workspace), images=[ImageInput.from_bytes(image)] * spec.get("$count", 1))
    if kind == "$lazy_images":
        # No length to check ahead, so the count is found while iterating.
        return Prompt.text("x", images=(ImageInput.from_bytes(_IMAGE) for _ in range(content)))
    if kind == "$raw_images":
        return Prompt.text("x", images=content)
    if kind == "$image_path":
        return ImageInput.from_path(content)
    if kind == "$image_file":
        # Read from disk as an app's own file: the size limits of that reader.
        path = Path(workspace) / f"image-{content}.png"
        if content is not None:
            _write_once(path, _IMAGE if content == 1 else b"x" * content)
        return Prompt.text("x", images=[_image_of(path, content is not None)])
    if kind == "$prompt_file":
        path = Path(workspace) / f"prompt-{content}.txt"
        if content is not None:
            _write_once(path, b"x" * content)
        return Prompt.from_file(path)
    if kind == "$report_spec":
        return ReportSpec(content)
    if kind == "$report_fields":
        return ReportSpec((ReportType("done", content),))
    if kind == "$raw_servers":
        return AppToolsServers(content)
    if kind == "$tool_servers":
        server = {"allowed_tools": {"$tuple": ["ping"]}}
        return AppToolsServers({"one": _app(server, workspace)}, native_tools=content)
    if kind == "$names":
        return tuple(f"name_{number}" for number in range(content))
    if kind == "$tags":
        return {f"k{number}": "x" * size for number, size in enumerate(content)}
    if kind == "$many_servers":
        server = {"allowed_tools": {"$tuple": ["ping"]}}
        return AppToolsServers({f"app{number}": _app(server, workspace) for number in range(content)})
    if kind == "$reports":
        return ReportSpec((ReportType("done", {"ok": "boolean"}),) if content else ())
    if kind == "$app":
        return _app(content, workspace)
    if kind == "$servers":
        return AppToolsServers({name: _app(item, workspace) for name, item in content.items()})
    raise ValueError(f"Unknown marker {kind} in cases.json.")


def _app(fields: dict, workspace: str) -> AppToolsConfig:
    command = fields.get("command", str(Path(workspace) / "synthetic-server"))
    rest = {key: value(item, workspace) for key, item in fields.items() if key not in ("command", "$fill")}
    if total := fields.get("$fill"):
        # The command holds this machine's folder, so one argument fills up to the given size.
        used = sum(len(text.encode()) for text in (command, *rest["allowed_tools"]))
        rest["args"] = ("x" * (total - used),)
    return AppToolsConfig(command, **rest)


def request_fields(provider: str, base: dict, chosen: dict, workspace: str) -> dict:
    """The keyword arguments of one request: its base with the chosen settings."""
    fields = {"provider": provider, **base, **chosen}
    result = {name: value(spec, workspace) for name, spec in fields.items()}
    if type(result.get("prompt")) is str:
        result["prompt"] = Prompt.text(result["prompt"])
    return result


def values(operation: str, name: str) -> list:
    """The values of one setting: its kinds, then the sizes around its limits."""
    return [*CASES["settings"][operation][name], *CASES["limits"][operation].get(name, ())]


def single_cases(operation: str, base: dict):
    """Each setting with each of its values, as (setting, index, chosen)."""
    for name in CASES["settings"][operation]:
        for index, spec in enumerate(values(operation, name)):
            yield name, index, {name: spec}


def pair_cases(operation: str):
    """Two settings at once, as (key, row, column, chosen).

    A pair listed under `meeting` meets in a rule and takes every value of both.
    Every other pair takes the values under `refused`, one per check that can
    refuse a setting, which shows the order of the checks.
    """
    settings = CASES["settings"][operation]
    meeting = {frozenset((first, second)) for first, others in CASES["meeting"][operation].items() for second in others}
    for first, second in combinations(settings, 2):
        if frozenset((first, second)) in meeting:
            left, right = settings[first], settings[second]
        else:
            left, right = ([settings[name][index] for index in CASES["refused"][operation][name]]
                           for name in (first, second))
        for row, one in enumerate(left):
            for column, other in enumerate(right):
                yield f"{first}+{second}", row, column, {first: one, second: other}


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


def observations_name(observe: str, provider: str) -> str:
    """The observations file of one provider's fake under one override pair."""
    return f"{observe}.{provider}.observations.jsonl"


def executables(root: Path, fake: Path, cli: dict | None, observe: str) -> dict:
    """The override pair for one CLI variant; a missing variant names no file."""
    result = {}
    for provider in PROVIDERS:
        if cli is None:
            result[provider] = str(root / f"absent-{provider}")
            continue
        path = root / f"{observe}.{provider}.json"
        # A file of its own: probes of both providers run at once, and on Windows the
        # fake CLI cannot open observations another fake is replacing.
        write_scenario(path, scenario(provider, cli), observations_name(observe, provider))
        result[provider] = (str(fake), str(path))
    return result
