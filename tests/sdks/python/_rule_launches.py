"""Accepted runs and chats and the answers of an approval policy, seen by the fake CLI.

The real core runs them with the provider scripts of the session tests, so the
record holds what reached the provider and what the application was told.
"""

import asyncio
import json
import re
from pathlib import Path

import test_native_sessions as scripts
from _rule_answers import error_fields
from _rule_values import _CLAUDE_ACCOUNT, CASES, CODEX_ACCOUNT, PROVIDERS, request_fields
from _scenarios import install_fake, open_observations, write_scenario
from agent_subprocess import (
    AppToolsConfig,
    ApprovalRequest,
    ApprovalResolved,
    Client,
    CommandResult,
    RunRequest,
    SessionRequest,
    TurnFinished,
)
from agent_subprocess._models import RunSettingError
from agent_subprocess._session_events import SessionError

_IMAGE_CASE = Path(__file__).parents[2] / "conformance/cases/errors/native_tools_codex_image_open.json"
_UUID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}")
_CLIENT_VERSION = re.compile(r'("agent_subprocess", "version": )"[^"]*"')
# The core's own scratch folders, named after its process.
_CORE_TEMP = re.compile(r"""[^"'=]*provider-cli-([a-z]+)-\d+-[0-9a-f]+-\d+""")
_APP_ID = "00000000-0000-4000-8000-000000000001"


def _app_tools(recorder, directory: Path) -> AppToolsConfig:
    """The fake CLI as the application's own MCP server."""
    path = directory / "server.json"
    tools = [{"name": "ping", "inputSchema": {"type": "object"}}, {"name": "unlisted"}]
    server = {"session": {"allow_unexpected": True, "script": [
        {"expect": {"id": 1, "method": "initialize"}},
        {"send": {"jsonrpc": "2.0", "id": 1, "result": {
            "protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": True}},
            "serverInfo": {"name": "synthetic", "version": "1"}}}},
        {"expect": {"method": "notifications/initialized"}},
        {"expect": {"id": 2, "method": "tools/list"}},
        {"send": {"jsonrpc": "2.0", "id": 2, "result": {"tools": tools}}},
    ]}}
    write_scenario(path, server, "server.observations.jsonl")
    return AppToolsConfig(str(recorder.fake), args=(str(path), "--input-format", "stream-json"),
                          allowed_tools=("ping",))


