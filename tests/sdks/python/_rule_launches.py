"""Accepted runs and chats and the answers of an approval policy, seen by the fake CLI.

The real core runs them with the provider scripts of the session tests, so the
record holds what reached the provider and what the application was told.
"""

import asyncio
import contextlib
import dataclasses
import json
import re
from pathlib import Path

import test_native_sessions as scripts
from _rule_answers import UNLISTED_MODELS, error_fields, settle, tracked
from _rule_usage import _codex as usage_dialogue
from _rule_values import _CLAUDE_ACCOUNT, CASES, CODEX_ACCOUNT, request_fields, values
from _rule_values import scenario as provider_scenario
from _scenarios import install_fake, open_observations, wait_until, write_scenario
from agent_subprocess import (
    AppToolsConfig,
    AppToolsServers,
    ApprovalRequest,
    ApprovalResolved,
    Client,
    CommandResult,
    RunRequest,
    SessionRequest,
    SessionState,
    SessionFinished,
    TurnFinished,
)
from agent_subprocess._models import RunSettingError
from agent_subprocess._session_events import SessionError

_IMAGE_CASE = Path(__file__).parents[2] / "conformance/cases/errors/native_tools_codex_image_open.json"
_UUID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}")
_CLIENT_VERSION = re.compile(r'("agent_subprocess", "version": )"[^"]*"')
# The core's own scratch folders, named after its process.
# The lookbehind starts a match only at the head of a path: without it a long
# prompt is scanned once per character.
_CORE_TEMP = re.compile(r"""(?<![^"'=])[^"'=]*provider-cli-([a-z]+)-\d+-[0-9a-f]+-\d+""")
# A run of `A` is how an image of zero bytes looks in base64.
_LONG = re.compile(r"(x{200,}|A{200,}|\\u0001{200,})")
_APP_ID = "00000000-0000-4000-8000-000000000001"
# What Claude calls each approval mode in its report.
_CLAUDE_MODES = {"ask": "manual", "plan": "plan", "accept_edits": "acceptEdits", "auto_review": "auto",
                 "full_access": "bypassPermissions"}
# The ids the fixtures name. Any other UUID is one the SDK or the core made up.
_KNOWN_IDS = frozenset({_APP_ID, scripts.CLAUDE_ID, scripts.CODEX_ID, scripts.CODEX_TURN,
                        *(text for text in CASES["settings"]["open_session"]["resume_session_id"]
                          if type(text) is str)})
# Launches side by side; more of them miss the core's deadlines on a slow machine.
_LAUNCHES = 6
_EITHER = "$either message"
_ENDED = "The session has ended."
# How long a chat waits, before it closes, for the fake to record a request. It is
# below the 10 s the fake waits for the end of its input, so a core which never asks
# ends as differences from the recording, not as a broken fixture.
_RECORDED_SECONDS = 5
# What a script sees when the session ends before it does.
_LATE = ("stdout closed", '"subtype":"interrupt"')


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
            started, asked = scripts.codex_file(number, detail, "unused")[:2]
            # A stated reason asks for more than the patch, which no policy accepts.
            asked["send"]["params"]["reason"] = None
            steps.extend((started, asked))
        else:
            steps.append(scripts.codex_question(number))
        steps.append({"expect": {"id": number}})
    return steps


def _claude(recorder, mode: str, *turn, prompt: str = "Synthetic.", resume: str | None = None) -> dict:
    """A signed-in Claude session; a chat gets its first message from the app."""
    steps = [scripts.claude_input(prompt, resume or "default"), scripts.native("claude.system_init"), *turn,
             scripts.native("claude.result")]
    scenario = scripts.claude_scenario(recorder.workspace, mode, *steps)
    store = str(recorder.root / "home" / ".claude")
    scenario["account"] = {"result": {**_CLAUDE_ACCOUNT, "configDirectory": store}}
    scenario["version"] = CASES["clis"]["current"]["claude"]
    return _resumed(scenario, scripts.CLAUDE_ID, resume) if resume else scenario


