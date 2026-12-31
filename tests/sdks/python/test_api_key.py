"""A Claude run with an API key, through the public client.

The fake CLI answers as Claude Code 2.1.358 does for a key. Every test uses a
made-up key and looks for it in whatever the library shows.
"""

import asyncio
import copy
import dataclasses
import functools
import gc
import json
import logging
import os
import pickle
import sys
import tempfile
import threading
import traceback
import types
import unittest
from collections.abc import Mapping
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _repository import CURRENT
from _scenarios import install_sidecar, read_observations, workspace_directory
from agent_subprocess import (ApiKeyAuth, Client, Prompt, ReportSpec, ReportType, RunRequest, RunSettingError,
                              Session, _client)
from agent_subprocess._codec import run_request
from agent_subprocess._codec.errors import WireError
from agent_subprocess._operations.requests import RequestFrame
from agent_subprocess._transport.core_transport import CoreTransport

KEY = "made-up-api-key-that-must-not-show"
MARK = "made-up-api-key"
PROMPT = "Synthetic."
SESSION = "00000000-0000-4000-8000-0000000000aa"
ACCOUNT = {"loggedIn": True, "authMethod": "api_key", "apiProvider": "firstParty",
           "apiKeySource": "ANTHROPIC_API_KEY"}
NAMED = {"tokenSource": "none", "apiKeySource": "ANTHROPIC_API_KEY", "apiProvider": "firstParty"}
VARIABLES = ["ANTHROPIC_API_KEY", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"]


def holds_key(root: object, apps: tuple = ()) -> bool:
    """Whether any text or bytes reachable from `root`, such as a result or an
    event, is the key, apart from what belongs to the application (`apps`), modules, classes and the loop."""
    seen, waiting = {id(value) for value in apps}, [root]
    while waiting:
        value = waiting.pop()
        if id(value) in seen or isinstance(value, (type, types.ModuleType, asyncio.AbstractEventLoop)):
            continue
        seen.add(id(value))
        if isinstance(value, str):
            if MARK in value:
                return True
        elif isinstance(value, (bytes, bytearray, memoryview)):
            if MARK.encode() in bytes(value):
                return True
        elif isinstance(value, types.FunctionType):  # not its globals
            waiting.extend([*(value.__closure__ or ()), *(value.__defaults__ or ())])
        else:
            waiting.extend(gc.get_referents(value))
    return False


class Trace:
    """What the transport's test trace would keep."""

    def __init__(self):
        self.frames = []

    def record(self, event: str, **detail) -> None:
        pass

    async def frame(self, line: bytearray) -> None:
        self.frames.append(bytes(line))


# The folder in which the fake CLI writes a record before it moves it into its log.
RECORDS = ".fake-observations"


def reported(state: str) -> dict:
    return {"send": {"type": "command_lifecycle", "command_uuid": {"$var": "prompt"}, "state": state,
                     "session_id": SESSION}}


def script(account: dict = NAMED, *, failure: tuple[str, int, str] | None = None) -> list:
    """The answering process; `failure` is (category, status, text) of a refused request."""
    init = {"type": "system", "subtype": "init", "session_id": SESSION, "model": "claude-haiku-synthetic",
            "tools": [], "mcp_servers": [], "apiKeySource": "ANTHROPIC_API_KEY", "permissionMode": "dontAsk",
            "slash_commands": [], "skills": [], "agents": ["general-purpose"], "plugins": []}
    result = {"type": "result", "subtype": "success", "is_error": False, "session_id": SESSION, "num_turns": 1,
              "result": "Synthetic answer", "user_message_uuid": {"$var": "prompt"}, "total_cost_usd": 0.001,
              "usage": {"input_tokens": 1, "output_tokens": 1,
                        "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
    answer = [{"send": init}]
    if failure is not None:
        category, status, text = failure
        answer.append({"send": {"type": "assistant", "error": category, "session_id": SESSION,
                                "parent_tool_use_id": None, "message": {
                                    "role": "assistant", "model": "<synthetic>",
                                    "content": [{"type": "text", "text": text}]}}})
        result.update(is_error=True, result=text, api_error_status=status)
    return [
        {"expect": {"type": "control_request", "request": {"subtype": "initialize"}},
         "capture": {"id": "/request_id"}},
        {"send": {"type": "system", "subtype": "ui_invalidate", "event": "ui.render"}},
        {"send": {"type": "control_response", "response": {
            "request_id": {"$var": "id"}, "subtype": "success",
            "response": {"remote_control_available": False, "commands": [], "account": account}}}},
        {"expect": {"type": "user"}, "capture": {"prompt": "/uuid"}},
        reported("queued"), reported("started"), *answer, {"send": result}, reported("completed"),
    ]


class Type(unittest.TestCase):
    def test_the_key_has_no_text_form(self):
        auth = ApiKeyAuth(KEY)
        run = RunRequest("claude", ".", Prompt.text(PROMPT), auth=auth)
        for shown in (repr(auth), str(auth), repr(run), str(dataclasses.asdict(run)), str(vars(type(auth)))):
            self.assertFalse(MARK in shown, "a text form carries the key")
        self.assertIs(copy.copy(auth), auth)
        self.assertIs(copy.deepcopy(auth), auth)
        for value in (auth, run):
            with self.assertRaises(TypeError) as raised:
                pickle.dumps(value)
            self.assertFalse(MARK in str(raised.exception), "the refusal to pickle carries the key")

    def test_only_a_text_or_a_callable(self):
        for value in (None, 7, b"key"):
            with self.assertRaises(TypeError):
                ApiKeyAuth(value)

    def test_a_request_without_auth_runs_on_the_plan(self):
        self.assertEqual(RunRequest("claude", ".", Prompt.text(PROMPT)).auth, "subscription")


class OlderCore(unittest.IsolatedAsyncioTestCase):
    """A core without the feature would pass over `auth` and run on the plan."""

    @unittest.skipIf(os.name == "nt", "The stand-in core is a script.")
    async def test_it_is_refused_and_never_sees_the_key(self):
        with tempfile.TemporaryDirectory() as folder:
            core, seen = Path(folder, "core"), Path(folder, "seen")
            hello = {"type": "hello", "protocol": 1, "core_version": "0.24.0", "features": list(CURRENT)}
            core.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            f"print(json.dumps({hello!r}), flush=True)\n"
                            f"open({str(seen)!r}, 'a').write(sys.stdin.read())\n")
            core.chmod(0o700)
            request = RunRequest("claude", folder, Prompt.text(PROMPT), auth=ApiKeyAuth(KEY))
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(core)}):
                results = [await Client().run(request), await Session(request, None).wait()]
            for result in results:
                self.assertEqual((result.status, result.error.code), ("failed", "unsupported_setting"), result)
                self.assertIn("takes no API key", result.error.message)
            self.assertEqual(seen.read_text() if seen.exists() else "", "")