def _app_script(workspace: Path) -> list:
    """The control dialogue of an app tools run up to its answer."""
    def asked(subtype):
        return {"expect": {"type": "control_request", "request": {"subtype": subtype}},
                "capture": {"id": "/request_id"}}

    def answered(body):
        return {"send": {"type": "control_response", "response": {
            "request_id": {"$var": "id"}, "subtype": "success", "response": body}}}

    def exchange(control, message, reply):
        return [
            {"send": {"type": "control_request", "request_id": control, "request": {
                "subtype": "mcp_message", "server_name": "app", "message": {"jsonrpc": "2.0", **message}}}},
            {"expect": {"type": "control_response", "response": {
                "subtype": "success", "request_id": control, "response": {"mcp_response": reply}}},
             "defer": [asked("mcp_status")["expect"]]},
        ]

    server = {"name": "app", "source": "sdk", "status": "connected", "tools": [{"name": "ping"}]}
    greeting = {"id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "claude-code", "version": "1"}}}
    poll = asked("mcp_status")
    return [
        asked("initialize"),
        *exchange("m1", greeting, {"id": 0, "result": {"capabilities": {"tools": {}},
                                                       "serverInfo": {"name": "synthetic"}}}),
        *exchange("m2", {"method": "notifications/initialized"}, {"result": {}}),
        *exchange("m3", {"id": 1, "method": "tools/list"}, {"id": 1, "result": {"tools": [{"name": "ping"}]}}),
        answered({}),
        asked("mcp_status"),
        answered({"mcpServers": []}),
        poll,
        answered({"mcpServers": [server]}),
        {"expect": {"type": "user"}, "defer": [poll["expect"]]},
        poll,
        {"send": {"type": "system", "subtype": "init", "cwd": str(workspace), "model": "claude-haiku-5-5",
                  "permissionMode": "dontAsk", "apiKeySource": "none", "session_id": _APP_ID,
                  "tools": ["mcp__app__ping"], "mcp_servers": [{"name": "app", "source": "sdk", "status": "connected"}]}},
        {"send": {"type": "result", "subtype": "success", "session_id": _APP_ID, "is_error": False,
                  "result": "Synthetic answer", "num_turns": 1, "uuid": _APP_ID}},
        answered({"mcpServers": [server]}),
    ]


def _claude_approvals(cards: list) -> list:
    steps = []
    for number, (tool, action) in enumerate(cards):
        steps.append({"send": {"type": "control_request", "request_id": f"card-{number}", "request": {
            "subtype": "can_use_tool", "tool_name": tool, "tool_use_id": f"card-{number}", "input": action}}})
        steps.append({"expect": {"type": "control_response"}})
    return steps


def _codex_approvals(workspace: Path, cards: list) -> list:
    steps = []
    for number, (kind, detail) in enumerate(cards, start=100):
        if kind == "command":
            steps.append(scripts.codex_command(number, command="touch approved.txt", cwd=str(workspace),
                                               environmentId="local", availableDecisions=detail))
        elif kind == "file_change":
            steps.extend(scripts.codex_file(number, detail, "unused")[:2])
        else:
            steps.append(scripts.codex_question(number))
        steps.append({"expect": {"id": number}})
    return steps


def _claude(recorder, mode: str, *turn) -> dict:
    """A signed-in Claude session; a chat gets its first message from the app."""
    steps = [scripts.claude_input("Synthetic."), scripts.native("claude.system_init"), *turn,
             scripts.native("claude.result")]
    scenario = scripts.claude_scenario(recorder.workspace, mode, *steps)
    store = str(recorder.root / "home" / ".claude")
    scenario["account"] = {"result": {**_CLAUDE_ACCOUNT, "configDirectory": store}}
    scenario["version"] = CASES["clis"]["current"]["claude"]
    return scenario


def _codex(recorder, operation: str, turn: list, *, ephemeral: bool) -> dict:
    """A Codex App Server session of a configured run or of a chat."""
    workspace = recorder.workspace
    opened = scripts.codex_opened(workspace)
    if ephemeral:
        opened["thread"].update(ephemeral=True, path=None)
    start = scripts.codex_preflight(recorder.root / "home" / ".codex")
    end = [*turn, scripts.codex_completed()]
    if operation == "run":
        opened.update(sandbox={"type": "readOnly", "networkAccess": False}, modelProvider="openai",
                      serviceTier="priority", instructionSources=[])
        opened["thread"]["modelProvider"] = "openai"
        script = [
            *start[:3], *scripts.rpc("account/read", 2, CODEX_ACCOUNT),
            *scripts.rpc("configRequirements/read", 3, {"requirements": None}),
            *scripts.codex_config(workspace, 4, "trusted"), *scripts.rpc("thread/start", 5, opened),
            *scripts.codex_config(workspace, 6, "trusted"),
            *scripts.rpc("collaborationMode/list", 7, {"data": []}), *scripts.codex_turn(8, "Synthetic."), *end,
        ]
    else:
        script = [
            *start, *scripts.codex_config(workspace, 3, "trusted"), *scripts.rpc("thread/start", 4, opened),
            *scripts.codex_ready(workspace), *scripts.codex_turn(7, "Synthetic."), *end,
        ]
    scenario = scripts.codex_scenario(workspace, *script)
    scenario["version"] = CASES["clis"]["current"]["codex"]
    return scenario


def _scrub(recorder, value):
    text = json.dumps(value, sort_keys=True)
    for path, label in ((recorder.workspace, "$cwd"), (recorder.root, "$root")):
        text = text.replace(json.dumps(str(path))[1:-1], label)
    text = _CLIENT_VERSION.sub(r'\1"$version"', _UUID.sub("$uuid", text))
    text = _CORE_TEMP.sub(r"$temp-\1", text)
    return json.loads(text)


def _reached(recorder, directory: Path, provider: str) -> dict:
    """The session launch and what the provider then read. Status polls are
    left out: their number depends on timing."""
    launches, received = [], []
    with open_observations(directory / f"{provider}.observations.jsonl") as log:
        for entry in map(json.loads, log):
            # A script step that lost the race with the end of the session says nothing.
            if "assertion_failed" in entry and "stdout closed" not in entry["assertion_failed"]:
                received.append({"fake_cli": entry["assertion_failed"].split(":")[0]})
            if "argv" in entry and entry["kind"] in ("session", "run"):
                launches.append(entry["argv"])
            message = entry.get("received")
            if message and message.get("request", {}).get("subtype") != "mcp_status":
                received.append(message)
    return {"argv": _scrub(recorder, launches), "received": _scrub(recorder, received)}


def _told(event) -> list | str:
    if isinstance(event, ApprovalRequest):
        return [event.kind, event.approval_kind, list(event.decisions), event.preview_complete]
    if isinstance(event, ApprovalResolved):
        return [event.kind, event.reason, event.decision]
    if isinstance(event, CommandResult):
        return [event.kind, event.outcome]
    if isinstance(event, TurnFinished):
        return [event.kind, event.outcome]
    return event.kind


async def _told_by(recorder, client, operation: str, fields: dict) -> list:
    """What the application sees of one accepted run or one turn of a chat."""
    told = []
    try:
        if operation == "run":
            async with client.start(RunRequest(**fields)) as session:
                async for event in session.events():
                    told.append(_told(event))
                result = await session.wait()
        else:
            async with await client.open_session(SessionRequest(**fields)) as session:
                events = session.events()
                async for event in events:
                    told.append(_told(event))
                    if event.kind == "session":
                        break
                    if event.kind == "finished":
                        return [*told, error_fields(event.result.error)]
                await session.send("Synthetic.")
                async for event in events:
                    told.append(_told(event))
                    if event.kind in ("turn_finished", "finished"):
                        break
                await session.close()
                async for event in events:
                    told.append(_told(event))
                return told
        error = result.error
        told.append([result.status, error_fields(error) if error else None])
    except (RunSettingError, SessionError) as error:
        told.append(recorder.failure(error))
    return told


async def _launch(recorder, name: str, operation: str, provider: str, scenario: dict, fields: dict) -> dict:
    directory = recorder.root / name
    directory.mkdir()
    executable = install_fake(directory, provider, scenario)
    client = Client(executables=dict.fromkeys(("claude", "codex"), executable))
    async with asyncio.timeout(60):
        told = await _told_by(recorder, client, operation, fields)
    # Command receipts and usage updates race with the events around them, so they go last.
    loose = [item for item in told if item == "usage" or item[0] == "command_result"]
    answer = {"told": recorder.scrub([item for item in told if item not in loose] + loose)}
    if (directory / f"{provider}.observations.jsonl").is_file():
        answer.update(_reached(recorder, directory, provider))
    return {key: recorder.outcomes.number(value) for key, value in answer.items()}


def _accepted(recorder):
    """(name, launch arguments) of each accepted run and chat."""
    for name, chosen in CASES["accepted"].items():
        operation, provider, base = name.split("/")
        fields = request_fields(provider, CASES["bases"][operation][base], chosen, str(recorder.workspace))
        directory = recorder.root / f"accepted-{operation}-{provider}-{base}"
        if base == "app":
            server = recorder.root / f"server-{operation}"
            server.mkdir()
            fields["app_tools"] = _app_tools(recorder, server)
            scenario = _claude(recorder, "manual")
            scenario["session"] = {"allow_unexpected": True, "script": _app_script(recorder.workspace)}
        elif base == "image":
            scenario = json.loads(_IMAGE_CASE.read_text("utf-8"))["fake"]["codex"]
        elif provider == "claude":
            scenario = _claude(recorder, "manual")
        else:
            scenario = _codex(recorder, operation, [], ephemeral=operation == "run")
        yield name, (directory.name, operation, provider, scenario, fields)


def _filled(value, workspace: Path):
    """A card with the workspace in place of `$cwd`."""
    return json.loads(json.dumps(value).replace("$cwd", json.dumps(str(workspace))[1:-1]))


def _policies(recorder):
    """(name, launch arguments) of each policy on runs and chats."""
    table = CASES["policy"]
    # An edit is only approved for a file that exists.
    (recorder.workspace / "existing.txt").write_text("a\n", "utf-8")
    for choice in table["choices"]:
        for operation in ("run", "open_session"):
            for provider in ("claude", "codex"):
                cards = _filled(table[provider], recorder.workspace)
                base = CASES["bases"][operation]["configured" if operation == "run" else "chat"]
                chosen = {"approval_policy": choice}
                if operation == "open_session":
                    chosen["session"] = "ephemeral"
                fields = request_fields(provider, base, chosen, str(recorder.workspace))
                if provider == "claude":
                    scenario = _claude(recorder, "manual", *_claude_approvals(cards))
                else:
                    scenario = _codex(recorder, operation, _codex_approvals(recorder.workspace, cards),
                                      ephemeral=True)
                name = f"{operation}/{provider}/{choice}"
                yield name, (name.replace("/", "-"), operation, provider, scenario, fields)


async def record_launches(recorder) -> dict:
    """The sections accepted and policy."""
    result = {}
    for section, cases in (("accepted", _accepted), ("policy", _policies)):
        jobs = dict(cases(recorder))
        # The scripts of one provider share a native session id, which has one writer.
        turns = {provider: asyncio.Lock() for provider in PROVIDERS}

        async def one(job):
            async with turns[job[2]]:
                return await _launch(recorder, *job)

        answers = await asyncio.gather(*(one(job) for job in jobs.values()))
        result[section] = dict(zip(jobs, answers, strict=True))
    return result