def _codex(recorder, operation: str, turn: list, *, ephemeral: bool, prompt: str = "Synthetic.",
           resume: str | None = None, mode: str = "ask", chosen: dict | None = None) -> dict:
    """A Codex App Server session of a configured run or of a chat, new or resumed."""
    workspace = recorder.workspace
    opened = scripts.codex_opened(workspace, resume=bool(resume), mode=mode)
    chosen = chosen or {}
    # The reply repeats the model and effort the request chose.
    if type(chosen.get("model")) is str:
        opened["model"] = chosen["model"]
    if type(chosen.get("effort")) is str:
        opened["reasoningEffort"] = chosen["effort"]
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
            *scripts.rpc("collaborationMode/list", 7, {"data": []}), *scripts.codex_turn(8, prompt), *end,
        ]
    elif resume:
        script = [
            *start, *scripts.codex_config(workspace, 3, "trusted"),
            *scripts.rpc("thread/resume", 4, opened), *scripts.codex_ready(workspace),
            *scripts.codex_loaded(scripts.codex_thread(workspace)), *scripts.codex_turn(8, "Synthetic."), *end,
        ]
    else:
        # A chat with a title names its thread before the first turn.
        naming = scripts.rpc("thread/name/set", 7, {}) if chosen.get("title") else []
        script = [
            *start, *scripts.codex_config(workspace, 3, "trusted"), *scripts.rpc("thread/start", 4, opened),
            *scripts.codex_ready(workspace), *naming,
            *scripts.codex_turn(8 if naming else 7, "Synthetic."), *end,
        ]
    scenario = scripts.codex_scenario(workspace, *script)
    scenario["version"] = CASES["clis"]["current"]["codex"]
    return _resumed(scenario, scripts.CODEX_ID, resume) if resume else scenario


def _resumed(scenario: dict, fixture_id: str, resume: str) -> dict:
    """The fixture dialogue of the session the request resumes."""
    scenario = json.loads(json.dumps(scenario).replace(fixture_id, resume))
    # The templates of the provider's messages name the thread too.
    scenario["session"]["vars"]["thread_id"] = resume
    return scenario


def _scrub(recorder, value):
    text = json.dumps(value, sort_keys=True)
    for path, label in ((recorder.workspace, "$cwd"), (recorder.root, "$root")):
        # A path can sit in a string inside a string, escaped once more each time.
        forms = [str(path)]
        for _ in range(3):
            forms.append(json.dumps(forms[-1])[1:-1])
        for form in reversed(forms[1:]):
            text = text.replace(form, label)
    text = _CLIENT_VERSION.sub(r'\1"$version"', _UUID.sub(
        lambda found: found[0] if found[0] in _KNOWN_IDS else "$uuid", text))
    text = _CORE_TEMP.sub(r"$temp-\1", text)
    text = _LONG.sub(lambda found: f"$long {len(found[0])}", text)
    return json.loads(text)


def _entries(observed: Path) -> list:
    """What the fake has recorded so far."""
    if not observed.is_file():
        return []
    with open_observations(observed) as log:
        return [json.loads(line) for line in log]


async def _context_asked(observed: Path) -> None:
    """Wait until the fake has recorded the request a Claude chat makes after a
    turn: it reads apart from its script, and a close can outrun it. A request
    that never comes ends the wait, and the recording then differs."""
    await wait_until(lambda: any(entry.get("received", {}).get("request", {}).get("subtype") == "get_context_usage"
                                 for entry in _entries(observed)), _RECORDED_SECONDS)


def _reached(recorder, directory: Path, provider: str) -> dict:
    """The session launch and what the provider then read. Status polls and the
    interrupt of a closing session are left out: they depend on timing."""
    launches, received = [], []
    for entry in _entries(directory / f"{provider}.observations.jsonl"):
        # A script step that lost the race with the end of the session says nothing.
        # A broken fixture answers nothing about the SDK, so it is never recorded.
        if "assertion_failed" in entry and not any(
                known in entry["assertion_failed"] for known in (*_LATE, UNLISTED_MODELS)):
            raise RuntimeError(f"The fake CLI did not get what {directory.name} scripts: {entry['assertion_failed']}")
        if "argv" in entry and entry["kind"] in ("session", "run"):
            launches.append(entry["argv"])
        message = entry.get("received")
        if message and message.get("request", {}).get("subtype") not in ("mcp_status", "interrupt"):
            received.append(message)
    return {"argv": _scrub(recorder, launches), "received": _scrub(recorder, received)}


def _told(event) -> list:
    """The class of one event, which an application matches on, and what it says."""
    named = [type(event).__name__, event.kind]
    if isinstance(event, ApprovalRequest):
        return [*named, event.approval_kind, list(event.decisions), event.preview_complete]
    if isinstance(event, ApprovalResolved):
        return [*named, event.reason, event.decision]
    if isinstance(event, CommandResult):
        return [*named, event.outcome]
    if isinstance(event, TurnFinished):
        return [*named, event.outcome, None if event.error is None else error_fields(event.error)]
    if isinstance(event, SessionState):
        return [*named, event.native_session_id]
    if isinstance(event, SessionFinished):
        return [*named, event.result.status, event.result.native_session_id]
    return named


