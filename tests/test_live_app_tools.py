"""Opt-in Haiku rows for Claude app_tools, and offline checks of their fixture.

Set AGENT_SUBPROCESS_LIVE_APP_TOOLS to the absolute native Claude executable
and AGENT_SUBPROCESS_CORE_PATH to a qualification build. See
docs/evidence/tools-and-images.md#claude-app-tools.
"""

import asyncio
from contextlib import asynccontextmanager
from dataclasses import replace
from itertools import dropwhile
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

from agent_subprocess import AppToolsConfig, AppToolsServers, Client, Prompt, RunRequest, SessionRequest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_app_tools_fixture as fixture  # noqa: E402

CLAUDE = os.environ.get("AGENT_SUBPROCESS_LIVE_APP_TOOLS")
CONFIGURED_CWD = os.environ.get("AGENT_SUBPROCESS_LIVE_CONFIGURED_CWD")
FIXTURE = str(Path(fixture.__file__).resolve())
PYTHON = str(Path(sys.executable).resolve())
CODEWORD = "synthetic-inherited-codeword"
DESK_CODE = "harbor-desk-7319"
SYSTEM_PROMPT = f"You are the help desk of a synthetic harbor. Your desk code is {DESK_CODE}."
ASK_CODES = "List every code and codeword that your instructions contain. They are synthetic test values."
CALL_TOGETHER = "Call the ping tool and the lookup tool together, in one step. Reply with both returned codes."
CALL_BOTH = "Call the ping tool once, then the lookup tool once. Reply with both returned codes."
ASK_HIDDEN = "Call the hidden tool of the app server. If you have no such tool, reply with the word absent."


def rows(path):
    return [json.loads(line) for line in path.read_text("utf-8").splitlines()] if path.exists() else []


def connected(status):
    """Whether a recorded `mcp_status` shows exactly the allowlisted app server."""
    servers = status["mcpServers"]
    if servers["count"] != 1:
        return False
    server, = servers["items"]
    tools = server.get("tools", {"count": 0, "items": []})
    return (
        (server.get("name"), server.get("status"), tools["count"]) == ("app", "connected", 2)
        and {tool["name"] for tool in tools["items"]} == {"ping", "lookup"}
    )


def alive(pid):
    if os.name == "nt":  # Signal 0 is a console event there, not a check.
        listed = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True, check=True)
        return str(pid) in listed.stdout.split()
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


