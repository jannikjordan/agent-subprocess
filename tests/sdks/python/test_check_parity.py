"""What was checked is what runs, through the public entries.

The core is the real one and the CLI a fake, so the recorded frames are the
ones a core answered.
"""

import asyncio
import json
import os
import tempfile
import threading
import time
import unittest
from collections.abc import Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

from _binaries import copy_binary, fake_core, real_core
from _repository import CURRENT
from _scenarios import install_fake, install_sidecar
from agent_subprocess import (
    AppToolsConfig, AppToolsServers, Client, Prompt, RunRequest, RunSettingError, Session, _client, _run_check,
)
from agent_subprocess._transport import core_transport as _core_transport, locate as _locate
from agent_subprocess._settings import read_run

BOUND = 20
_HUGE = "x" * 60_000


class Odd(str):
    """A str whose own methods disagree with its characters."""

    def __bool__(self):
        return False

    def __eq__(self, other):
        return False

    __hash__ = str.__hash__


class Moving(os.PathLike):
    """A path that names another program on every further reading."""

    def __init__(self, first: str):
        self.readings = [first]

    def __fspath__(self):
        return self.readings.pop() if self.readings else os.path.join(os.sep, "elsewhere")


class Shifting(Mapping):
    """Thresholds that change after they were read once."""

    def __init__(self):
        self.value = 0

    def __getitem__(self, key):
        self.value += 10
        return self.value

    def __iter__(self):
        return iter(("session",))

    def __len__(self):
        return 1


class Failing(Sequence):
    def __getitem__(self, index):
        raise ValueError("private detail")

    def __len__(self):
        return 1


class CheckParityTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        core = patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(real_core())})
        core.start()
        self.addCleanup(core.stop)
        self.cli = install_fake(self.root, "codex", {"run": {"steps": []}})

    def request(self, cwd=None, **settings) -> RunRequest:
        return RunRequest("codex", str(self.root) if cwd is None else cwd, Prompt.text("Synthetic."),
                          **{"deadline_seconds": 30, **settings})

    @contextmanager
    def written(self):
        """The frames the run's transport wrote."""
        frames, write = [], _core_transport.CoreTransport.write_frame

        def record(transport, frame):
            frames.append(json.loads(bytes(frame)))
            return write(transport, frame)

        with patch.object(_core_transport.CoreTransport, "write_frame", record):
            yield frames

    async def both(self, selection: RunRequest, executable=None, entry: str = "session"):
        """The check frame and the run frame of one run."""
        executable = self.cli if executable is None else executable
        with self.written() as frames:
            if entry == "session":
                session = Session(selection, executable)
                if isinstance(executable, list):
                    executable[0] = os.path.join(os.sep, "changed")
                await asyncio.wait_for(session.wait(), BOUND)
            else:
                async with Client(executables={"codex": executable}).start(selection) as session:
                    await asyncio.wait_for(session.wait(), BOUND)
        self.assertEqual([frame["type"] for frame in frames], ["check", "run"])
        return frames

    async def test_a_str_subclass_is_sent_as_the_characters_that_were_checked(self):
        for entry in ("session", "start"):
            with self.subTest(entry):
                check, run = await self.both(self.request(Odd(str(self.root)), model=Odd("gpt-5-codex"),
                                                          effort=Odd("low")), entry=entry)
                self.assertEqual(check["selection"]["cwd"], {"$text": str(self.root)})
                self.assertEqual([run["cwd"], run["model"], run["effort"]], [str(self.root), "gpt-5-codex", "low"])

    async def test_the_launcher_is_read_once(self):
        for name, executable in (("a changed list", list(self.cli)),
                                 ("a moving path", (Moving(self.cli[0]), *self.cli[1:]))):
            with self.subTest(name):
                check, run = await self.both(self.request(), executable)
                self.assertEqual(check["executable"], list(self.cli))
                self.assertEqual(run["executable"], list(self.cli))

    async def test_a_relative_program_is_checked_and_run_from_one_directory(self):
        """A session resolves it where its transport starts, once, for the check
        of the run's core and for the run frame."""
        here, there = self.root / "here", self.root / "there"
        for folder in (here, there):
            folder.mkdir()
            cli = install_fake(folder, "codex", {"run": {"steps": []}})
        # a copy, because Windows has no relative path from one drive to another
        program = self.root / Path(cli[0]).name
        copy_binary(Path(cli[0]), program)
        relative = [os.path.join(".", os.path.relpath(program, there)), *cli[1:]]
        before = os.getcwd()
        self.addCleanup(os.chdir, before)
        with self.written() as frames:
            os.chdir(here)
            session = Session(self.request(), relative)
            os.chdir(there)
            await asyncio.wait_for(session.wait(), BOUND)
        self.assertEqual([frame["type"] for frame in frames], ["check", "run"])
        self.assertEqual(frames[0]["executable"], frames[1]["executable"])
        self.assertEqual(frames[1]["executable"][0], str(program))

    async def test_a_mapping_is_read_once(self):
        for entry in ("session", "start"):
            with self.subTest(entry):
                check, run = await self.both(self.request(max_used_percent=Shifting()), entry=entry)
                self.assertEqual(check["selection"]["max_used_percent"], {"$pairs": [["session", 10]]})
                self.assertEqual(run["max_used_percent"], {"session": 10.0})

    async def refusal(self, **settings) -> tuple:
        with self.assertRaises(RunSettingError) as caught:
            async with Client(executables={"codex": self.cli}).start(self.request(**settings)):
                self.fail("a handle")
        error = caught.exception
        return error.code, error.message, error.reason, error.tool

    async def test_a_value_beyond_every_limit_gets_the_refusal_of_one_just_over_it(self):
        server = lambda args: AppToolsConfig("/synthetic", args, allowed_tools=("tool",))
        app = lambda config: {"permissions": "app_tools", "app_tools": config}
        many = lambda count, item: {f"s{index}": item for index in range(count)}
        rows = (
            ("thresholds", {"max_used_percent": {"never": 1}},
             {"max_used_percent": {f"{index}{_HUGE}": 1 for index in range(200)}}),
            ("native tools", {"native_tools": ("never",)}, {"native_tools": (_HUGE,) * 200}),
            ("args", app(server(("a",) * 65)), app(server((_HUGE,) * 200))),
            ("allowed tools", app(AppToolsConfig("/synthetic", allowed_tools=("t",) * 33)),
             app(AppToolsConfig("/synthetic", allowed_tools=(_HUGE,) * 200))),
            ("servers", app(AppToolsServers(many(9, server(())))), app(AppToolsServers(many(200, server((_HUGE,)))))),
            ("one server's args", app(AppToolsServers({"s": server(("a",) * 65)})),
             app(AppToolsServers({"s": server((_HUGE,) * 200)}))),
            ("eight full servers", app(AppToolsServers(many(2, server(("a" * 5000,))))),
             app(AppToolsServers(many(8, server(("a" * 8000,)))))),
        )
        for name, over, huge in rows:
            with self.subTest(name):
                if "app_tools" in over:
                    over, huge = [{"provider": "claude", **settings} for settings in (over, huge)]
                    self.assertEqual(await self.claude_refusal(huge), await self.claude_refusal(over))
                else:
                    self.assertEqual(await self.refusal(**huge), await self.refusal(**over))

    def test_an_unused_value_takes_no_room_from_a_later_setting(self):
        """Whatever its size, so also the one that would just have filled a shared room."""
        for last in range(1800, 2300, 8):
            unused = {f"{index:03}": "x" * 988 for index in range(1023)} | {"last": "x" * last}
            request = self.request(workspace_trusted=unused, max_used_percent={"session": 50})
            selection = read_run(request, True).selection
            self.assertEqual(selection["max_used_percent"], {"$pairs": [["session", 50]]}, last)

    def test_what_a_container_writes_is_bounded_whatever_it_holds(self):
        numbers = [int("9" * 300)] * 1000
        endless = [[[""] * 1024] * 1024] * 1024
        for name, value in (("long numbers", [numbers] * 30), ("nested lists", endless),
                            ("texts beside numbers", ["x" * 60_000, numbers, numbers] * 100)):
            with self.subTest(name):
                started = time.monotonic()
                settings = read_run(self.request(native_tools=value, app_tools=value), True)
                self.assertEqual(settings.selection["native_tools"], {"$invalid": True})
                self.assertEqual(settings.selection["app_tools"], {"$invalid": True})
                self.assertLess(len(settings.frame("r")), 64 * 1024)
                self.assertLess(time.monotonic() - started, BOUND)

    async def claude_refusal(self, settings: dict) -> tuple:
        with self.assertRaises(RunSettingError) as caught:
            Session(RunRequest(cwd=str(self.root), prompt=Prompt.text("Synthetic."), **settings), None)
        error = caught.exception
        return error.code, error.message

    async def test_an_error_while_reading_the_settings_stays_inside(self):
        for name, executable in (("a failing sequence", Failing()), ("an oversized launcher", ["x" * 70_000] * 200)):
            with self.subTest(name):
                session = Session(self.request(), executable)
                result = await asyncio.wait_for(session.wait(), BOUND)
                self.assertEqual(result.status, "failed")
                self.assertNotIn("private detail", repr(result))

    async def test_the_check_and_the_run_of_a_session_share_one_deadline(self):
        ask = _run_check.check_now

        def slow(*args, **kwargs):
            time.sleep(1)
            return ask(*args, **kwargs)

        with patch.object(_client, "check_now", slow):
            before = asyncio.get_running_loop().time()
            session = Session(self.request(deadline_seconds=30), self.cli)
        await asyncio.wait_for(session.wait(), BOUND)
        self.assertLess(session._transport._facts.deadline, before + 30.5)

    async def test_overrides_without_usable_items_are_one_refusal(self):
        class Raising:
            def items(self):
                raise KeyError("private detail")

        class Plain:
            items = 3

        for value in (Raising(), Plain(), 3, "codex"):
            with self.subTest(type(value).__name__):
                with self.assertRaisesRegex(ValueError, "trusted codex or claude") as caught:
                    Client(executables=value)
                self.assertNotIn("private detail", str(caught.exception))
        for value in (None, {}, "", 0, ()):
            with self.subTest(falsy=repr(value)):
                Client(executables=value)