class _Runs(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        real_core()
        self.folder = Path(self.enterContext(workspace_directory())).resolve()
        self.workspace, self.store = self.folder / "workspace", self.folder / "store"
        self.workspace.mkdir()
        self.store.mkdir(mode=0o700)
        self.launcher = self.folder / ("claude.exe" if os.name == "nt" else "claude")
        # A key or proxy of the surrounding environment must not reach Claude.
        self.enterContext(patch.dict(os.environ, {
            "CLAUDE_CONFIG_DIR": str(self.store), "ANTHROPIC_API_KEY": "surrounding-value",
            "ANTHROPIC_AUTH_TOKEN": "surrounding-value", "ANTHROPIC_BASE_URL": "http://127.0.0.1:9"}))

    def install(self, steps: list, account: dict = ACCOUNT, **more) -> Client:
        install_sidecar(fake_cli(), self.launcher, {
            "version": "2.1.358 (Claude Code)",
            "account": {"result": {**account, "configDirectory": str(self.store)}},
            "session": {"script": steps},
            "record_env": [*VARIABLES, "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "CLAUDE_CONFIG_DIR", "HOME"],
            **more,
        }, "observations.jsonl")
        return Client(executables={"claude": str(self.launcher)})

    def request(self, **more) -> RunRequest:
        more.setdefault("auth", ApiKeyAuth(KEY))
        return RunRequest("claude", str(self.workspace), Prompt.text(PROMPT), **more)

    def observed(self) -> list[dict]:
        """Every record of the fake CLI, with what a process that was ended
        early wrote but had not moved into the log yet."""
        rows = read_observations(self.folder / "observations.jsonl")
        pending = self.folder / RECORDS / "pending"
        if pending.exists():  # a copy of the log with the next record behind it
            for line in pending.read_bytes().split(b"\n")[len(rows):]:
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    if line:
                        rows.append({"cut_off": line.decode("utf-8", "replace")})
        return rows

    def prompts(self) -> int:
        """A record that was cut off while it told of input counts, to be safe."""
        return sum(row.get("received", {}).get("type") == "user" or '"received"' in row.get("cut_off", "")
                   for row in self.observed())

    async def run_once(self, client: Client, request: RunRequest):
        """The result, after the key was searched for in everything the run left."""
        with self.assertLogs("agent_subprocess", logging.DEBUG) as logs:
            logging.getLogger("agent_subprocess").debug("start")
            async with client.start(request) as session:
                events = [event async for event in session.events()]
                result = await session.wait()
        self.events = events
        for value in (result, *events):
            self.assertFalse(holds_key(value), "a result or an event carries the key")
        for text in (repr(session), *logs.output, *(str(vars(record)) for record in logs.records)):
            self.assertFalse(MARK in text, "a repr or a log carries the key")
        self.assert_isolated()
        return result

    def assert_isolated(self):
        """Only the status check and the answering process hold the key, and no argument or file does."""
        for row in self.observed():
            if "argv" not in row:
                continue
            self.assertFalse(MARK in json.dumps(row["argv"]), "an argument carries the key")
            probe = {"--help", "--version"} & set(row["argv"])
            env = row.get("env", {})
            self.assertTrue((env.get("ANTHROPIC_API_KEY") == KEY) is not bool(probe),
                            "the key is in the wrong processes")
            self.assertFalse(env.get("ANTHROPIC_API_KEY") == "surrounding-value", "a surrounding key got through")
            self.assertIsNone(env.get("ANTHROPIC_AUTH_TOKEN"))
            self.assertIsNone(env.get("ANTHROPIC_BASE_URL"))
        for path in self.folder.rglob("*"):
            # The fake CLI's own script is the test's input, not something a run left.
            own = path.name == "observations.jsonl" or RECORDS in path.relative_to(self.folder).parts
            if path.is_file() and not own and not path.name.endswith("scenario.json"):
                self.assertFalse(MARK.encode() in path.read_bytes(), f"{path.name} carries the key")


class Runs(_Runs):
    async def test_a_record_not_yet_in_the_log_is_read(self):
        log = self.folder / "observations.jsonl"
        first, prompt = b'{"kind":"session","pid":1}\n', b'{"kind":"session","pid":1,"received":{"type":"user"}}\n'
        log.write_bytes(first)
        (self.folder / RECORDS).mkdir()
        for pending, prompts in ((first + prompt, 1), (first + prompt[:40], 1), (first[:9], 0)):
            (self.folder / RECORDS / "pending").write_bytes(pending)
            self.assertEqual((self.prompts(), self.observed()[0]["pid"]), (prompts, 1))

    async def test_a_run_uses_the_key(self):
        result = await self.run_once(self.install(script()), self.request())
        self.assertEqual((result.status, result.error), ("succeeded", None))
        self.assertEqual((result.auth_source, result.text), ("api_key", "Synthetic answer"))
        self.assertEqual(result.usage_readings, ())
        self.assertEqual(self.prompts(), 1)

    async def test_the_account_folder_of_each_call_reaches_both_processes(self):
        for name in ("first", "second"):
            home = self.folder / name
            self.store = home / "account"
            self.store.mkdir(parents=True, mode=0o700)
            (self.folder / "observations.jsonl").unlink(missing_ok=True)
            with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.store), "HOME": str(home)}):
                result = await self.run_once(self.install(script()), self.request())
            self.assertEqual(result.status, "succeeded", result.error)
            keyed = [row["env"] for row in self.observed() if row.get("env", {}).get("ANTHROPIC_API_KEY")]
            self.assertEqual(len(keyed), 2)
            for env in keyed:
                self.assertEqual((env["CLAUDE_CONFIG_DIR"], env["HOME"]), (str(self.store), str(home)))

    async def test_a_callable_is_asked_once_for_each_run(self):
        asked = []

        def key():
            asked.append(True)
            return KEY

        client = self.install(script())
        await self.run_once(client, self.request(auth=ApiKeyAuth(key)))
        self.assertEqual(len(asked), 1)

    async def test_a_callable_that_fails_tells_nothing(self):
        def key():
            raise RuntimeError(KEY)

        client = self.install(script())
        with self.assertRaises(RunSettingError) as raised:
            await client.run(self.request(auth=ApiKeyAuth(key)))
        shown = f"{raised.exception!r} {raised.exception.__cause__!r}"
        self.assertFalse(MARK in shown, "the refusal repeats the key")
        self.assertIsNone(raised.exception.__context__)
        self.assertEqual(self.observed(), [])

    async def test_a_persistent_run_and_its_resume_name_the_key(self):
        client = self.install(script())
        first = await self.run_once(client, self.request(session="persistent"))
        self.assertEqual(first.status, "succeeded", first.error)
        self.assertEqual(first.native_session_id, SESSION)
        again = self.request(session="persistent", resume_session_id=first.native_session_id)
        second = await self.run_once(client, again)
        self.assertEqual((second.status, second.auth_source), ("succeeded", "api_key"), second.error)
        answering = [row["argv"] for row in self.observed()
                     if row.get("kind") == "session" and "argv" in row and "--help" not in row["argv"]]
        self.assertEqual(len(answering), 2)
        self.assertNotIn("--resume", answering[0])
        self.assertEqual(answering[1][answering[1].index("--resume") + 1], SESSION)

    async def test_every_opt_in_of_a_run(self):
        schema = {"type": "object", "properties": {"n": {"type": "integer"}},
                  "required": ["n"], "additionalProperties": False}
        steps = script()
        for step in steps:
            record = step.get("send", {})
            if record.get("subtype") == "init":
                record["tools"] = ["StructuredOutput"]
            if record.get("type") == "result":
                record["structured_output"] = {"n": 1}
        request = self.request(output_schema=schema, tags={"a": "b"}, model="haiku", effort="low")
        result = await self.run_once(self.install(steps), request)
        self.assertEqual((result.status, result.structured_output), ("succeeded", {"n": 1}), result.error)
        self.assertEqual(result.tags, {"a": "b"})

    async def test_answer_deltas_of_a_run(self):
        steps = script()
        delta = {"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": None, "event": {
            "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Synthetic "}}}
        steps.insert(-2, {"send": delta})
        result = await self.run_once(self.install(steps), self.request(answer_deltas=True))
        self.assertEqual(result.status, "succeeded", result.error)
        self.assertIn("Synthetic ", [event.text for event in self.events if event.kind == "answer_delta"])

    @unittest.skipUnless(sys.platform == "darwin", "Claude reports are verified on macOS only.")
    async def test_reports_of_a_run(self):
        line = "@@report " + json.dumps({"name": "step", "fields": {"note": KEY}}) + "\n"
        def stream(**event):
            return {"send": {"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": None, "event": event}}

        answer = {"send": {"type": "assistant", "session_id": SESSION, "parent_tool_use_id": None,
                           "uuid": "00000000-0000-4000-8000-0000000000bb",
                           "message": {"id": "primary", "content": [{"type": "text", "text": line}]}}}
        steps = script()
        steps[-2:-2] = [
            stream(type="message_start", message={"id": "primary"}),
            stream(type="content_block_start", index=0, content_block={"type": "text"}),
            stream(type="content_block_delta", index=0, delta={"type": "text_delta", "text": line}),
            answer,
            stream(type="content_block_stop", index=0),
            stream(type="message_stop"),
        ]
        request = self.request(reports=ReportSpec([ReportType("step", {"note": "string"})]))
        result = await self.run_once(self.install(steps), request)
        self.assertEqual((result.status, result.auth_source), ("succeeded", "api_key"), result.error)
        self.assertEqual([dict(event.report.fields) for event in self.events if event.kind == "report"],
                         [{"note": "[key removed]"}])

    async def test_a_cli_that_repeats_the_key_shows_it_nowhere(self):
        echo = f"Synthetic {KEY}"
        answer = script()
        answer[-2]["send"]["result"] = echo
        failing = script(failure=("unknown", 400, echo))
        dying = [*script()[:4], {"stderr": echo}, {"exit": 1}]
        for name, steps, status in (("answer", answer, "succeeded"), ("error result", failing, "failed"),
                                    ("stderr", dying, "failed")):
            with self.subTest(name):
                account = {**ACCOUNT, "email": KEY}  # the status check repeats it too
                result = await self.run_once(self.install(steps, account), self.request())
                self.assertEqual(result.status, status, result.error)
                if name == "answer":
                    self.assertTrue(result.text == "Synthetic [key removed]", "the answer kept the key")

    async def test_a_second_answer_to_the_proof_takes_the_sign_in_back(self):
        # The second answer ends the run, so Claude has nothing to send after it.
        steps = script()[:-2]
        steps.append(steps[2])
        result = await self.run_once(self.install(steps), self.request())
        self.assertEqual((result.status, result.error.code, result.auth_source), ("failed", "auth_mismatch", None))

    async def test_a_run_on_the_plan_after_one_with_a_key(self):
        await self.run_once(self.install(script()), self.request())
        (self.folder / "observations.jsonl").unlink()
        init = {**script()[6]["send"], "apiKeySource": "none"}
        result = {**script()[7]["send"], "user_message_uuid": None}
        plan = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}
        steps = [{"read_stdin": {"expect": PROMPT}}, {"emit": init}, {"emit": result}]
        client = self.install([], plan, run={"steps": steps})
        second = await client.run(self.request(auth="subscription"))
        self.assertEqual((second.status, second.auth_source), ("succeeded", "subscription"), second.error)
        given = [row["env"] for row in self.observed() if "argv" in row]
        self.assertFalse(any(env.get("ANTHROPIC_API_KEY") for env in given), "the key outlived its run")

    async def test_the_key_leaves_a_session(self):
        app = ApiKeyAuth(lambda: "".join((MARK, KEY[len(MARK):])))
        request = self.request(auth=app)
        self.assertTrue(holds_key(ApiKeyAuth("".join((MARK, "x")))), "the walk finds nothing")
        client = self.install(script())
        async with client.start(request) as session:
            await session.wait()
        self.assertFalse(holds_key(session, (app, request)), "a finished session holds the key")

        silent = self.install([script()[0], {"sleep_ms": 30_000}])
        async with silent.start(request) as session:
            await asyncio.sleep(2)
            self.assertFalse(holds_key(session, (app, request)), "a written request left the key behind")
            await session.cancel()
            self.assertEqual((await session.wait()).status, "cancelled")
        self.assertFalse(holds_key(session, (app, request)), "a cancelled session holds the key")

        refused = Client(executables={"claude": str(self.launcher)}, local_only=True)
        async with refused.start(request) as session:
            self.assertEqual((await session.wait()).status, "failed")
        self.assertFalse(holds_key(session, (app, request)), "a refused session holds the key")

        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(self.folder / "no-core")}):
            session = Session(request, None)
        self.assertEqual((await session.wait()).status, "failed")
        self.assertFalse(holds_key(session, (app, request)), "a session without a core holds the key")

        codex = dataclasses.replace(request, provider="codex")
        try:  # not assertRaises, which drops the traceback
            Session(codex, None)
        except RunSettingError as error:
            raised = error
        else:
            self.fail("a key with Codex was not refused")
        for frame, _ in traceback.walk_tb(raised.__traceback__.tb_next):
            self.assertFalse(holds_key(dict(frame.f_locals), (app, request, codex)),
                             f"the refusal's {frame.f_code.co_name} holds the key")

    async def test_a_cancel_while_the_schema_is_read_leaves_no_key(self):
        entered, release, threads = threading.Event(), threading.Event(), []
        loop_thread = threading.get_ident()

        class Slow(Mapping):
            """A schema that takes its time where the frame is encoded."""

            def __getitem__(self, name):
                return {"type": "object"}[name]

            def __len__(self):
                return 1

            def __iter__(self):
                if threading.get_ident() != loop_thread:
                    threads.append(threading.get_ident())
                    entered.set()
                    release.wait(30)
                return iter(["type"])

        app = ApiKeyAuth(lambda: "".join((MARK, KEY[len(MARK):])))
        request = self.request(auth=app, output_schema=Slow())
        async with self.install(script()).start(request) as session:
            try:
                self.assertTrue(await asyncio.to_thread(entered.wait, 30), "the schema was not read")
                await session.cancel()
                self.assertEqual((await session.wait()).status, "cancelled")
                self.assert_no_key_held(session, (app, request), threads[0])
            finally:
                release.set()

    @unittest.skipUnless(sys.platform == "darwin", "Claude reports are verified on macOS only.")
    async def test_a_cancel_while_the_report_types_are_read_again_leaves_no_key(self):
        entered, release, threads, reads = threading.Event(), threading.Event(), [], []
        loop_thread = threading.get_ident()

        class Slow(ReportSpec):
            """Report types that take their time when they are read a second time."""

            def __getattribute__(self, name):
                if name == "reports" and threading.get_ident() != loop_thread:
                    reads.append(name)
                    if len(reads) == 2:
                        threads.append(threading.get_ident())
                        entered.set()
                        release.wait(30)
                return object.__getattribute__(self, name)

        app = ApiKeyAuth(lambda: "".join((MARK, KEY[len(MARK):])))
        request = self.request(auth=app, reports=Slow((ReportType("step", {"note": "string"}),)))
        async with self.install(script()).start(request) as session:
            try:
                self.assertTrue(await asyncio.to_thread(entered.wait, 30), "the types were not read twice")
                await session.cancel()
                self.assertEqual((await session.wait()).status, "cancelled")
                self.assert_no_key_held(session, (app, request), threads[0])
            finally:
                release.set()

    def assert_no_key_held(self, session: Session, apps: tuple, thread: int):
        """Neither the session, an encoded frame nor the blocked worker holds the key."""
        self.assertFalse(holds_key(session, apps), "a cancelled session holds the key")
        written = [bytes(held.data) for held in gc.get_objects() if isinstance(held, RequestFrame)]
        self.assertFalse(any(MARK.encode() in data for data in written), "an encoded frame holds the key")
        frame = sys._current_frames()[thread]
        while frame is not None:
            self.assertFalse(holds_key(dict(frame.f_locals), apps), f"{frame.f_code.co_name} holds the key")
            frame = frame.f_back

    async def test_a_frame_with_a_key_keeps_the_limit(self):
        line, auth = b'{"type":"run"}\n', ApiKeyAuth(KEY)
        whole = run_request._add_key(line, auth)
        with patch.object(run_request, "MAX_OUTBOUND_FRAME_BYTES", len(whole)):
            self.assertEqual(len(run_request._add_key(line, auth)), len(whole))
        with patch.object(run_request, "MAX_OUTBOUND_FRAME_BYTES", len(whole) - 1):
            with self.assertRaises(WireError):
                run_request._add_key(line, auth)

    async def test_no_raw_frame_of_a_run_with_a_key_is_traced(self):
        for auth, traced in ((ApiKeyAuth(KEY), False), ("subscription", True)):
            trace = Trace()
            client = self.install(script())
            with patch.object(_client, "CoreTransport", functools.partial(CoreTransport, trace=trace)):
                await client.run(self.request(auth=auth))
            self.assertEqual(bool(trace.frames), traced)

    async def test_another_sign_in_sends_no_prompt(self):
        plan = {"apiProvider": "firstParty", "subscriptionType": "Claude Max"}
        # The run ends at the answer to `initialize`, so Claude expects no prompt.
        client = self.install(script(plan)[:3])
        result = await self.run_once(client, self.request())
        self.assertEqual((result.status, result.error.code, result.auth_source), ("failed", "auth_mismatch", None))
        self.assertEqual(self.prompts(), 0)

    async def test_a_refusal_of_the_provider(self):
        cases = (("authentication_failed", 401, "Invalid API key", "credentials_refused"),
                 ("billing_error", 402, "Credit balance is too low", "credit_exhausted"),
                 ("unknown", 402, "API Error: 402 status code (no body)", "provider_error"))
        for category, status, text, code in cases:
            with self.subTest(code):
                client = self.install(script(failure=(category, status, text)))
                result = await self.run_once(client, self.request())
                self.assertEqual((result.error.code, result.auth_source), (code, "api_key"), result.error)

    async def test_a_stop_and_a_timeout(self):
        silent = [script()[0], {"sleep_ms": 30_000}]
        client = self.install(silent)
        result = await self.run_once(client, self.request(deadline_seconds=5))
        self.assertEqual(result.status, "timed_out", result.error)
        async with client.start(self.request()) as session:
            await asyncio.sleep(2)
            await session.cancel()
            result = await session.wait()
        self.assertEqual(result.status, "cancelled", result.error)
        self.assertEqual(self.prompts(), 0)
        self.assert_isolated()

    async def test_a_key_that_is_no_key_starts_nothing_and_is_not_repeated(self):
        client = self.install(script())
        for value in (KEY + "\n", " " + KEY, KEY + " ", KEY + "\x00", KEY + "\u00e9", "", MARK * 500):
            with self.subTest(length=len(value), end=ascii(value[-1:])):
                result = await client.run(self.request(auth=ApiKeyAuth(value)))
                self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"), result.error)
                self.assertIn("printable ASCII", result.error.message)
                self.assertFalse(holds_key(result), "the refusal repeats the key")
        self.assertEqual(self.observed(), [])

    async def test_a_key_that_no_frame_can_hold_is_not_repeated(self):
        client = self.install(script())
        for name, value in (("surrogate", KEY + "\udcff"), ("too long for a frame", MARK * 700_000)):
            with self.subTest(name):
                result = await client.run(self.request(auth=ApiKeyAuth(value)))
                self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"), result.error)
                self.assertFalse(holds_key(result), "the refusal repeats the key")
        self.assertEqual(self.observed(), [])

    async def test_local_calls_only_refuses_a_key_before_a_start(self):
        self.install(script())
        client = Client(executables={"claude": str(self.launcher)}, local_only=True)
        result = await client.run(self.request())
        self.assertEqual(result.error.code, "local_only_refused", result.error)
        self.assertEqual(self.observed(), [])

    async def test_other_routes_are_refused_before_a_start(self):
        client = self.install(script())
        refused = (
            {"max_used_percent": {"weekly": 50}},
            {"permissions": "workspace_read"},
            {"permissions": "user_cli", "workspace_trusted": True},
            {"native_tools": ("web_search",)},
        )
        codex = dataclasses.replace(self.request(), provider="codex")
        for request in (*(self.request(**more) for more in refused), codex):
            with self.subTest(request=request):
                with self.assertRaises(RunSettingError) as raised:
                    await client.run(request)
                self.assertEqual(raised.exception.code, "unsupported_setting")
                self.assertIn("API key", str(raised.exception))
        self.assertEqual(self.observed(), [])

    async def test_feature_status_follows_the_start(self):
        client = self.install(script())
        entries = await client.list_providers(operation="run")
        rows = {entry.provider: {row.name: row for row in entry.feature_status(operation="run")}
                for entry in entries}
        self.assertFalse(rows["codex"]["api_key_auth"].available)
        self.assertIn("Codex", rows["codex"]["api_key_auth"].message)
        claude = next(entry for entry in entries if entry.provider == "claude")
        chosen = claude.feature_status(operation="run", selected=("api_key_auth", "usage_headroom"))
        row = next(row for row in chosen if row.name == "api_key_auth")
        self.assertEqual((row.available, row.code), (False, "unsupported_setting"), row)
        self.assertIn("usage guard", row.message)


if __name__ == "__main__":
    unittest.main()
