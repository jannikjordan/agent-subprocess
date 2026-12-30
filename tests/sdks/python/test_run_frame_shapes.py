"""The run frame of each shape a setting can have, against literals.

Nothing starts: the operation reads the settings and encodes the frame.
"""

import asyncio
import json
import os
import tempfile
import unittest
from pathlib import Path
from types import MappingProxyType, SimpleNamespace
from unittest.mock import patch

from _binaries import fake_core
from _scenarios import install_sidecar, wait_until
from agent_subprocess import (
    AppToolsConfig, AppToolsServers, Client, Prompt, ReportSpec, ReportType, RunRequest, RunSettingError, SessionRequest, _client,
)
from agent_subprocess._transport import locate as _locate
from agent_subprocess._operations.requests import RunOperation
from agent_subprocess._settings import snapshot
from test_core_check import _DONE, _EOF, _HELLO, _LINE, BOUND, RUN_ID, checked, frames_sent, refusal

WORK = os.path.abspath("work")
CLI = os.path.abspath("cli")
SERVER = os.path.abspath("server")
UUID = "01234567-89ab-cdef-0123-456789abcdef"


class S(str):
    pass


class P(os.PathLike):
    def __init__(self, text):
        self.text = text

    def __fspath__(self):
        return self.text


BASE = {"type": "run", "run_id": "r1", "provider": "codex", "cwd": WORK, "prompt": "Synthetic.",
        "model": None, "effort": None, "permissions": "prompt_only", "deadline_seconds": 30.0}


class Moving(os.PathLike):
    """Another folder at every read."""

    def __init__(self):
        self.reads = 0

    def __fspath__(self):
        self.reads += 1
        return os.path.abspath(f"work-{self.reads}")


def changing(kind, attribute, **fields):
    """A request of a subclass of `kind` whose constructor sets another value of
    `attribute` every time it runs; `built` counts those times."""
    times = []

    class Changing(kind):
        def __post_init__(self):
            super().__post_init__()
            times.append(None)
            object.__setattr__(self, attribute, f"{attribute}-{len(times)}")

        @property
        def built(self):
            return len(times)

    return Changing(**fields)


def raising(kind, attribute, error, **fields):
    """A request of a subclass of `kind` whose getter of `attribute` raises
    `error` once the request is built."""
    built = []

    def get(self):
        if built:
            raise error
        return self.__dict__[attribute]

    member = property(get, lambda self, value: self.__dict__.__setitem__(attribute, value))
    request = type("Raising", (kind,), {attribute: member})(**fields)
    built.append(True)
    return request


def _value(item):
    if isinstance(item, dict) and item.keys() & {"$path", "$text"}:
        return item.get("$path", item.get("$text"))
    if isinstance(item, dict) and "$tuple" in item:
        return [_value(part) for part in item["$tuple"]]
    return item


def assert_same_settings(case: unittest.TestCase, check: dict, sent: dict) -> None:
    """Every setting that the request frame carries is the one that was checked."""
    shared = sent.keys() & check["selection"].keys()
    case.assertTrue({"provider", "cwd", "permissions"} <= shared, shared)
    for name in shared - {"deadline_seconds", "prompt", "policy_decision"}:
        case.assertEqual(sent[name], _value(check["selection"][name]), name)


def app(*args):
    return AppToolsConfig(SERVER, args, allowed_tools=("ping",))


def frame(executable=None, **settings) -> dict:
    fields = {"provider": "codex", "cwd": WORK, "prompt": Prompt.text("Synthetic."), **settings}
    operation = RunOperation("r1", RunRequest(**fields), executable)
    operation.check_frame(None)  # reads the settings once, as before every run
    return json.loads(operation.prepare(30.0)[0])