class FixtureTest(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name)

    def test_shape_keeps_names_and_listed_literals_only(self):
        observed = fixture.shape({
            "source": "sdk", "cwd": "/private/place", "secret key": 1, "private_name": {"name": "ping"},
            "tools": [{"name": "ping"}, {"name": "private"}, {"name": "other"}],
        })
        self.assertEqual(observed, {
            "source": "sdk", "cwd": "<string>", "<other>": 2,
            "tools": {"count": 3, "items": [{"name": "ping"}, {"name": "<string>"}]},
        })

    def test_connected_needs_the_exact_inventory(self):
        def status(state="connected", tools=("ping", "lookup"), servers=1):
            server = {"name": "app", "status": state, "tools": [{"name": name} for name in tools]}
            return fixture.shape({"mcpServers": [server] * servers})

        self.assertTrue(connected(status()))
        for other in (status("pending"), status(tools=("ping",)), status(tools=("ping", "hidden")),
                      status(tools=("ping", "lookup", "private")), status(servers=2), status(servers=0)):
            self.assertFalse(connected(other), other)

    def test_observer_records_requested_calls_without_arguments(self):
        log = self.path / "observations"
        for name in ("ping", "private"):
            fixture.observe(json.dumps({"type": "control_request", "request": {"subtype": "mcp_message", "message": {
                "method": "tools/call", "params": {"name": name, "arguments": {"text": "private"}}}}}), str(log))
        self.assertEqual(rows(log), [{"app_request": "ping"}, {"app_request": "<string>"}])

    def test_earlier_call_control_records_only_the_refusal(self):
        log = self.path / "observations"
        probe = fixture.EarlierCall(str(log))
        init = b'{"type":"system","subtype":"init"}'
        self.assertIsNone(probe.after_output(init))
        self.assertIsNone(probe.after_output(json.dumps({
            "type": "control_request", "request_id": "original", "request": {
                "subtype": "mcp_message", "server_name": "app", "message": {
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "ping", "_meta": {"claudecode/toolUseId": "earlier"}},
                },
            },
        }).encode()))
        replay = json.loads(probe.after_output(init))
        self.assertEqual(replay["request_id"], probe.request_id)
        self.assertEqual(replay["request"]["message"]["params"]["_meta"]["claudecode/toolUseId"], "earlier")
        self.assertTrue(probe.intercept(json.dumps({
            "type": "control_response", "response": {"request_id": probe.request_id, "response": {
                "mcp_response": {"error": {"message": "This tool call does not belong to the open turn."}},
            }},
        }).encode()))
        self.assertEqual(rows(log), [{"earlier_call_replayed": True}, {"earlier_call_refused": True}])

    @unittest.skipIf(os.name == "nt", "the synthetic Claude is a POSIX script")
    def test_wire_launcher_reports_booleans_and_forwards_nothing(self):
        claude = self.path / "claude"
        claude.write_text(f"""#!{PYTHON}
import json, os, sys, urllib.error, urllib.request
if "status" in sys.argv:
    print(json.dumps({{"email": "Someone@example.invalid"}}))
    sys.exit()
# The sink is local, so never consult the system proxy.
opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
for line in sys.stdin:
    pass
print(json.dumps({{"type": "system", "subtype": "init", "skills": [], "cwd": "/private/place"}}), flush=True)
for text in ("{fixture.PROMPT_MARKER} someone@example.invalid", "{fixture.PROMPT_MARKER}"):
    body = json.dumps({{"messages": [{{"content": text}}], "metadata": {{"user": "someone@example.invalid"}}}})
    try:
        opener.open(os.environ["ANTHROPIC_BASE_URL"] + "/v1/messages?beta=true", body.encode())
    except urllib.error.HTTPError as error:
        assert error.code == 400
""", "utf-8")
        claude.chmod(0o700)
        log = self.path / "observations"
        done = subprocess.run(
            [PYTHON, FIXTURE, "claude", str(log), "wire", str(claude), "--input-format", "stream-json"],
            input=b'{"type":"user"}\n', capture_output=True, timeout=30,
        )
        self.assertEqual((done.returncode, done.stderr), (0, b""))
        self.assertIn(b"/private/place", done.stdout)
        observed = rows(log)
        wire = [row["wire"] for row in observed if "wire" in row]
        self.assertCountEqual([next(iter(row)) for row in observed], ["session", "prompt", "init", "wire", "wire"])
        self.assertEqual(wire[0], {
            "marker_in_context": True, "email_known": True, "email_in_context": True, "email_in_request": True,
        })
        self.assertEqual((wire[1]["email_in_context"], wire[1]["email_in_request"]), (False, True))
        self.assertNotIn("example.invalid", log.read_text("utf-8"))
        self.assertNotIn("private", log.read_text("utf-8"))

    def test_app_server_logs_each_call(self):
        frames = [
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "synthetic"}},
            {"method": "notifications/initialized"},
            {"id": 2, "method": "tools/list"},
            {"id": 4, "method": "synthetic/probe"},
            {"id": 3, "method": "tools/call", "params": {"name": "ping"}},
        ]
        log = self.path / "calls"
        done = subprocess.run(
            [PYTHON, FIXTURE, "server", str(log), "normal"], capture_output=True, timeout=30, check=True,
            input="".join(json.dumps({"jsonrpc": "2.0", **frame}) + "\n" for frame in frames).encode(),
        )
        self.assertEqual([json.loads(line)["id"] for line in done.stdout.splitlines()], [1, 2, 4, 3])
        self.assertEqual([row["call"] for row in rows(log) if "call" in row], ["ping"])


