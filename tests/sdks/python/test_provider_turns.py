"""Turns the CLI starts by itself after background work ended, with a fake CLI."""

import asyncio
from collections import deque
from contextlib import asynccontextmanager
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import needs_debug_core
from _scenarios import observations
from _session_cases import older_sdk_request
from agent_subprocess import AnswerSnapshot, ApprovalRequest, SessionFinished, TurnFinished, TurnStarted
from test_native_sessions import (
    CLAUDE_ID, CONTROL_TIMEOUT_HOOK, claude_approval, claude_control, claude_scenario, expected, late_stops, native,
)
from test_session_agents import started, task

# The uuid of the user message the fake read last.
MINE = {"$var": "prompt"}
RUN = "run-1"
# Short waits for a sign, so that a test need not sit out the real bounds.
WAITS = {CONTROL_TIMEOUT_HOOK: "claude-hold:300,claude-own-init:300"}
WRITE = {"file_path": "made.txt", "content": "Synthetic"}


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


class Kept:
    """The events of a session, with what a reader put back for the next one."""

    def __init__(self, events):
        self.events, self.back = events, deque()

    def __aiter__(self):
        return self

    async def __anext__(self):
        return self.back.popleft() if self.back else await anext(self.events)


class ProviderTurnCase(sessions.NativeSessionCase):
    """A chat whose first turn starts a background agent, and how to read its turns."""

    def script(self, *steps):
        return claude_scenario(
            self.workspace, "manual", user("First", "default"), native("claude.system_init"), *started(run_id=RUN),
            said("waits", user_message_uuid=MINE), ended("waits", 1, user_message_uuid=MINE), *steps,
        )

    @asynccontextmanager
    async def opened(self, script, **hooks):
        async with self.client("claude", script, **(WAITS | hooks)) as client:
            async with await self.open(client, "claude") as session:
                yield session

    async def turns(self, events, count=1, answer=None):
        """The next `count` turns as (start, answer texts, end), in the order they end."""
        started, texts, ended_turns = {}, {}, []
        async for event in events:
            if isinstance(event, TurnStarted):
                started[event.turn_id], texts[event.turn_id] = event, []
            elif isinstance(event, ApprovalRequest):
                texts[event.turn_id].append("card")
                if answer:
                    await self.accepted(answer(event))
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

    async def first_turn(self, session, events):
        """End the first turn. A turn of the CLI can start before that end is
        out, so what is not the first turn's stays for the next reader."""
        await self.accepted(session.send("First"))
        first, texts, later = None, [], []
        async for event in events:
            if first is None and isinstance(event, TurnStarted) and event.command_id is not None:
                first = event
            elif first is None or getattr(event, "turn_id", None) != first.turn_id:
                later.append(event)
            elif isinstance(event, AnswerSnapshot):
                texts.append(event.text)
            elif isinstance(event, TurnFinished):
                break
        events.back.extend(later)
        self.assertEqual(texts, ["waits"])
        return first

    def whose(self, finished):
        return [(start.command_id is None, texts, end.outcome) for start, texts, end in finished]

