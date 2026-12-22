"""Opt-in interactive usage checks. The CLI witness writes only counts and outcomes."""

import asyncio
from dataclasses import asdict, replace
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
import unittest

COUNTERS = {
    "input_tokens": ("inputTokens", "input_tokens"),
    "cached_input_tokens": ("cachedInputTokens", "cache_read_input_tokens"),
    "cache_write_input_tokens": ("cacheWriteInputTokens", "cache_creation_input_tokens"),
    "output_tokens": ("outputTokens", "output_tokens"),
    "reasoning_tokens": ("reasoningOutputTokens", None),
}
OPT_IN = os.environ.get("AGENT_SUBPROCESS_LIVE_TURN_USAGE")


def count(value):
    """Keep arbitrary strings and objects out of the audit."""
    return value if type(value) is int and 0 <= value < 2 ** 64 else None


def record_native(provider, path, executable, *args):
    """Relay stdio. Keep native IDs in memory while mapping them to numeric indices."""
    if "--help" in args or "--version" in args or not ("app-server" in args or "--input-format" in args):
        return subprocess.call([executable, *args])
    with subprocess.Popen([executable, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        def forward():
            with child.stdin:
                try:
                    while chunk := os.read(sys.stdin.fileno(), 65536):
                        child.stdin.write(chunk)
                        child.stdin.flush()
                except BrokenPipeError:
                    pass

        Thread(target=forward, daemon=True).start()
        ids = {}
        with open(path, "a", encoding="utf-8") as audit:
            for line in child.stdout:
                try:
                    frame = json.loads(line)
                    params = frame.get("params", {})
                    row = None
                    if provider == "codex" and frame.get("method") == "thread/tokenUsage/updated":
                        turn = params["turnId"]
                        counts = params["tokenUsage"]["total"]
                        row = {"turn": ids.setdefault(turn, len(ids)), "counts": {
                            name: count(counts.get(keys[0])) for name, keys in COUNTERS.items()}}
                    elif provider == "codex" and frame.get("method") == "turn/completed":
                        turn = params["turn"]["id"]
                        row = {"turn": ids.setdefault(turn, len(ids)), "completed": True}
                    elif (provider == "claude" and frame.get("type") == "result"
                          and not any(frame.get(key) for key in ("parent_tool_use_id", "agent_id", "isReplay"))):
                        counts = frame.get("usage") or {}
                        row = {"counts": {name: count(counts.get(keys[1])) for name, keys in COUNTERS.items()},
                               "turns": count(frame.get("num_turns"))}
                    if row is not None:
                        audit.write(json.dumps(row) + "\n")
                        audit.flush()
                except (ValueError, KeyError, TypeError):
                    pass
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
        return child.wait()


if __name__ == "__main__" and sys.argv[1:2] == ["--witness"]:
    sys.exit(record_native(*sys.argv[2:]))


from agent_subprocess import AppToolsConfig, ApprovalRequest, Client, SessionRequest, TurnFinished  # noqa: E402


@unittest.skipUnless(OPT_IN, "requires opt-in and pre-trusted scratch workspace")
class TurnUsageQualification(unittest.IsolatedAsyncioTestCase):
    async def test_codex(self):
        await self.qualify("codex")

    async def test_claude(self):
        await self.qualify("claude")

    async def test_claude_app_only(self):
        executable = os.environ.get("AGENT_SUBPROCESS_LIVE_SESSION_CLAUDE")
        if not executable:
            self.skipTest("requires a live Claude and an app-session qualification build")
        with TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            trace = root / "counts"
            fixture = str(Path(__file__).with_name("_live_app_tools_fixture.py").resolve())
            config = AppToolsConfig(sys.executable, (fixture, "server", str(root / "calls"), "normal"),
                                    allowed_tools=("ping",))
            launch = (sys.executable, str(Path(__file__).resolve()), "--witness", "claude", str(trace), executable)
            request = SessionRequest("claude", root, permissions="app_tools", session="ephemeral",
                                     model="haiku", app_tools=config)
            try:
                async with asyncio.timeout(240):
                    async with await Client(executables={"claude": launch}).open_session(request) as session:
                        events = session.events()
                        first = await self.turn(session, events, "Call ping once.", require_tool=True)
                        second = await self.turn(session, events, "Call ping again.", require_tool=True)
                        self.compare("claude", trace, [first, second])
            except Exception:
                raise AssertionError("app_turn_usage_verified=false") from None
        print(json.dumps({"outcomes": [first.outcome, second.outcome],
                          "counts": [asdict(first.usage_summary), asdict(second.usage_summary)], "matched": True}))

    async def qualify(self, provider):
        executable = os.environ.get(f"AGENT_SUBPROCESS_LIVE_SESSION_{provider.upper()}")
        cwd = os.environ.get("AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE")
        if not executable or not cwd:
            self.skipTest("requires CLI and workspace paths")
        model = {"model": "haiku"} if provider == "claude" else {"model": "gpt-6-luna", "effort": "low"}
        request = SessionRequest(provider, cwd, workspace_trusted=True, **model)
        shell_read = "Get-Location" if os.name == "nt" else "pwd"
        read = ("Read a small file in the scratch workspace using the Read tool."
                if provider == "claude" else f"Run {shell_read} once using the shell tool.")
        pause = ("Use Write to create usage-interrupt.txt containing TEST, then reply."
                 if provider == "claude" else
                 f"Run {shell_read} using sandbox_permissions=require_escalated and wait for approval.")
        with TemporaryDirectory() as directory:
            launch = (sys.executable, str(Path(__file__).resolve()), "--witness", provider)
            trace = Path(directory) / "counts"
            client = Client(executables={provider: (*launch, str(trace), executable)})
            try:
                async with asyncio.timeout(240):
                    async with await client.open_session(request) as session:
                        events = session.events()
                        first = await self.turn(session, events, read, require_tool=True)
                        second = await self.turn(session, events, read, require_tool=True)
                        interrupted = await self.turn(session, events, pause, interrupt=True)
                        following = await self.turn(session, events, "Reply READY without tools.")
                        self.compare(provider, trace, [first, second, interrupted, following])
                    closed, = [event.result async for event in events if event.kind == "finished"]
                    self.assertEqual(closed.status, "closed")
                    native_id = closed.native_session_id
                    self.assertTrue(bool(native_id))
                    trace.unlink()
                    async with await client.open_session(replace(request, resume_session_id=native_id)) as session:
                        resumed = await self.turn(session, session.events(), "Reply READY without tools.")
                        self.compare(provider, trace, [resumed], resumed=True)
            except Exception:
                raise AssertionError("turn_usage_verified=false") from None
        print(json.dumps({"outcomes": [event.outcome for event in (first, second, interrupted, following, resumed)],
                          "counts": [asdict(event.usage_summary) if event.usage_summary else None
                                     for event in (first, second, interrupted, following, resumed)],
                          "matched": True}))

    async def turn(self, session, events, text, *, require_tool=False, interrupt=False):
        self.assertEqual((await session.send(text)).outcome, "accepted")
        tools = 0
        async for event in events:
            if isinstance(event, ApprovalRequest):
                self.assertTrue(interrupt)
                self.assertEqual((await session.interrupt()).outcome, "accepted")
            elif event.kind == "tool_call" and event.status == "completed":
                tools += 1
            elif isinstance(event, TurnFinished):
                self.assertEqual(event.outcome, "interrupted" if interrupt else "completed")
                self.assertTrue(not require_tool or tools > 0)
                return event
        self.fail("terminal_seen=false")

    def compare(self, provider, path, events, *, resumed=False):
        rows = [json.loads(line) for line in path.read_text("utf-8").splitlines()]
        boundary = {key: 0 for key in COUNTERS}
        if provider == "claude":
            self.assertEqual(len(rows), len(events))
            for event, native in zip(events, rows):
                if event.outcome == "interrupted" and not any(native["counts"].values()):
                    self.assertIsNone(event.usage_summary)
                else:
                    actual = asdict(event.usage_summary)
                    self.assertEqual({key: actual[key] for key in COUNTERS}, native["counts"])
                    self.assertEqual(actual["turns"], native["turns"])
            return
        completed = [row["turn"] for row in rows if row.get("completed")]
        self.assertEqual(len(completed), len(events))
        samples = {row["turn"]: row["counts"] for row in rows if "counts" in row}
        if resumed:
            boundary, = [counts for turn, counts in samples.items() if turn not in completed]
        for event, native in zip(events, completed):
            total = samples[native]
            expected = {key: total[key] - boundary[key] if total[key] is not None and boundary[key] is not None else None
                        for key in COUNTERS}
            if event.outcome == "interrupted" and not any(expected.values()):
                self.assertIsNone(event.usage_summary)
            else:
                actual = asdict(event.usage_summary)
                self.assertEqual({key: actual[key] for key in COUNTERS}, expected)
                self.assertEqual(actual["turns"], 1 if event.outcome == "completed" else None)
            boundary = total