class SynchronousDeadlineTest(unittest.TestCase):
    """The caller of the synchronous check waits no longer than its deadline,
    and the SDK alone ends the core it started."""

    def setUp(self):
        #: Every signal and reap of the started core: (what, the thread).
        self.events = []
        self.processes = []
        self.threads = []

    def observed(self, start):
        """`start`, with the process's signals and its reaping recorded."""
        def observe(path):
            self.threads.append(threading.current_thread())
            process = start(path)
            self.processes.append(process)
            for name in ("kill", "poll", "wait"):
                def call(*args, _name=name, _real=getattr(process, name), **kwargs):
                    if _name == "kill":
                        self.events.append(("kill", threading.current_thread().name))
                    before = process.returncode
                    result = _real(*args, **kwargs)
                    if before is None and process.returncode is not None:
                        self.events.append(("reap", threading.current_thread().name))
                    return result

                setattr(process, name, call)
            return process

        return observe

    #: A deadline long after the process exists, also where starting one is slow.
    STARTED = 5

    def ask(self, start, core=None, frame=b"", budget=STARTED) -> None:
        """One check which times out in its budget."""
        answers = []
        with patch.object(_run_check, "_start", self.observed(start)):
            began = time.monotonic()
            caller = threading.Thread(target=lambda: answers.append(
                _run_check.check_now(core or real_core(), "held", frame, budget)), daemon=True)
            caller.start()
            caller.join(BOUND)
            elapsed = time.monotonic() - began
        self.assertEqual([answer.code for answer in answers], ["timeout"])
        self.assertLess(elapsed, budget + 4)

    def reaped(self, *threads: str) -> None:
        """The core was reaped, by one of `threads` alone, and nothing signalled it later."""
        deadline = time.monotonic() + BOUND
        while not any(what == "reap" for what, _ in self.events) and time.monotonic() < deadline:
            time.sleep(0.02)
        self.assertIsNotNone(self.processes[0].returncode)
        signalled = {name for _, name in self.events}
        self.assertEqual(len(signalled), 1, self.events)
        self.assertLessEqual(signalled, set(threads))
        self.assertIn("kill", [what for what, _ in self.events])  # it did not just exit by itself
        self.assertEqual(self.events[-1][0], "reap")

    def dialogue_ends(self, *reapers: str) -> None:
        """The dialogue ends, and one of `reapers` is the only thread that ever signalled the core."""
        self.threads[0].join(BOUND)
        self.assertFalse(self.threads[0].is_alive())
        self.reaped(*reapers)

    def fake(self, *steps) -> Path:
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        core = Path(folder.name) / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
        install_sidecar(fake_core(), core, {"stdin": "on_demand", "steps": list(steps)}, "core.jsonl")
        return core

    def held(self):
        """A start whose core's output another holder keeps open, and the way to close it."""
        read, write = os.pipe()
        closed, start = [], _run_check._start

        def close():
            if not closed:
                closed.append(os.close(write))

        def held(path):
            process = start(path)
            process.stdout.close()
            process.stdout = os.fdopen(read, "rb", 0)
            return process

        self.addCleanup(close)
        return held, close

    def test_a_core_behind_an_open_pipe_is_reaped(self):
        start, close = self.held()
        self.ask(start)
        self.reaped("agent-subprocess-check-reaper")
        self.assertTrue(self.threads[0].is_alive())  # blocked on the pipe, without the core
        close()
        self.dialogue_ends("agent-subprocess-check-reaper")

    def test_a_core_the_system_will_not_kill_is_reaped_when_it_exits(self):
        start = _run_check._start

        def unkillable(path):
            process = start(path)

            def kill():
                raise PermissionError("synthetic")

            process.kill = kill
            return process

        self.ask(unkillable, self.fake({"sleep_ms": 10_000}))
        self.reaped("agent-subprocess-check-reaper")
        self.dialogue_ends("agent-subprocess-check-reaper")

    def test_a_core_that_answered_and_stays_is_the_reapers(self):
        """The deadline passes while the dialogue waits for the exit."""
        hello = {"type": "hello", "protocol": 1, "core_version": "0.18.0", "features": CURRENT}
        answer = {"type": "checked", "id": "held", "refusal": None, "control_lane": False}
        core = self.fake({"emit": hello}, {"read_stdin": {"lines": 1}}, {"emit": answer}, {"close_stdout": True},
                         {"sleep_ms": 30_000})
        self.ask(_run_check._start, core, b"{}\n")
        self.reaped("agent-subprocess-check-reaper")
        self.dialogue_ends("agent-subprocess-check-reaper")

    def test_a_start_that_hangs_is_left_and_its_process_reaped(self):
        release = threading.Event()
        self.addCleanup(release.set)
        start = _run_check._start

        def hung(path):
            release.wait(BOUND)
            return start(path)

        self.ask(hung, budget=0.5)
        self.assertEqual(self.processes, [])
        release.set()
        self.dialogue_ends("agent-subprocess-check")

    def test_an_interrupt_while_the_dialogue_starts_still_abandons_it(self):
        begin = threading.Thread.start

        def interrupted(thread):
            begin(thread)
            if thread.name == "agent-subprocess-check":
                raise KeyboardInterrupt

        core = self.fake({"sleep_ms": 10_000})
        with patch.object(_run_check, "_start", self.observed(_run_check._start)), \
                patch.object(threading.Thread, "start", interrupted), self.assertRaises(KeyboardInterrupt):
            _run_check.check_now(core, "held", b"", self.STARTED)
        deadline = time.monotonic() + BOUND
        while not self.threads and time.monotonic() < deadline:
            time.sleep(0.02)
        # The core is the reaper's if it existed at the interrupt, else the dialogue's,
        # and the dialogue may end before the reaper has reaped.
        self.dialogue_ends("agent-subprocess-check", "agent-subprocess-check-reaper")

    def test_a_dialogue_that_cannot_start_raises_to_the_caller(self):
        with patch.object(threading.Thread, "start", side_effect=RuntimeError("synthetic")), \
                self.assertRaisesRegex(RuntimeError, "synthetic"):
            _run_check.check_now(real_core(), "held", b"", self.STARTED)


if __name__ == "__main__":
    unittest.main()