class RunFrameShapeTest(unittest.TestCase):
    def test_each_setting_shape_is_written_as_listed(self):
        server = {"command": SERVER, "args": [], "allowed_tools": ["ping"]}
        rows = (
            ("defaults", {}, {}),
            ("str subclasses", {"provider": S("codex"), "cwd": S(WORK), "model": S("gpt-5-codex")},
             {"model": "gpt-5-codex", "model_literal": False}),
            ("Path cwd", {"cwd": Path(WORK)}, {}),
            ("PathLike cwd", {"cwd": P(S(WORK))}, {}),
            ("executable str", {"executable": CLI}, {"executable": [CLI]}),
            ("executable Path", {"executable": Path(CLI)}, {"executable": [CLI]}),
            ("launcher list", {"executable": [P(CLI), S("--x")]}, {"executable": [CLI, "--x"]}),
            ("effort", {"effort": S("low")}, {"effort": "low"}),
            ("persistent", {"session": "persistent"}, {"session": "persistent"}),
            ("resume", {"session": "persistent", "resume_session_id": S(UUID)},
             {"session": "persistent", "resume_session_id": UUID}),
            ("answer deltas", {"answer_deltas": True}, {"answer_deltas": True}),
            ("schema proxy", {"output_schema": MappingProxyType({"type": "object"})},
             {"output_schema": {"type": "object"}}),
            ("report list", {"reports": ReportSpec([ReportType("step", {"name": "string"})])},
             {"reports": {"reports": [{"name": "step", "fields": {"name": "string"}}]}}),
            ("native tools list", {"permissions": "workspace_read", "native_tools": ["web_search"]},
             {"permissions": "workspace_read", "native_tools": ["web_search"]}),
            ("artifact Path", {"artifact_dir": Path(WORK)}, {"artifact_dir": WORK}),
            ("max turns", {"max_turns": 3}, {"max_turns": 3}),
            ("int threshold", {"max_used_percent": {"session": 80}},
             {"max_used_percent": {"session": 80.0}, "on_unavailable": "refuse"}),
            ("float thresholds", {"max_used_percent": MappingProxyType({S("session"): 80.0, "weekly": 90.5}),
                                  "on_unavailable": "proceed"},
             {"max_used_percent": {"session": 80.0, "weekly": 90.5}, "on_unavailable": "proceed"}),
            ("one app config", {"permissions": "app_tools", "app_tools": app("--x")},
             {"permissions": "app_tools", "app_tools": {**server, "args": ["--x"], "native_tools": []}}),
            ("server mapping",
             {"permissions": "app_tools",
              "app_tools": AppToolsServers(MappingProxyType({S("one"): app()}), native_tools=["Read"])},
             {"permissions": "app_tools", "app_tools": {"servers": [["one", server]], "native_tools": ["Read"]}}),
            ("system prompt", {"permissions": "app_tools", "app_tools": app(), "system_prompt": S("Be brief.")},
             {"permissions": "app_tools", "app_tools": {**server, "native_tools": []}, "system_prompt": "Be brief."}),
            ("policy", {"approval_policy": "auto_deny", "permissions": "user_cli", "workspace_trusted": True,
                        "approval_timeout_seconds": 30},
             {"approval_policy": "auto_deny", "policy_decision": True, "permissions": "user_cli",
              "workspace_trusted": True, "approval_timeout_seconds": 30}),
        )
        for name, settings, members in rows:
            with self.subTest(name):
                # The text distinguishes 80 from 80.0.
                self.assertEqual(json.dumps(frame(**settings), sort_keys=True),
                                 json.dumps({**BASE, **members}, sort_keys=True))


class RunSnapshotTest(unittest.IsolatedAsyncioTestCase):
    """What `Client.start` sends is what was checked."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.core = self.root / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
        self.enterContext(patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.core)}))
        self.enterContext(patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN_ID)))

    async def frames_of(self, request, client=None, change=lambda: None):
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [
            {"emit": _HELLO}, _LINE, {"touch": "asked"}, {"wait_for_file": "go", "timeout_ms": 30_000}, checked(),
            _LINE, {"emit": _DONE}, _EOF]}, "observed.jsonl")
        for name in ("observed.jsonl", "asked", "go"):
            (self.root / name).unlink(missing_ok=True)
        running = asyncio.create_task((client or Client()).run(request))
        self.assertTrue(await wait_until((self.root / "asked").exists, BOUND))
        change()
        (self.root / "go").touch()
        async with asyncio.timeout(BOUND):
            await running
        check, sent = frames_sent(self.root / "observed.jsonl")
        return check, sent

    def request(self, **settings):
        return RunRequest(**{"provider": "codex", "cwd": str(self.root), "prompt": Prompt.text("Synthetic."),
                             **settings})

    async def test_values_the_caller_changes_after_the_check_are_not_sent(self):
        limits = {"session": 80.0}
        check, sent = await self.frames_of(self.request(max_used_percent=limits),
                                           change=lambda: limits.update(session=90.0))
        self.assertEqual(sent["max_used_percent"], {"session": 80.0})
        assert_same_settings(self, {**check, "selection": {**check["selection"], "max_used_percent": {"session": 80.0}}},
                             sent)

    async def test_a_path_that_changes_is_read_once(self):
        path = Moving()
        check, sent = await self.frames_of(self.request(cwd=path))
        assert_same_settings(self, check, sent)
        self.assertEqual(path.reads, 1)

    async def test_a_getter_that_raises_is_a_value_the_core_refuses(self):
        # One core for all cases: Windows may hold a program that ran, so it is not replaced.
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [
            {"emit": _HELLO}, _LINE, checked(refusal=refusal("setting")), _EOF]}, "observed.jsonl")
        for name in ("provider", "cwd", "model", "native_tools"):
            with self.subTest(name):
                (self.root / "observed.jsonl").unlink(missing_ok=True)
                request = raising(RunRequest, name, ValueError("Synthetic getter."), provider="codex",
                                  cwd=str(self.root), prompt=Prompt.text("Synthetic."))
                with self.assertRaisesRegex(RunSettingError, "Synthetic refusal."):
                    async with asyncio.timeout(BOUND):
                        await Client().run(request)
                check, = frames_sent(self.root / "observed.jsonl")
                self.assertEqual(check["selection"][name], {"$invalid": True})

    def test_an_interrupt_in_a_getter_passes_through(self):
        for kind, fields in ((RunRequest, {"prompt": "Synthetic."}), (SessionRequest, {})):
            with self.subTest(kind.__name__):
                request = raising(kind, "model", KeyboardInterrupt(), provider="codex", cwd=WORK, **fields)
                with self.assertRaises(KeyboardInterrupt):
                    snapshot(request, kind)

    async def test_a_request_subclass_is_not_built_again(self):
        request = changing(RunRequest, "model", provider="codex", cwd=str(self.root), prompt=Prompt.text("Synthetic."))
        check, sent = await self.frames_of(request)
        assert_same_settings(self, check, sent)
        self.assertEqual(request.built, 1)


if __name__ == "__main__":
    unittest.main()
