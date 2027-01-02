"""Ask the public Python entry points and reduce each answer to comparable JSON."""

import asyncio
import json
import os
import sys
import uuid
from contextlib import chdir, contextmanager, nullcontext, suppress
from contextvars import ContextVar
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _rule_replay import replaying
from _rule_status import StatusQueries
from _rule_selection import SKIPPED, Selection
from _rule_values import (CASES, PROVIDERS, executables, observations_name, pair_cases, read_app_images, request_fields,
                          scenario, single_cases, unreported)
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
from agent_subprocess import _image_input
from agent_subprocess._transport.core_transport import CoreTransport

SYSTEM = "linux" if sys.platform.startswith("linux") else sys.platform
# How the fake reports a frame its dialogue does not script.
_OTHER_FRAME = ("expected a frame", "method was")
# The Codex probe of the slot dialogue ends at the usage read. A run that reaches it
# is configured after all: images, image generation and live text read the
# configuration next, a usage guard the sign-in state. The answer the SDK gives then is recorded.
# A restricted run with a short name asks for the model list on a second App Server
# start, which the account dialogue meets instead: the run has no list.
UNLISTED_MODELS = 'method was "model/list", expected "account/read"'
EXPECTED_FRAMES = (*(f'method was "{method}", expected "account/rateLimits/read"'
                      for method in ("config/read", "getAuthStatus")),
                    UNLISTED_MODELS)
# Concurrent launches; refusals are instant and only accepted requests start processes.
_SLOTS = 8
_KEPT_ENVIRONMENT = ("PATHEXT", "SYSTEMDRIVE", "SYSTEMROOT", "WINDIR", "COMSPEC", "LANG")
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


# The core operations started by the case that runs, where one asks for them.
_STARTED: ContextVar[list | None] = ContextVar("started", default=None)
_start = CoreTransport.__init__


def _tracked_start(transport, *args, **kwargs):
    _start(transport, *args, **kwargs)
    if (started := _STARTED.get()) is not None:
        started.append(transport)


@contextmanager
def tracked():
    """Note every core that starts inside, for `settle`."""
    token = _STARTED.set([])
    try:
        yield
    finally:
        _STARTED.reset(token)


async def settle() -> None:
    """Wait for every noted core to exit. Only then is all that it and its
    provider write on disk, and its scenario free to be rewritten."""
    async with asyncio.timeout(120):
        await asyncio.gather(*(core.closed() for core in _STARTED.get()))


def _system_settings():
    """Provider settings files of this machine that a configured run reads and no test can move."""
    codex = Path("/private/etc/codex" if sys.platform == "darwin" else "/etc/codex")
    claude = {"darwin": "/Library/Application Support/ClaudeCode",
              "win32": os.path.join(os.environ.get("ProgramFiles", r"C:\Program Files"), "ClaudeCode")}
    managed = Path(claude.get(sys.platform, "/etc/claude-code"))
    if sys.platform == "win32":
        codex = _program_data() / "OpenAI/Codex"
    yield codex / "config.toml"
    yield managed / "managed-settings.json"
    yield from sorted((managed / "managed-settings.d").glob("*.json"))


def _program_data() -> Path:
    """The folder Windows names for system wide program data."""
    import ctypes
    from ctypes import wintypes

    folder_id = (ctypes.c_byte * 16).from_buffer_copy(
        uuid.UUID("62ab5d82-fdc1-4dc3-a9dd-070d1d495d97").bytes_le)
    found = ctypes.c_wchar_p()
    # KF_FLAG_DONT_VERIFY: the folder need not exist.
    status = ctypes.windll.shell32.SHGetKnownFolderPath(
        ctypes.byref(folder_id), wintypes.DWORD(0x4000), None, ctypes.byref(found))
    try:
        if status:
            raise RuntimeError(f"Windows did not name its ProgramData folder (status {status}).")
        return Path(found.value)
    finally:
        ctypes.windll.ole32.CoTaskMemFree(found)


def _local_filesystem(fd: int) -> int:
    """What `_image_input._filesystem` answers on a kernel that can tell: procfs
    for a descriptor under /proc, ext4 for any other. The real query needs Linux
    7.0, and whether a machine has it is no rule of the SDK. That module's own
    test_linux_mount_query_uses_the_pinned_descriptor covers the refusal."""
    path = os.readlink(f"/proc/self/fd/{fd}")
    return 0x9FA0 if path == "/proc" or path.startswith("/proc/") else 0xEF53