async def _told_by(recorder, client, operation: str, fields: dict, asked: Path | None) -> list:
    """What the application sees of one accepted run or one turn of a chat.
    `asked` is where a Claude fake records its input."""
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
                if asked and isinstance(event, TurnFinished) and event.outcome == "completed":
                    await _context_asked(asked)
                await session.close()
                async for event in events:
                    told.append(_told(event))
                return told
        error = result.error
        told.append([result.status, error_fields(error) if error else None])
    except (RunSettingError, SessionError) as error:
        turn = next((item[3] for item in told if item[1:3] == ["turn_finished", "failed"]), None)
        told.append(recorder.failure(error))
        # Closing after a failed turn races with the end of the session: the message
        # is the turn's or the session's. Any other one is kept, and differs.
        if turn and told[-1][3] in (recorder.scrub(turn)[1], _ENDED):
            told[-1][3] = _EITHER
    return told


async def _launch(recorder, name: str, operation: str, provider: str, scenario: dict, fields: dict) -> dict:
    directory = recorder.root / name
    directory.mkdir()
    if "app_tools" in fields:
        fields = dict(fields, app_tools=_served(recorder, fields["app_tools"], directory))
    executable = install_fake(directory, provider, scenario)
    client = Client(executables=dict.fromkeys(("claude", "codex"), executable))
    with tracked():
        async with asyncio.timeout(60):
            asked = directory / "claude.observations.jsonl" if provider == "claude" else None
            told = await _told_by(recorder, client, operation, fields, asked)
        await settle()
    # Command receipts and usage updates race with the events around them, so they go last.
    loose = [item for item in told if item[1] in ("usage", "command_result")]
    answer = {"told": recorder.scrub([item for item in told if item not in loose] + loose)}
    if (directory / f"{provider}.observations.jsonl").is_file():
        answer.update(_reached(recorder, directory, provider))
    return {key: recorder.outcomes.number(value) for key, value in answer.items()}


def _accepted(recorder, only: str):
    """(name, launch arguments) of each accepted run and chat of one provider."""
    for name, chosen in CASES["accepted"].items():
        operation, provider, base = name.split("/")
        if provider != only:
            continue
        fields = request_fields(provider, CASES["bases"][operation][base], chosen, str(recorder.workspace))
        if base in ("app", "image"):
            scenario = _scenario_of(recorder, operation, provider, base, fields)
        elif provider == "claude":
            scenario = _claude(recorder, "manual")
        else:
            scenario = _codex(recorder, operation, [], ephemeral=operation == "run")
        spec = {**CASES["bases"][operation][base], **chosen}
        yield name, (f"accepted-{operation}-{provider}-{base}", operation, provider, scenario, fields, spec)


def _filled(value, workspace: Path):
    """A card with the workspace in place of `$cwd`."""
    return json.loads(json.dumps(value).replace("$cwd", json.dumps(str(workspace))[1:-1]))


def _policies(recorder, provider: str):
    """(name, launch arguments) of each policy on runs and chats."""
    table = CASES["policy"]
    # An edit is only approved for a file that exists.
    (recorder.workspace / "existing.txt").write_text("a\n", "utf-8")
    for choice in table["choices"]:
        for operation in ("run", "open_session"):
            for provider in (provider,):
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
                yield name, (name.replace("/", "-"), operation, provider, scenario, fields, {**base, **chosen})


def _served(recorder, apps, directory: Path):
    """The app's servers of a request, each one the fake CLI."""
    fake = _app_tools(recorder, directory)

    def served(app):
        return dataclasses.replace(app, command=fake.command, args=fake.args)

    if isinstance(apps, AppToolsServers):
        return AppToolsServers({name: served(app) for name, app in apps.servers.items()})
    return served(apps)


def _singles(recorder, sections: dict, provider: str):
    """(name, launch arguments) of every accepted value of each single setting on each base."""
    for operation in ("run", "open_session"):
        for base_name, base in CASES["bases"][operation].items():
            answers = sections[operation][f"{provider}/{base_name}"]["single"]
            for name, numbers in answers.items():
                for index, number in enumerate(numbers):
                    outcome = recorder.outcomes.items[number]
                    # Entry points that differ are recorded per entry; `start` is one of them.
                    outcome = outcome["start"] if type(outcome) is dict else outcome
                    spec = values(operation, name)[index]
                    # A value refused before any provider process has nothing to show,
                    # and a fake CLI cannot take a prompt or an option of a mebibyte.
                    text = json.dumps(spec)
                    if outcome[0] == "raise" or not outcome[-1] or "$long" in text or "$bytes" in text:
                        continue
                    fields = request_fields(provider, base, {name: spec}, str(recorder.workspace))
                    case = f"{operation}/{provider}/{base_name}/{name}={index}"
                    directory = f"single-{operation}-{provider}-{base_name}-{name}-{index}"
                    yield case, (directory, operation, provider,
                                 _scenario_of(recorder, operation, provider, base_name, fields), fields,
                                 {**base, name: spec})