class ProviderTurnTest(ProviderTurnCase):
    @needs_debug_core
    async def test_an_extra_turn_never_closes_the_users_turn(self):
        async with self.opened(self.c5()) as session:
            events = Kept(session.events())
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

    @needs_debug_core
    async def test_frames_before_the_message_is_named_are_an_answer_of_their_own(self):
        script = self.script(
            user("Second"), native("claude.system_init"), said("early"),
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        late_stops(script)
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.accepted(session.send("Second"))
            done = await self.turns(events, 2)
            self.assertEqual(self.whose(done), [(True, ["early"], "completed"), (False, ["mine"], "completed")])
            self.assertIsNone(done[0][2].follows_turn_id)
            await self.close(session, events)

    @needs_debug_core
    async def test_an_approval_without_a_sign_is_shown_after_the_bound(self):
        allow = {"behavior": "allow", "updatedInput": WRITE}
        script = self.script(
            user("Second"), native("claude.system_init"), *claude_approval("ask", "Write", WRITE, **allow),
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        late_stops(script)
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.accepted(session.send("Second"))
            done = await self.turns(events, 2, lambda card: session.reply(card.request_id, "allow"))
            self.assertEqual(self.whose(done), [(True, ["card"], "completed"), (False, ["mine"], "completed")])
            await self.close(session, events)

    def messages(self):
        """The texts of the user messages the CLI has received."""
        return [record["received"]["message"]["content"] for record in observations(self.root, "claude")
                if record.get("received", {}).get("type") == "user"]

    async def unassigned(self, reason):
        script = self.script(
            user("Second"), native("claude.system_init"), said("whose"), ended("whose", 2),
            claude_control("interrupt", "unassigned-2"),
            native("claude.control_success", response={"request_id": "unassigned-2"}),
            ended("", 9, user_message_uuid=MINE),
            # The stop covers the sub-agents too: the next message waits for their end.
            {"wait_for_file": "sub-agent-ends"}, task("task_updated", patch={"status": "killed"}), user("Third"), native("claude.system_init"), said("third", user_message_uuid=MINE),
            ended("third", 3, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.accepted(session.send("Second"))
            done = await self.turns(events, 1 if reason is None else 2)
            _, texts, finished = done[-1]
            self.assertEqual((texts, finished.outcome, finished.error.reason), ([], "failed", reason))
            third = asyncio.ensure_future(session.send("Third"))
            # Long enough for a message that is not held to reach the CLI.
            await asyncio.sleep(0.5)
            self.assertNotIn("Third", self.messages())
            (self.root / "sub-agent-ends").touch()
            await self.accepted(third)
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome), (["third"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_a_result_without_any_sign_fails_the_turn_and_not_the_next_message(self):
        await self.unassigned("answer_unassigned")

    @needs_debug_core
    async def test_a_message_picked_up_in_a_cli_turn_gets_the_rest(self):
        script = self.script(
            *notified(), native("claude.system_init"), said("cli"), user("Second"),
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE, **origin()),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            first = await self.first_turn(session, events)
            started_by_cli = await self.until(events, TurnStarted, command_id=None)
            await self.accepted(session.send("Second"))
            texts = {}
            async for event in events:
                if isinstance(event, AnswerSnapshot):
                    texts.setdefault(event.turn_id, []).append(event.text)
                elif isinstance(event, TurnFinished) and event.turn_id != started_by_cli.turn_id:
                    self.assertEqual((texts[event.turn_id], event.outcome), (["mine"], "completed"))
                    break
            self.assertEqual(texts[started_by_cli.turn_id], ["cli"])
            self.assertNotEqual(first.turn_id, started_by_cli.turn_id)
            await self.close(session, events)

    @needs_debug_core
    async def test_a_cli_turn_without_a_message_takes_approvals_and_an_unknown_cause(self):
        allow = {"behavior": "allow", "updatedInput": WRITE}
        script = self.script(
            *notified(), native("claude.system_init"), *claude_approval("ask", "Write", WRITE, **allow),
            said("done"), ended("done", 2, **origin("unknown-run")),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            [(start, texts, finished)] = await self.turns(
                events, answer=lambda card: session.reply(card.request_id, "allow"))
            self.assertEqual((start.command_id, texts, finished.follows_turn_id), (None, ["card", "done"], None))
            await self.close(session, events)

    @needs_debug_core
    async def test_interrupt_stops_a_cli_turn_while_no_message_is_open(self):
        script = self.script(
            *notified(), native("claude.system_init"), said("busy"),
            claude_control("interrupt", "interrupt-1"),
            native("claude.control_success", response={"request_id": "interrupt-1"}),
            native("claude.result_interrupted", **origin()),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            first = await self.first_turn(session, events)
            await self.until(events, AnswerSnapshot, text="busy")
            await self.accepted(session.interrupt())
            finished = await self.until(events, TurnFinished, outcome="interrupted")
            self.assertEqual(finished.follows_turn_id, first.turn_id)
            await self.close(session, events)

    @needs_debug_core
    async def test_an_older_sdk_sees_no_cli_turn_and_keeps_its_own_answer(self):
        with older_sdk_request("provider_turns"):
            async with self.opened(self.c5()) as session:
                events = Kept(session.events())
                await self.first_turn(session, events)
                await self.accepted(session.send("Second"))
                [(_, texts, finished)] = await self.turns(events)
                self.assertEqual((texts, finished.outcome), (["second"], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_an_older_sdk_gets_the_unassigned_failure_without_its_reason(self):
        with older_sdk_request("provider_turns"):
            await self.unassigned(None)

    @needs_debug_core
    async def test_a_message_named_after_the_bound_continues_its_turn(self):
        go = self.root / "go"
        script = self.script(
            user("Second"), native("claude.system_init"), said("early"), {"wait_for_file": "go"},
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        late_stops(script)
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.accepted(session.send("Second"))
            await self.until(events, AnswerSnapshot, text="early")
            go.touch()
            texts = {}
            async for event in events:
                if isinstance(event, AnswerSnapshot):
                    texts.setdefault(event.turn_id, []).append(event.text)
                elif isinstance(event, TurnFinished) and event.turn_id in texts:
                    break
            self.assertEqual(list(texts.values()), [["mine"]])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_refused_command_beside_background_work_still_fails_its_turn(self):
        refusal = "/compact isn't available in this environment."
        script = self.script(
            user("/compact"), native("claude.system_init"), native("claude.command_refused"),
            ended(refusal, 2, num_turns=0, user_message_uuid=MINE),
        )
        late_stops(script)
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.accepted(session.send("/compact"))
            [(start, texts, finished)] = await self.turns(events)
            self.assertIsNotNone(start.command_id)
            self.assertEqual((texts, finished.outcome, finished.error.code), ([], "failed", "invalid_request"))
            await self.close(session, events)
