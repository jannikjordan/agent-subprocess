"""Ask the public Python entry points and reduce each answer to comparable JSON."""

import asyncio
import json
import os
import sys
from contextlib import chdir, contextmanager
from operator import attrgetter
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _rule_values import CASES, PROVIDERS, executables, pair_cases, request_fields, single_cases
from _scenarios import open_observations, workspace_directory
from test_conformance import confined_environment
from agent_subprocess import (
    Client,
    ProviderInfo,
    RunRequest,
    RunSettingError,
    Session,
    SessionError,
    SessionRequest,
)
from agent_subprocess import _protocol_tables

SYSTEM = "linux" if sys.platform.startswith("linux") else sys.platform
# Concurrent launches; refusals are instant and only accepted requests start processes.
_SLOTS = 8
# Concurrent inventories; each probes both providers.
_INVENTORIES = 2
_KEPT_ENVIRONMENT = ("PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "COMSPEC", "TEMP", "TMP", "TMPDIR", "LANG")
# The built fixtures, where the caller names them.
_FIXTURES = ("AGENT_SUBPROCESS_CORE_PATH", "AGENT_SUBPROCESS_FAKE_CLI", "AGENT_SUBPROCESS_FAKE_CORE")
STATUS_FIELDS = ("name", "available", "code", "message", "minimum_version", "deferred_checks",
                  "reason", "remedy", "live_verified", "eligible_native_tools")
_STATUS_ROW = attrgetter(*STATUS_FIELDS)


class Answers:
    """Shared tables of distinct answers; cases refer to them by number."""

    def __init__(self):
        self.items: list = []
        self._numbers: dict[str, int] = {}

    def number(self, answer) -> int:
        key = repr(answer)
        if key not in self._numbers:
            self._numbers[key] = len(self.items)
            self.items.append(answer)
        return self._numbers[key]


@contextmanager
def synthetic_host():
    """A workspace, a home and an environment that hold nothing of this machine."""
    real_core()
    fake = fake_cli()
    with workspace_directory() as directory:
        root = Path(directory).resolve()
        home = root / "home"
        workspace = root / "workspace"
        # The providers' own folders exist, so a configured run finds its stores.
        (home / ".claude" / "projects").mkdir(parents=True)
        (home / ".codex").mkdir()
        workspace.mkdir()
        # A Codex run refuses a workspace below any .codex folder but the home's.
        if any((folder / ".codex").exists() for folder in workspace.parents):
            raise RuntimeError(f"A folder above {workspace} holds .codex. Set TMPDIR (Windows: TMP) elsewhere.")
        host = {name: os.environ[name] for name in _KEPT_ENVIRONMENT if name in os.environ}
        # The core's own test hooks keep it away from this machine's provider
        # folders, which it would else find past HOME (Windows).
        environment = confined_environment(host, {}, root, host.get("PATH", ""))
        environment.update(HOME=str(home), USERPROFILE=str(home), APPDATA=str(home), LOCALAPPDATA=str(home),
                           CODEX_HOME=str(home / ".codex"), CLAUDE_CONFIG_DIR=str(home / ".claude"))
        environment.update({name: os.environ[name] for name in _FIXTURES if name in os.environ})
        if sys.platform == "win32":
            # Windows expands its ProgramData folder, where Codex reads system settings, from this.
            environment["SystemDrive"] = str(root)
        # Relative paths of a case resolve against the current directory, which must not be a checkout.
        with patch.dict(os.environ, environment, clear=True), chdir(workspace):
            yield root, workspace, fake


class Recorder:
    """Answer every case of the table on this system."""

    def __init__(self, root: Path, workspace: Path, fake: Path):
        self.root, self.workspace, self.fake = root, workspace, fake
        self._paths = ((str(workspace), "$cwd"), (str(root), "$root"))
        self.outcomes = Answers()
        self.statuses = Answers()
        self._rows: dict[tuple, int] = {}
        self._resumes = asyncio.Lock()
        self._slots: asyncio.Queue = asyncio.Queue()
        for number in range(_SLOTS):
            self._slots.put_nowait(f"slot{number}")
        self._overrides = {
            slot: executables(root, fake, CASES["clis"]["current"], slot)
            for slot in (f"slot{number}" for number in range(_SLOTS))
        }

    async def record(self) -> dict:
        """The sections of this system."""
        # Imported here: both build on this class.
        from _rule_facts import record_facts, record_older_core
        from _rule_launches import record_launches

        return {
            "run": await self._requests("run", self._run),
            "open_session": await self._requests("open_session", self._open),
            "status": await self._status(),
            "facts": await record_facts(self),
            **await record_launches(self),
            "older_core": await record_older_core(self),
        }

    async def _requests(self, operation: str, ask) -> dict:
        jobs = {}
        for provider in PROVIDERS:
            for base_name, base in CASES["bases"][operation].items():
                singles = [(name, index, self._job(ask, provider, base, chosen, True))
                           for name, index, chosen in single_cases(operation, base)]
                pairs = [(key, row, column, self._job(ask, provider, base, chosen, False))
                         for key, row, column, chosen in pair_cases(operation)]
                jobs[f"{provider}/{base_name}"] = (self._job(ask, provider, base, {}, True), singles, pairs)
        result = {}
        for key, (alone, singles, pairs) in jobs.items():
            section = {"base": await alone, "single": {}, "pairs": {}}
            for name, _, answer in zip_answers(singles, await asyncio.gather(*(item[-1] for item in singles))):
                section["single"].setdefault(name, []).append(answer)
            for name, row, answer in zip_answers(pairs, await asyncio.gather(*(item[-1] for item in pairs))):
                rows = section["pairs"].setdefault(name, [])
                if len(rows) == row:
                    rows.append([])
                rows[row].append(answer)
            result[key] = section
        return result

    async def _job(self, ask, provider, base, chosen, every_entry):
        if "resume_session_id" in chosen:
            # One native session has one writer: two resumes at once would be busy.
            async with self._resumes:
                return await self._in_slot(ask, provider, base, chosen, every_entry)
        return await self._in_slot(ask, provider, base, chosen, every_entry)

    async def _in_slot(self, ask, provider, base, chosen, every_entry):
        slot = await self._slots.get()
        try:
            return await ask(slot, provider, base, chosen, every_entry)
        finally:
            self._slots.put_nowait(slot)

    def _observed(self, slot: str) -> Path:
        return self.root / f"{slot}.observations.jsonl"

    def _starts(self, slot: str) -> int:
        """CLI invocations of the last case. A refused run may close a probe early,
        which the fake notes; only the count of starts is recorded."""
        try:
            with open_observations(self._observed(slot)) as log:
                starts = sum("argv" in json.loads(line) for line in log)
        except FileNotFoundError:
            return 0
        self._observed(slot).unlink()
        return starts

    def scrub(self, item):
        if type(item) is str:
            for path, label in self._paths:
                item = item.replace(path, label)
            return item
        if isinstance(item, (list, tuple)):
            return [self.scrub(part) for part in item]
        return item

    def failure(self, error: Exception) -> list:
        if isinstance(error, RunSettingError):
            found = [error.code, error.message, error.reason, error.tool, error.remedy]
        elif isinstance(error, SessionError):
            found = list(error_fields(error.failure))
        else:
            found = [str(error)]
        return ["raise", type(error).__name__, *self.scrub(found)]

    async def _run(self, slot, provider, base, chosen, every_entry) -> int:
        """Ask through `client.start`; single settings also through `run` and `Session`."""
        client = Client(executables=self._overrides[slot])

        async def start(request):
            async with client.start(request) as session:
                return await self._finished(session)

        async def run(request):
            return self._result(await client.run(request))

        async def direct(request):
            session = Session(request, self._overrides[slot].get(request.provider), _core=client._core)
            try:
                return await self._finished(session)
            finally:
                await session.cancel()

        entries = {"start": start, "run": run, "direct": direct} if every_entry else {"start": start}
        found = {}
        for name, entry in entries.items():
            try:
                request = RunRequest(**request_fields(provider, base, chosen, str(self.workspace)))
                answer = await entry(request)
            except Exception as error:
                answer = self.failure(error)
            found[name] = [*answer, self._starts(slot)]
        return self.outcomes.number(_merge(found))

    async def _finished(self, session) -> list:
        events = []
        async for event in session.events():
            events.append([event.kind, event.activity] if event.activity else event.kind)
        return [*self._result(await session.wait()), events]

    def _result(self, result) -> list:
        error = result.error
        return ["result", result.status, *self.scrub(error_fields(error) if error else [None] * 5)]

    async def _open(self, slot, provider, base, chosen, every_entry) -> int:
        client = Client(executables=self._overrides[slot])
        try:
            request = SessionRequest(**request_fields(provider, base, chosen, str(self.workspace)))
            session = await client.open_session(request)
        except Exception as error:
            return self.outcomes.number([*self.failure(error), self._starts(slot)])
        events = []
        async for event in session.events():
            if event.kind == "finished":
                error = event.result.error
                events.append([event.kind, event.result.status, *(self.scrub(error_fields(error)) if error else [])])
                break
            events.append(event.kind)
            if event.kind == "session":
                await session.close()
                events.append("closed_by_app")
                break
        return self.outcomes.number(["session", events, self._starts(slot)])

    async def _status(self) -> dict:
        """Every query on hand-built values and on inventories of each CLI variant."""
        infos = {"hand_built": [ProviderInfo(provider) for provider in PROVIDERS]}

        # Too many probes at once miss the core's deadlines on a slow machine,
        # which then reports no version.
        probes = asyncio.Semaphore(_INVENTORIES)

        async def inventories(name, cli):
            client = Client(executables=executables(self.root, self.fake, cli, f"inventory-{name}"))
            for operation in CASES["inventories"]:
                options = {"include_models": True} if operation == "models" else {"operation": operation}
                async with probes:
                    infos[f"{name}/{operation}"] = await client.list_providers(**options)

        await asyncio.gather(*(inventories(name, cli) for name, cli in CASES["clis"].items()))
        result = {}
        for inventory, pair in sorted(infos.items()):
            for info in pair:
                result[f"{info.provider}/{inventory}"] = self._queries(info, inventory)
        return result

    def _queries(self, info, inventory: str) -> dict:
        grouped = {}
        for group, name, query in _queries(info, inventory):
            grouped.setdefault(group, {})[name] = self.status_outcome(info, query)
        return grouped

    def _row(self, row: tuple) -> int:
        """The number of one status row. The same rows recur many thousand
        times, so each is scrubbed once."""
        number = self._rows.get(row)
        if number is None:
            number = self._rows[row] = self.statuses.number(self.scrub(row))
        return number

    def status_outcome(self, info, query: dict) -> int:
        """The answer of one `feature_status` call."""
        try:
            rows = info.feature_status(**query)
            answer = [self._row(_STATUS_ROW(row)) for row in rows]
        except Exception as error:
            answer = self.failure(error)
        return self.outcomes.number(answer)


def _depth(inventory: str) -> str:
    """How much to ask one inventory: facts of the current CLI get every query, the
    others the queries whose answer their facts can change."""
    if inventory in ("current/run", "current/interactive"):
        return "full"
    if inventory in ("hand_built", "current/models"):
        return "grid"
    return "brief"


def _queries(info, inventory: str):
    """(group, key inside it, keyword arguments) of each query."""
    depth = _depth(inventory)
    table = CASES["queries"]
    registry = _protocol_tables.DISCOVERY_FEATURES
    tools = sorted(_protocol_tables.NATIVE_TOOL_NAMES)
    grid = table["operation"]
    # A brief inventory is asked for the defaults only.
    permissions_list, sessions, resumes = grid["permissions"], grid["session"], grid["resume"]
    modes = ("ask", *table["approval_modes"])
    if depth == "brief":
        resumes, modes = [False], ("ask",)
    if depth != "brief":
        yield from _legacy_queries(info)
    for operation in ("run", "interactive"):
        if depth == "brief":
            # A run's default session is the ephemeral one. An inventory without
            # facts for this operation gives one answer for every profile.
            sessions = [None] if operation == "run" else [None, "ephemeral"]
            permissions_list = grid["permissions"] if inventory.endswith(f"/{operation}") else table["pair_permissions"]
        for permissions in permissions_list:
            for session in sessions:
                for resume in resumes:
                    if resume and session != "persistent" and not (operation == "interactive" and session is None):
                        continue
                    base = dict(operation=operation, permissions=permissions, session=session, resume=resume)
                    group = f"{operation}|{permissions}|{session}|{resume}"
                    for mode in modes:
                        yield f"{group}|{mode}", "", dict(base, approval_mode=mode)
                    for name in registry:
                        yield f"{group}|ask", name, dict(base, selected=(name,))
                    for tool in tools:
                        yield f"{group}|tools", tool, dict(base, native_tools=(tool,))
        for permissions in table["pair_permissions"]:
            yield from _tool_queries(operation, permissions)
        if depth == "full":
            yield from _combined_queries(operation, registry, tools)
    yield "auth", "", dict(operation="auth")
    for index, query in enumerate(table["bad"]):
        yield "bad", str(index), {name: tuple(item["$tuple"]) if isinstance(item, dict) else item
                                  for name, item in query.items()}


def _legacy_queries(info):
    """The old form without an operation."""
    table = CASES["queries"]["legacy"]
    names = [row.name for row in info.feature_status()]
    selections = [(), *((name,) for name in names), *((first, second) for first in names for second in names if first < second)]
    for permissions in table["permissions"]:
        for session in table["session"]:
            for resume in table["resume"]:
                for selected in selections:
                    yield (f"legacy|{permissions}|{session}|{resume}", ",".join(selected),
                           dict(permissions=permissions, session=session, resume=resume, selected=selected))


def _tool_queries(operation: str, permissions: str):
    """Two tools at once and images as templates for generation."""
    base = dict(operation=operation, permissions=permissions)
    group = f"{operation}|{permissions}|tool_pairs"
    yield group, "web_search+web_fetch", dict(base, native_tools=("web_search", "web_fetch"))
    yield group, "image_generation,image_input", dict(
        base, selected=("image_input",), native_tools=("image_generation",))


def _combined_queries(operation: str, registry, tools):
    """Two settings at once: features in pairs, each feature with each native tool."""
    for permissions in CASES["queries"]["pair_permissions"]:
        base = dict(operation=operation, permissions=permissions)
        group = f"{operation}|{permissions}|defaults"
        for tool in tools:
            for name in registry:
                yield group, f"{name}/{tool}", dict(base, selected=(name,), native_tools=(tool,))
        for index, first in enumerate(registry):
            for second in registry[index + 1:]:
                yield group, f"{first},{second}", dict(base, selected=(first, second))


def error_fields(error) -> list:
    return [error.code, error.message, error.reason, error.tool, error.remedy]


def _merge(found: dict):
    """One answer if every entry point gave the same, else each entry's own."""
    first = found["start"]
    same = all(
        answer == (first[:7] + first[-1:] if name == "run" and first[0] == "result" else first)
        for name, answer in found.items()
    )
    return first if same else found


def zip_answers(cases, answers):
    """(name, index, answer) for the single or pair cases of one section."""
    return ((case[0], case[1], answer) for case, answer in zip(cases, answers, strict=True))