def _refusing() -> dict:
    """A Codex CLI that refuses the first request, for a route whose dialogue is not scripted."""
    scenario = provider_scenario("codex", CASES["clis"]["current"])
    scenario["session"] = {"script": [
        {"expect": {"method": "initialize"}},
        {"send": {"id": 1, "error": {"code": -32603, "message": "synthetic"}}},
        {"expect_eof": True},
    ]}
    return scenario


def _unreported(provider: str) -> dict:
    """A CLI that names no account folder, so a run that binds a store ends at its sign-in check."""
    scenario = provider_scenario(provider, CASES["clis"]["current"])
    scenario["account"].pop("report_config_dir", None)
    return scenario


def _scenario_of(recorder, operation: str, provider: str, base_name: str, fields: dict) -> dict:
    """The provider dialogue one request leads to."""
    prompt = getattr(fields.get("prompt"), "content", "Synthetic.")
    resume = fields.get("resume_session_id")
    if base_name == "image" and "native_tools" in fields:
        dialogue = _IMAGE_CASE.read_text("utf-8").replace("Synthetic task input.", json.dumps(prompt)[1:-1])
        return json.loads(dialogue)["fake"]["codex"]
    if provider == "codex" and fields.get("max_used_percent"):
        return usage_dialogue(recorder.workspace, 40)
    # An image reaches Codex through a dialogue no fixture scripts: its launch is the record.
    if provider == "codex" and getattr(fields.get("prompt"), "images", ()):
        return _refusing()
    # A run without a configured profile asks the CLI once; the others hold a dialogue.
    permissions = fields.get("permissions", "prompt_only" if operation == "run" else "user_cli")
    if permissions in ("prompt_only", "workspace_read"):
        if fields.get("max_used_percent") is not None:
            return _unreported(provider)
        return provider_scenario(provider, CASES["clis"]["current"])
    if permissions == "app_tools":
        apps = fields.get("app_tools")
        # The app dialogue names one server, its one tool and no native tool. Other app
        # settings end at the first control request: their launch is what differs.
        if not (isinstance(apps, AppToolsConfig) and tuple(apps.allowed_tools) == ("ping",) and not apps.native_tools):
            return _unreported(provider)
        scenario = _claude(recorder, "manual")
        scenario["session"] = {"allow_unexpected": True, "script": _app_script(recorder.workspace)}
        return scenario
    resume = resume if type(resume) is str and _UUID.fullmatch(resume) else None
    mode = fields.get("approval_mode", "ask")
    # Plan mode and a model alias take a Codex dialogue no fixture scripts either.
    if provider == "codex" and (mode == "plan" or fields.get("model") == "gpt"):
        return _refusing()
    if provider == "claude":
        return _claude(recorder, _CLAUDE_MODES.get(mode, "manual"), prompt=prompt, resume=resume)
    return _codex(recorder, operation, [], ephemeral=fields.get("session") != "persistent" and not resume,
                  prompt=prompt, resume=resume if operation == "open_session" else None, mode=mode,
                  chosen=fields)


async def record_launches(recorder, sections: dict, provider: str, shard: tuple[int, int]) -> dict:
    """The sections accepted and policy. `sections` holds the answers to the settings.
    `shard` is (which part, of how many) of the launches this process asks."""
    # The session scripts share one native session id, which has one writer.
    writer = asyncio.Lock()
    slots = asyncio.Semaphore(_LAUNCHES)

    made: dict[str, asyncio.Future] = {}

    async def fresh(job):
        _, _, _, scenario, _, _ = job
        async with writer if "session" in scenario else contextlib.nullcontext(), slots:
            return await _launch(recorder, *job[:-1])

    async def one(job):
        _, operation, provider, scenario, _, spec = job
        # Two cases that ask the same of the same dialogue are one launch.
        key = json.dumps([operation, provider, scenario, spec], sort_keys=True)
        if key not in made:
            made[key] = asyncio.ensure_future(fresh(job))
        return await made[key]

    result = {}
    accepted = [*_accepted(recorder, provider), *_singles(recorder, sections, provider)]
    for section, cases in (("accepted", accepted), ("policy", list(_policies(recorder, provider)))):
        jobs = dict(list(dict(cases).items())[shard[0]::shard[1]])
        answers = await asyncio.gather(*(one(job) for job in jobs.values()))
        result[section] = dict(zip(jobs, answers, strict=True))
    return result