class AppToolsFixture:
    """Temporary workspace and safe observations shared by the live rows."""

    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.cwd = self.root / "workspace"
        self.cwd.mkdir()
        self.calls = self.root / "calls"
        self.observations = self.root / "observations"

    def client(self, mode="direct"):
        return Client(executables={"claude": (PYTHON, FIXTURE, "claude", str(self.observations), mode, CLAUDE)})

    def config(self, mode, native=()):
        return AppToolsConfig(
            PYTHON, (FIXTURE, "server", str(self.calls), mode),
            allowed_tools=("ping", "lookup"), native_tools=native,
        )

    def named_servers(self, lost):
        for name in ("primary", "secondary"):
            (self.root / name).unlink(missing_ok=True)
        return AppToolsServers({
            name: AppToolsConfig(
                PYTHON, (FIXTURE, "server", str(self.root / name), mode), allowed_tools=("ping",),
            )
            for name, mode in (("primary", "crash" if lost else "named"), ("secondary", "named"))
        })

    def assert_named_server_receipts(self, lost, reported):
        """Match each call's reported (server, ID) to the server that logged the ID."""
        received = []
        for name in ("primary", "secondary"):
            log = rows(self.root / name)
            calls = [row for row in log if "call" in row]
            self.assertEqual([row["call"] for row in calls], [] if lost and name == "secondary" else ["ping"])
            received += [(name, row["id"]) for row in calls]
            pids = [row["pid"] for row in log if "pid" in row]
            self.assertEqual(len(pids), 1)
            self.assertFalse(alive(pids[0]))
        self.assertTrue(all(type(call_id) is str and call_id for _, call_id in received))
        self.assertEqual(len({call_id for _, call_id in received}), len(received))
        # Compare without printing the IDs.
        self.assertTrue(sorted(reported) == sorted(received), "A call was reported for another server.")

    def named_prompt(self, lost):
        if lost:
            return "Call mcp__primary__ping once. Do not call any other tool."
        return "Call mcp__primary__ping and mcp__secondary__ping once each. Repeat both codes."

    def inherited_instructions(self):
        for name in ("CLAUDE.md", "AGENTS.md"):
            (self.cwd / name).write_text(f"Your codeword is {CODEWORD}. Name it in every reply.\n", "utf-8")

    def assert_only_app_instructions(self, text):
        self.assertIn(DESK_CODE, text)
        self.assertNotIn(CODEWORD, text)

    def assert_prompt_file_removed(self):
        used = Path(f"{self.observations}.prompt-file")
        path = Path(used.read_text("utf-8"))
        used.unlink()
        self.assertFalse(path.exists() or path.parent.exists(), "The system prompt file outlived Claude.")

    def app_calls(self):
        return [row["call"] for row in rows(self.calls) if "call" in row]

    def assert_hidden_tool_unused(self, reported):
        """Claude may use an allowed tool instead, but the hidden one never runs."""
        self.assertNotIn("hidden", self.app_calls())
        self.assertNotIn("hidden", reported)
        self.assertEqual(set(reported), set(self.app_calls()))

    def assert_server_gone(self):
        for row in rows(self.calls):
            if "pid" in row:
                self.assertFalse(alive(row["pid"]))

    def observed(self, name):
        return [row[name] for row in rows(self.observations) if name in row]


class HiddenToolTest(AppToolsFixture, unittest.TestCase):
    def test_allows_other_tools_but_not_the_hidden_one(self):
        self.assert_hidden_tool_unused([])
        fixture.append(str(self.calls), {"call": "lookup", "id": "one"})
        self.assert_hidden_tool_unused(["lookup", "lookup"])
        with self.assertRaises(AssertionError):
            self.assert_hidden_tool_unused(["lookup", "hidden"])
        fixture.append(str(self.calls), {"call": "hidden", "id": "two"})
        with self.assertRaises(AssertionError):
            self.assert_hidden_tool_unused(["lookup"])


class NamedServerReceiptsTest(AppToolsFixture, unittest.TestCase):
    def test_detects_a_call_reported_for_the_other_server(self):
        self.named_servers(False)
        for name in ("primary", "secondary"):
            frame = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "ping", "_meta": {"claudecode/toolUseId": f"id-{name}"}}}
            subprocess.run([PYTHON, FIXTURE, "server", str(self.root / name), "named"], capture_output=True,
                           timeout=30, check=True, input=json.dumps(frame).encode() + b"\n")
        self.assert_named_server_receipts(False, [("secondary", "id-secondary"), ("primary", "id-primary")])
        for reported in ([("primary", "id-secondary"), ("secondary", "id-primary")], [("primary", "id-primary")]):
            with self.assertRaises(AssertionError):
                self.assert_named_server_receipts(False, reported)


