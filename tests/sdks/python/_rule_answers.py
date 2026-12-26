"""Ask the public Python entry points and reduce each answer to comparable JSON."""

import asyncio
import json
import os
import sys
from contextlib import chdir, contextmanager, suppress
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _rule_status import StatusQueries
from _rule_values import CASES, PROVIDERS, executables, pair_cases, request_fields, single_cases
from _scenarios import open_observations, workspace_directory
from test_conformance import confined_environment, discovery_problem
from agent_subprocess import (
    Client,
    RunRequest,
    RunSettingError,
    Session,
    SessionError,
    SessionRequest,
)

SYSTEM = "linux" if sys.platform.startswith("linux") else sys.platform
# Concurrent launches; refusals are instant and only accepted requests start processes.
_SLOTS = 8
_KEPT_ENVIRONMENT = ("PATHEXT", "SYSTEMROOT", "WINDIR", "COMSPEC", "LANG")
# The built fixtures, where the caller names them.
_FIXTURES = ("AGENT_SUBPROCESS_CORE_PATH", "AGENT_SUBPROCESS_FAKE_CLI", "AGENT_SUBPROCESS_FAKE_CORE")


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


def _system_settings():
    """Provider settings files of this machine that a configured run reads and no test can move."""
    codex = Path("/private/etc/codex" if sys.platform == "darwin" else "/etc/codex")
    claude = {"darwin": "/Library/Application Support/ClaudeCode",
              "win32": os.path.join(os.environ.get("ProgramFiles", r"C:\Program Files"), "ClaudeCode")}
    managed = Path(claude.get(sys.platform, "/etc/claude-code"))
    if sys.platform != "win32":
        yield codex / "config.toml"
    yield managed / "managed-settings.json"
    yield from sorted((managed / "managed-settings.d").glob("*.json"))


@contextmanager
def synthetic_host():
    """A workspace, a home and an environment that hold nothing of this machine."""
    if found := [str(path) for path in _system_settings() if path.exists()]:
        raise RuntimeError(f"The recording needs a machine without provider system settings. Found {found[0]}.")
    core = real_core()
    if problem := discovery_problem(core):
        raise RuntimeError(problem)
    fake = fake_cli()
    with workspace_directory() as directory:
        root = Path(directory).resolve()
        home = root / "home"
        workspace = root / "workspace"
        # The providers' own folders exist, so a configured run finds its stores.
        (home / ".claude" / "projects").mkdir(parents=True)
        (home / ".codex").mkdir()
        workspace.mkdir()
        temporary = root / "tmp"
        temporary.mkdir()
        host = {name: os.environ[name] for name in _KEPT_ENVIRONMENT if name in os.environ}
        # The core's own test hooks keep it away from this machine's provider
        # folders, which it would else find past HOME (Windows).
        environment = confined_environment(host, {}, root, "")
        environment.update(HOME=str(home), USERPROFILE=str(home), APPDATA=str(home), LOCALAPPDATA=str(home),
                           CODEX_HOME=str(home / ".codex"), CLAUDE_CONFIG_DIR=str(home / ".claude"),
                           TEMP=str(temporary), TMP=str(temporary), TMPDIR=str(temporary))
        environment.update({name: os.environ[name] for name in _FIXTURES if name in os.environ})
        if sys.platform == "win32":
            # Windows expands its ProgramData folder, where Codex reads system settings, from this.
            environment["SystemDrive"] = str(root)
        # Relative paths of a case resolve against the current directory, which must not be a checkout.
        with patch.dict(os.environ, environment, clear=True), chdir(workspace):
            yield root, workspace, fake


class Recorder(StatusQueries):
    """Answer every case of the table on this system."""

    def __init__(self, root: Path, workspace: Path, fake: Path):
        self.root, self.workspace, self.fake = root, workspace, fake
        self._paths = [(str(workspace), "$cwd"), (str(root), "$root"), (str(fake.parent), "$fixtures")]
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

    async def record(self, group: str) -> dict:
        """The sections of one group: a provider's requests and launches, or `queries`."""
        # Imported here: all of them build on this class.
        from _rule_facts import record_facts, record_older_core
        from _rule_frames import record_replay
        from _rule_launches import record_launches
        from _rule_operations import record_operations
        from _rule_usage import record_usage

        if group in PROVIDERS:
            requests = {
                "run": await self._requests("run", self._run, group),
                "open_session": await self._requests("open_session", self._open, group),
            }
            return {**requests, **await record_launches(self, requests, group)}
        return {
            "status": await self.status(),
            "facts": await record_facts(self),
            "older_core": await record_older_core(self),
            "replay": await record_replay(self),
            "usage": await record_usage(self),
            "operations": await record_operations(self),
        }

    async def _requests(self, operation: str, ask, provider: str) -> dict:
        jobs = {}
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

    def add_path(self, path: Path, label: str) -> None:
        """Name one more folder of this run; a folder inside `root` goes first."""
        self._paths.insert(0, (str(path), label))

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
        # Settles the transport before the observations are read; a failed chat says so again.
        with suppress(SessionError):
            await session.close()
        return self.outcomes.number(["session", events, self._starts(slot)])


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