def _any_kernel():
    """Image files of a case are read on every Linux, old kernels included."""
    if SYSTEM != "linux":
        return nullcontext()
    return patch.object(_image_input, "_filesystem", _local_filesystem)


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
        # Relative paths of a case resolve against the current directory, which must not be a checkout.
        with patch.dict(os.environ, environment, clear=True), chdir(workspace), _any_kernel(), \
                patch.object(CoreTransport, "__init__", _tracked_start), replaying():
            yield root, workspace, fake


# The provider groups, each a process of its own.
SHARDS = ("claude", "claude/2", "codex")
# The queries, apart from the chats and shared out the same way.
QUERY_SHARDS = ("queries", "queries/2")


class Recorder(StatusQueries):
    """Answer every case of the table on this system."""

    def __init__(self, root: Path, workspace: Path, fake: Path, selection: Selection = Selection()):
        self.root, self.workspace, self.fake = root, workspace, fake
        self._paths = [(str(workspace), "$cwd"), (str(root), "$root"), (str(fake.parent), "$fixtures")]
        self.outcomes = Answers()
        self.statuses = Answers()
        self._rows: dict[tuple, int] = {}
        self.selection = selection
        read_app_images(str(workspace))
        self._resumes = asyncio.Lock()
        # Cases of two bases can name the same request, which is asked once.
        self._asked: dict[str, asyncio.Future] = {}
        self._slots: asyncio.Queue = asyncio.Queue()
        for number in range(_SLOTS):
            self._slots.put_nowait(f"slot{number}")
        self._overrides = {
            (f"slot{number}", answers is unreported): executables(root, fake, CASES["clis"]["current"],
                                                                 f"slot{number}", answers)
            for number in range(_SLOTS)
            for answers in (scenario, unreported)
        }

    async def record(self, group: str) -> dict:
        """The sections of one group: a provider's requests and launches, or `queries`.

        `claude/2` is the second half of Claude's launches, in a process of its own:
        a session dialogue has one native session id, so launches of one host wait
        for each other."""
        # Imported here: all of them build on this class.
        from _rule_facts import record_facts, record_older_core
        from _rule_frames import record_replay
        from _rule_launches import record_launches
        from _rule_operations import record_operations
        from _rule_usage import record_usage

        provider, _, part = group.partition("/")
        if provider in PROVIDERS:
            second = bool(part)
            requests = {
                "run": await self._requests("run", self._run, provider, pairs=not second),
                "open_session": await self._requests("open_session", self._open, provider, pairs=not second),
            }
            halves = SHARDS.count(provider) + SHARDS.count(f"{provider}/2")
            launches = await record_launches(self, requests, provider, (int(second), halves))
            self._refuse_broken_fixture()
            return launches if second else {**requests, **launches}
        if part:
            found = {
                "replay": await record_replay(self),
                "usage": await record_usage(self),
                "operations": await record_operations(self),
            }
        else:
            found = {
                "status": await self.status(),
                "facts": await record_facts(self),
                "older_core": await record_older_core(self),
            }
        self._refuse_broken_fixture()
        return found

    def _refuse_broken_fixture(self) -> None:
        """A fake CLI that could not open or write its log left a note. What it
        answered says nothing about the SDK, so nothing of the group is kept."""
        if notes := sorted(self.root.rglob(".fake-observations/failed-*")):
            raise RuntimeError(f"{len(notes)} fake CLI processes failed. The first, {notes[0].relative_to(self.root)}: "
                               f"{notes[0].read_text('utf-8', errors='replace')}")

    async def _requests(self, operation: str, ask, provider: str, pairs: bool) -> dict:
        jobs = {}
        for base_name, base in CASES["bases"][operation].items():
            singles = [(name, index, self._job(ask, provider, base, chosen, True))
                       for name, index, chosen in single_cases(operation, base)]
            prefix = f"{operation} {provider}/{base_name}"
            doubles = [(key, row, column, self._pair(ask, provider, base, chosen, f"{prefix} {key}={row},{column}"))
                       for key, row, column, chosen in pair_cases(operation) if pairs]
            jobs[f"{provider}/{base_name}"] = (self._job(ask, provider, base, {}, True), singles, doubles)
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

    async def _pair(self, ask, provider, base, chosen, case: str):
        if not self.selection.asks(case, chosen):
            return self.outcomes.number(SKIPPED)
        return await self._job(ask, provider, base, chosen, False)

    async def _job(self, ask, provider, base, chosen, every_entry):
        # The table's own spelling of a request tells two requests apart exactly.
        key = json.dumps([ask.__name__, provider, {**base, **chosen}, every_entry], sort_keys=True)
        if key not in self._asked:
            self._asked[key] = asyncio.ensure_future(self._fresh(ask, provider, base, chosen, every_entry))
        return await self._asked[key]

    async def _fresh(self, ask, provider, base, chosen, every_entry):
        if "resume_session_id" in chosen:
            # One native session has one writer: two resumes at once would be busy.
            async with self._resumes:
                return await self._in_slot(ask, provider, base, chosen, every_entry)
        return await self._in_slot(ask, provider, base, chosen, every_entry)

    async def _in_slot(self, ask, provider, base, chosen, every_entry):
        slot = await self._slots.get()
        try:
            with tracked():
                return await ask(slot, provider, base, chosen, every_entry)
        finally:
            self._slots.put_nowait(slot)

    async def _observed_case(self, slot: str, answer: list) -> list:
        """The answer of the last case and how often it invoked a CLI.

        A refused run may close a probe early, which the fake notes. A frame its
        dialogue does not script is one of `EXPECTED_FRAMES` or a broken fixture."""
        await settle()
        entries = []
        for provider in PROVIDERS:
            observed = self.root / observations_name(slot, provider)
            try:
                with open_observations(observed) as log:
                    entries += [json.loads(line) for line in log]
            except FileNotFoundError:
                continue
            observed.unlink()
        for message in (entry.get("assertion_failed", "") for entry in entries):
            if message.startswith(_OTHER_FRAME) and not message.startswith(EXPECTED_FRAMES):
                # Not an Exception: no case may record it as its answer.
                raise SystemExit(f"The fake CLI got a frame no dialogue expects: {message}")
        return [*answer, sum("argv" in entry for entry in entries)]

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

    def _overrides_of(self, slot: str, base: dict, chosen: dict) -> dict:
        """App tools and a usage guard bind a store. Their recorded CLI names no folder."""
        settings = {**base, **chosen}
        guarded = settings.get("max_used_percent") not in (None, {"$pairs": []})
        return self._overrides[slot, guarded or settings.get("permissions") == "app_tools"]

    async def _run(self, slot, provider, base, chosen, every_entry) -> int:
        """Ask through `client.start`; single settings also through `run` and `Session`."""
        overrides = self._overrides_of(slot, base, chosen)
        client = Client(executables=overrides)

        async def start(request):
            async with client.start(request) as session:
                return await self._finished(session)

        async def run(request):
            return self._result(await client.run(request))

        async def direct(request):
            session = Session(request, overrides.get(request.provider), _core=client._core)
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
            found[name] = await self._observed_case(slot, answer)
        return self.outcomes.number(_merge(found))

    async def _finished(self, session) -> list:
        events = []
        async for event in session.events():
            named = [type(event).__name__, event.kind]
            events.append([*named, event.activity] if event.activity else named)
        return [*self._result(await session.wait()), events]

    def _result(self, result) -> list:
        error = result.error
        return ["result", result.status, *self.scrub(error_fields(error) if error else [None] * 5)]

    async def _open(self, slot, provider, base, chosen, every_entry) -> int:
        client = Client(executables=self._overrides_of(slot, base, chosen))
        try:
            request = SessionRequest(**request_fields(provider, base, chosen, str(self.workspace)))
            session = await client.open_session(request)
        except Exception as error:
            return self.outcomes.number(await self._observed_case(slot, self.failure(error)))
        events = []
        async for event in session.events():
            if event.kind == "finished":
                error = event.result.error
                events.append([type(event).__name__, event.kind, event.result.status,
                               *(self.scrub(error_fields(error)) if error else [])])
                break
            events.append([type(event).__name__, event.kind])
            if event.kind == "session":
                await session.close()
                events.append("closed_by_app")
                break
        # Settles the transport before the observations are read; a failed chat says so again.
        with suppress(SessionError):
            await session.close()
        return self.outcomes.number(await self._observed_case(slot, ["session", events]))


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