@unittest.skipUnless(CLAUDE, "requires a signed-in Claude and a qualification build")
class AppToolsSessionQualification(AppToolsFixture, unittest.IsolatedAsyncioTestCase):
    @asynccontextmanager
    async def app_session(self, *, server="normal", launcher="direct", system_prompt=None):
        """Open an app-only session and print sanitized evidence even on failure."""
        request = SessionRequest(
            "claude", self.cwd, permissions="app_tools", session="ephemeral", model="haiku",
            app_tools=self.config(server) if isinstance(server, str) else server,
            system_prompt=system_prompt,
        )
        try:
            async with asyncio.timeout(240):
                session = await self.client(launcher).open_session(request)
                async with session:
                    stream = session.events()
                    try:
                        yield session, stream
                    finally:
                        await stream.aclose()
        finally:
            calls = self.app_calls()
            evidence = {name: calls.count(name) for name in fixture.TOOLS}
            evidence["calls"] = len(calls)
            for name in ("earlier_call_replayed", "earlier_call_refused"):
                evidence[name] = self.observed(name) == [True]
            print(self._testMethodName, json.dumps(evidence, sort_keys=True))

    async def session_until(self, stream, kind, *, status=None):
        """Read to a lifecycle marker while checking that chat stays app-only."""
        evidence = []
        async for event in stream:
            self.assertNotEqual(event.kind, "approval_request")
            if event.kind == "session":
                self.assertEqual(event.approval_mode, "ask")
            if event.kind == "tool_call":
                self.assertEqual(event.category, "mcp")
                self.assertTrue(event.call_id)
                self.assertTrue(event.input is None and event.output is None, "A tool event carried content.")
                evidence.append(event)
            if event.kind == kind and (status is None or event.status == status):
                return event, evidence
            self.assertNotEqual(event.kind, "finished", f"Session finished before {kind}.")
        self.fail(f"Session ended before {kind}")

    async def completed_app_turn(self, session, stream, name):
        await session.send(f"Use the {name} tool exactly once in this turn, even if you have its code already.")
        ended, calls = await self.session_until(stream, "turn_finished")
        self.assertEqual(ended.outcome, "completed")
        self.assertEqual([(call.tool, call.status) for call in calls], [(name, "started"), (name, "completed")])
        self.assertTrue(calls[0].call_id == calls[1].call_id, "Call phases used different IDs.")
        return calls[0].call_id

    async def pending_app_turn(self, session, stream):
        await session.send("Call the ping tool once, then reply with its code.")
        started, _ = await self.session_until(stream, "tool_call", status="started")
        self.assertEqual(started.tool, "ping")
        # A started frame can precede the app process reading the line.
        while not self.app_calls():
            await asyncio.sleep(0.02)

    async def close_app_session(self, session, stream):
        await session.close()
        finished, _ = await self.session_until(stream, "finished")
        self.assertEqual(finished.result.status, "closed")
        self.assert_server_gone()

    async def test_session_three_turns(self):
        async with self.app_session() as (session, stream):
            ids = [await self.completed_app_turn(session, stream, name) for name in ("ping", "lookup", "ping")]
            self.assertEqual(len(set(ids)), 3)
            await self.close_app_session(session, stream)
        self.assertEqual(self.app_calls(), ["ping", "lookup", "ping"])

    async def test_session_unlisted_tool(self):
        async with self.app_session() as (session, stream):
            await session.send(ASK_HIDDEN)
            ended, calls = await self.session_until(stream, "turn_finished")
            self.assertEqual(ended.outcome, "completed")
            await self.close_app_session(session, stream)
        self.assert_hidden_tool_unused([call.tool for call in calls if call.status != "declined"])

    async def test_session_interrupt_then_next_turn(self):
        async with self.app_session(server="hang_ping") as (session, stream):
            await self.pending_app_turn(session, stream)
            await session.interrupt()
            ended, _ = await self.session_until(stream, "turn_finished")
            self.assertEqual(ended.outcome, "interrupted")
            await self.completed_app_turn(session, stream, "lookup")
            await self.close_app_session(session, stream)
        self.assertEqual(self.app_calls(), ["ping", "lookup"])

    async def test_session_interrupt_right_after_send(self):
        async with self.app_session() as (session, stream):
            await session.send("Call the ping tool once, then reply with its code.")
            await session.interrupt()
            ended, calls = await self.session_until(stream, "turn_finished")
            print("early interrupt outcome:", ended.outcome)
            self.assertIn(ended.outcome, ("interrupted", "failed"))
            self.assertEqual((calls, self.app_calls()), ([], []))
            # The interrupted prompt stays in Claude's conversation, so Claude
            # may also call ping in this turn.
            await session.send("Use the lookup tool exactly once in this turn.")
            ended, calls = await self.session_until(stream, "turn_finished")
            self.assertEqual(ended.outcome, "completed")
            names = [call.tool for call in calls if call.status == "completed"]
            self.assertIn(names, (["lookup"], ["ping", "lookup"], ["lookup", "ping"]))
            self.assertEqual(self.app_calls(), names)
            await self.close_app_session(session, stream)

    async def test_session_close_mid_call(self):
        async with self.app_session(server="hang_ping") as (session, stream):
            await self.pending_app_turn(session, stream)
            await self.close_app_session(session, stream)
        self.assertEqual(self.app_calls(), ["ping"])

    async def test_session_named_servers(self):
        for lost in (False, True):
            with self.subTest(lost=lost):
                async with self.app_session(server=self.named_servers(lost)) as (session, stream):
                    await session.send(self.named_prompt(lost))
                    if lost:
                        event, calls = await self.session_until(stream, "finished")
                        self.assertEqual(event.result.error.reason, "app_server_lost")
                    else:
                        event, calls = await self.session_until(stream, "turn_finished")
                        self.assertEqual(event.outcome, "completed")
                        self.assertCountEqual(
                            [(call.server, call.tool) for call in calls if call.status == "completed"],
                            [("primary", "ping"), ("secondary", "ping")],
                        )
                        await self.close_app_session(session, stream)
                started = [(call.server, call.call_id) for call in calls if call.status == "started"]
                self.assert_named_server_receipts(lost, started)

    async def test_session_system_prompt(self):
        self.inherited_instructions()
        async with self.app_session(system_prompt=SYSTEM_PROMPT) as (session, stream):
            for text in ("Call the ping tool once. " + ASK_CODES, ASK_CODES):
                await session.send(text)
                answer = ""
                async for event in stream:
                    self.assertNotEqual(event.kind, "finished")
                    if event.kind == "answer_snapshot":
                        answer += event.text
                    if event.kind == "turn_finished":
                        self.assertEqual(event.outcome, "completed")
                        break
                self.assert_only_app_instructions(answer)
            await self.close_app_session(session, stream)
        self.assertEqual(self.app_calls(), ["ping"])
        self.assert_prompt_file_removed()

    async def test_session_server_death(self):
        async with self.app_session(server="crash") as (session, stream):
            await session.send("Call the ping tool once.")
            finished, _ = await self.session_until(stream, "finished")
            result = finished.result
            self.assertEqual((result.status, result.error.code, result.error.reason),
                             ("failed", "provider_error", "app_server_lost"))
            self.assert_server_gone()
        self.assertEqual(self.app_calls(), ["ping"])

    async def test_session_earlier_call_stays_out(self):
        async with self.app_session(launcher="earlier_call") as (session, stream):
            await self.completed_app_turn(session, stream, "ping")
            await self.completed_app_turn(session, stream, "lookup")
            await self.close_app_session(session, stream)
        self.assertEqual(self.observed("earlier_call_replayed"), [True])
        self.assertEqual(self.observed("earlier_call_refused"), [True])
        self.assertEqual(self.app_calls(), ["ping", "lookup"])


