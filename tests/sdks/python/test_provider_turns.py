"""Turns the CLI starts by itself after background work ended, with a fake CLI."""

from contextlib import asynccontextmanager
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import needs_debug_core
from agent_subprocess import AnswerSnapshot, SessionFinished, TurnFinished, TurnStarted
from agent_subprocess._transport import handshake as _handshake
from test_native_sessions import CLAUDE_ID, claude_scenario, expected, native
from test_session_agents import started, task

# The uuid of the user message the fake read last.
MINE = {"$var": "prompt"}
RUN = "run-1"


def user(text, session=CLAUDE_ID):
    return {**expected({"type": "user", "session_id": session, "message": {"role": "user", "content": text}}),
            "capture": {"prompt": "/uuid"}}


def said(text, **fields):
    return native("claude.assistant", message={
        "id": f"msg-{text}", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": text}],
    }, uuid=f"00000000-0000-4000-8000-{sum(map(ord, text)):012d}", **fields)


def ended(text, number, **fields):
    return native("claude.result", result=text, uuid=f"00000000-0000-4000-8000-0000000001{number:02d}", **fields)


def notified():
    return [task("task_updated", patch={"status": "completed"}), task("task_notification", status="completed")]


def origin(run=RUN):
    return {"origin": {"kind": "task-notification", "producer": "session-task", "runId": run}}


class ProviderTurnTest(sessions.NativeSessionCase):
    def script(self, *steps):
        return claude_scenario(
            self.workspace, "manual", user("First", "default"), native("claude.system_init"), *started(run_id=RUN),
            said("waits", user_message_uuid=MINE), ended("waits", 1, user_message_uuid=MINE), *steps,
        )

    @asynccontextmanager
    async def opened(self, script):
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                yield session

    async def turns(self, events, count=1):
        """The next `count` turns as (start, answer texts, end), in the order they end."""
        started, texts, ended_turns = {}, {}, []
        async for event in events:
            if isinstance(event, TurnStarted):
                started[event.turn_id], texts[event.turn_id] = event, []
            elif isinstance(event, AnswerSnapshot):
                texts[event.turn_id].append(event.text)
            elif isinstance(event, TurnFinished):
                ended_turns.append((started[event.turn_id], texts[event.turn_id], event))
            elif isinstance(event, SessionFinished):
                break
            if len(ended_turns) == count:
                return ended_turns
        self.fail(f"only {len(ended_turns)} of {count} turns ended")

    def c5(self, *tail):
        """Agent B ends as the user writes: the CLI answers B first (C5)."""
        return self.script(
            user("Second"), *notified(), native("claude.system_init"), said("heard"), ended("heard", 2, **origin()),
            native("claude.system_init"), said("second", user_message_uuid=MINE),
            ended("second", 3, user_message_uuid=MINE), *tail,
        )

    async def close(self, session, events):
        await self.accepted(session.close())
        await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_an_extra_turn_never_closes_the_users_turn(self):
        async with self.opened(self.c5()) as session:
            events = session.events()
            await self.accepted(session.send("First"))
            [(first, texts, _)] = await self.turns(events)
            self.assertEqual(texts, ["waits"])
            await self.accepted(session.send("Second"))
            extra, mine = await self.turns(events, 2)
            self.assertIsNone(extra[0].command_id)
            self.assertEqual((extra[1], extra[2].follows_turn_id), (["heard"], first.turn_id))
            self.assertIsNotNone(mine[0].command_id)
            self.assertEqual((mine[1], mine[2].outcome, mine[2].follows_turn_id), (["second"], "completed", None))
            await self.close(session, events)