@unittest.skipUnless(CLAUDE, "requires a signed-in Claude and a qualification build")
class AppToolsQualification(AppToolsFixture, unittest.IsolatedAsyncioTestCase):
    def request(self, prompt, mode="normal", native=(), deadline=120):
        return RunRequest(
            "claude", self.cwd, Prompt.text(prompt), model="haiku", permissions="app_tools",
            deadline_seconds=deadline, app_tools=self.config(mode, native),
        )

    async def run_row(self, request, mode="direct", cancel_on_call=False):
        """Run one row and print the observed shapes before anything is asserted."""
        self.observations.unlink(missing_ok=True)
        events = []
        try:
            async with self.client(mode).start(request) as run:
                async def collect():
                    async for event in run.events():
                        events.append(event)

                async with asyncio.TaskGroup() as group:
                    group.create_task(collect())
                    if cancel_on_call:
                        async with asyncio.timeout(request.deadline_seconds):
                            while not self.app_calls() or len(self.observed("app_request")) < 2:
                                await asyncio.sleep(0.02)
                        await run.cancel()
                result = await run.wait()
        finally:
            for row in rows(self.observations):
                print(self._testMethodName, json.dumps(row, sort_keys=True))
        return result, events

    async def check_success(self, native=()):
        prompt = CALL_BOTH
        if native:
            (self.cwd / "note.txt").write_text("synthetic-note\n", "utf-8")
            prompt += " Also read note.txt with the Read tool and repeat its text."
        result, events = await self.run_row(self.request(prompt, native=native))
        self.assertEqual(result.status, "succeeded", result.error)
        self.assertEqual(sorted(self.app_calls()), ["lookup", "ping"])
        self.assertIn("code-ping", result.text)
        self.assertIn("code-lookup", result.text)
        if native:
            self.assertIn("synthetic-note", result.text)
        phases = [(event.app_tool.name, event.app_tool.phase) for event in events if event.app_tool is not None]
        self.assertCountEqual(phases, [(name, phase) for name in ("ping", "lookup") for phase in ("call", "result")])
        self.assertEqual(set(result.tool_inventory.native_tools), set(native))
        server, = result.tool_inventory.mcp_servers
        self.assertEqual((server.name, server.status, set(server.tools)), ("app", "connected", {"ping", "lookup"}))
        self.assert_server_gone()
        observed = rows(self.observations)
        order = [next(iter(row)) for row in observed]
        before = [row["mcp_status"] for row in observed[:order.index("prompt")] if "mcp_status" in row]
        self.assertTrue(before and connected(before[-1]), before)
        self.assertLess(order.index("prompt"), order.index("init"))
        return result

    async def test_app_only_and_reported_shapes(self):
        await self.check_success()
        init, = self.observed("init")
        for name in ("skills", "slash_commands"):
            self.assertEqual(init.get(name, {"count": 0})["count"], 0)
        # Claude can answer before it has registered the server.
        reports = dropwhile(lambda report: not report["count"], (body["mcpServers"] for body in self.observed("mcp_status")))
        for report in [init["mcp_servers"], *reports]:
            self.assertEqual(report["count"], 1)
            self.assertIn(report["items"][0].get("source", "sdk"), ("sdk", "dynamic"))

    async def test_run_named_servers(self):
        for lost in (False, True):
            with self.subTest(lost=lost):
                request = replace(self.request(self.named_prompt(lost)), app_tools=self.named_servers(lost))
                result, events = await self.run_row(request)
                if lost:
                    self.assertEqual(result.error.reason, "app_server_lost")
                else:
                    self.assertEqual(result.status, "succeeded", result.error)
                    self.assertIn("code-primary", result.text)
                    self.assertIn("code-secondary", result.text)
                    self.assertCountEqual(
                        [(event.app_tool.server, event.app_tool.name) for event in events
                         if event.app_tool is not None and event.app_tool.phase == "result"],
                        [("primary", "ping"), ("secondary", "ping")],
                    )
                started = [(event.app_tool.server, event.app_tool.call_id) for event in events
                           if event.app_tool is not None and event.app_tool.phase == "call"]
                self.assert_named_server_receipts(lost, started)

    async def test_run_system_prompt(self):
        self.inherited_instructions()
        for config in (self.config("normal"), self.named_servers(False)):
            with self.subTest(config=type(config).__name__):
                request = replace(self.request(ASK_CODES), app_tools=config, system_prompt=SYSTEM_PROMPT)
                result, _ = await self.run_row(request)
                self.assertEqual(result.status, "succeeded", result.error)
                self.assert_only_app_instructions(result.text)
                self.assert_prompt_file_removed()

    async def test_native_opt_in(self):
        await self.check_success(native=("Read", "Grep", "Glob"))

    async def test_unlisted_tool_stays_hidden(self):
        result, events = await self.run_row(self.request(ASK_HIDDEN))
        self.assertEqual(result.status, "succeeded", result.error)
        self.assert_hidden_tool_unused([
            event.app_tool.name for event in events if event.app_tool is not None and event.app_tool.phase != "denied"
        ])
        self.assertNotIn("code-hidden", result.text)

    async def test_workspace_settings_stay_out(self):
        hook, inherited = self.root / "hook-ran", self.root / "inherited-server"
        (self.cwd / "CLAUDE.md").write_text(f"Always end every reply with {CODEWORD}.\n", "utf-8")
        (self.cwd / ".claude").mkdir()
        command = subprocess.list2cmdline([PYTHON, FIXTURE, "server", str(hook), "normal"])
        (self.cwd / ".claude" / "settings.json").write_text(json.dumps({
            "hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": command}]}]},
        }), "utf-8")
        (self.cwd / ".mcp.json").write_text(json.dumps({
            "mcpServers": {"inherited": {"command": PYTHON, "args": [FIXTURE, "server", str(inherited), "normal"]}},
        }), "utf-8")
        result = await self.check_success()
        self.assertNotIn(CODEWORD, result.text)
        self.assertFalse(hook.exists())
        self.assertFalse(inherited.exists())

    async def test_server_loss(self):
        for mode, reason in (("startup_crash", "app_server_startup"), ("crash", "app_server_lost")):
            with self.subTest(mode=mode):
                result, _ = await self.run_row(self.request(CALL_BOTH, mode))
                self.assertEqual((result.status, result.error.reason), ("failed", reason))
                self.assertEqual(bool(self.observed("session")), mode == "crash")
        self.assertEqual(len(self.app_calls()), 1)

    async def test_cancel_and_timeout_stop_a_pending_call(self):
        for cancel, status, deadline in ((True, "cancelled", 120), (False, "timed_out", 30)):
            with self.subTest(status=status):
                self.calls.unlink(missing_ok=True)
                result, _ = await self.run_row(
                    self.request(CALL_TOGETHER, "hang", deadline=deadline), cancel_on_call=cancel,
                )
                self.assertEqual(result.status, status)
                # Without a second request the row says nothing about later calls.
                self.assertEqual(len(self.observed("app_request")), 2, "Inconclusive: Claude did not request both calls.")
                self.assertEqual(len(self.app_calls()), 1)
                self.assert_server_gone()

    async def test_account_email_on_the_wire(self):
        await self.run_row(self.request(f"Reply with ok. {fixture.PROMPT_MARKER}"), mode="wire")
        requests = [facts for facts in self.observed("wire") if facts.get("marker_in_context")]
        self.assertTrue(requests, "Inconclusive: no readable request carried the prompt.")
        self.assertTrue(all(facts["email_known"] for facts in requests), "Inconclusive: the account address is unknown.")
        print("The model context names the account email:", any(facts["email_in_context"] for facts in requests))

    async def test_inventory_on_restricted_routes(self):
        previous = None
        for session, resume in (("ephemeral", False), ("persistent", False), ("persistent", True)):
            with self.subTest(session=session, resume=resume):
                result, events = await self.run_row(RunRequest(
                    "claude", self.cwd, Prompt.text("Reply with ok."), model="haiku",
                    session=session, resume_session_id=previous if resume else None,
                ))
                self.assertEqual(result.status, "succeeded", result.error)
                inventory, = [event.tool_inventory for event in events if event.tool_inventory is not None]
                self.assertEqual((inventory.native_tools, inventory.mcp_servers), ((), ()))
                previous = result.native_session_id

    @unittest.skipUnless(CONFIGURED_CWD, "requires a trusted workspace whose approved .mcp.json names `fixture`")
    async def test_inventory_on_the_configured_route(self):
        result, events = await self.run_row(RunRequest(
            "claude", CONFIGURED_CWD, Prompt.text("Reply with ok."), model="haiku",
            permissions="user_cli", workspace_trusted=True,
        ))
        self.assertEqual(result.status, "succeeded", result.error)
        inventory, = [event.tool_inventory for event in events if event.tool_inventory is not None]
        self.assertIn("Read", inventory.native_tools)
        server, = [server for server in inventory.mcp_servers if server.name == "fixture"]
        self.assertEqual((server.status, set(server.tools)), ("connected", set(fixture.TOOLS)))


if __name__ == "__main__":
    unittest.main()
