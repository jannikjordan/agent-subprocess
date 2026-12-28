"""What may still happen between a `/clear` and the attested new session."""

import asyncio
import os
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import needs_debug_core
from agent_subprocess import ApprovalRequest, SessionFinished, SessionState, ToolCall, TurnFinished
from _session_cases import legacy_event_stream
from agent_subprocess._session_queue import SessionQueue
from test_native_sessions import CLAUDE_ID, claude_interrupt, claude_response, expected, native
from test_provider_turns import MINE, ended, said, user
from test_session_agents import agent_call, claude_child_approval, task, wait_for_path
from test_session_clear import NEW_ID, THIRD_ID, ClearCase, clear, cleared_result, init, message, reset

# How long a gated core may take to show the gate.
BOUND = sessions.BOUND
INTERRUPTED = {"subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_streaming"}
# The stages between the reset and the attested new session: where the core is
# held, and whether the chat had claimed the session it leaves.
STAGES = {
    "awaiting init": (None, True),
    "claiming the old session": ("session-claim-file-open", False),
    "attesting": ("claude-store-attest", True),
    "claiming the new session": ("session-claim-file-open", True),
}
DEADLINES = {"claude-store-attest": "claude-attestation", "session-claim-file-open": "session-writer-claim",
             None: "claude-attestation"}


class ClearEndsTest(ClearCase):
    async def claimable(self, client, native_session_id):
        async with await self.open(client, "claude", resume_session_id=native_session_id) as other:
            reported = await self.until(other.events(), SessionState)
            self.assertEqual(reported.native_session_id, native_session_id)
            await self.accepted(other.close())

    def stage_script(self, stage, cause):
        gate, claimed = STAGES[stage]
        first = "First" if claimed else None
        number = 2 if claimed else 1
        steps = [user("/clear", CLAUDE_ID if claimed else "default"), reset()]
        if cause == "interrupt" and stage == "awaiting init":
            steps += [{"touch": "reached"}, *claude_interrupt(number)]
        if stage != "awaiting init" or cause == "interrupt":
            steps.append(init(NEW_ID))
        else:
            steps.append({"touch": "reached"})
        if cause == "interrupt":
            if stage != "awaiting init":
                steps += claude_interrupt(number)
            steps.append(ended("", number, user_message_uuid=MINE, session_id=NEW_ID, **INTERRUPTED))
        if cause == "eof":
            steps += [{"wait_for_file": "leave"}, {"exit": 0}]
        return self.script(*steps, first=first)

    async def close_while_attesting(self, script, *, attests):
        """Close while the attestation is gated; let it finish before the CLI is
        stopped only when `attests`. Returns the chat's final native ID."""
        directory = self.root / "gate"
        directory.mkdir()
        (directory / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"claude-store-attest:{directory}"}
        async with self.client("claude", script, **hooks) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.turn(session, events, "First")
                (directory / "resume").unlink()
                (directory / "exited").unlink(missing_ok=True)
                await self.accepted(session.send("/clear"))
                self.assertTrue(await wait_for_path(directory / "exited", BOUND))
                closing = asyncio.ensure_future(session.close())
                if attests:
                    await asyncio.sleep(0.3)
                    (directory / "resume").touch()
                result = (await self.until(events, SessionFinished)).result
                await closing
            (directory / "resume").touch()
            for native_session_id in (CLAUDE_ID, NEW_ID):
                await self.claimable(client, native_session_id)
        return result.native_session_id

    @needs_debug_core
    async def test_a_close_ends_with_the_new_id_once_it_is_attested_and_claimed(self):
        interrupted = ended("", 2, user_message_uuid=MINE, session_id=NEW_ID, **INTERRUPTED)
        script = self.script(user("/clear", CLAUDE_ID), reset(), init(NEW_ID), *claude_interrupt(2), interrupted)
        self.assertEqual(await self.close_while_attesting(script, attests=True), NEW_ID)

    @needs_debug_core
    async def test_a_close_before_the_attestation_ends_with_no_id(self):
        script = self.script(user("/clear", CLAUDE_ID), reset(), init(NEW_ID))
        self.assertIsNone(await self.close_while_attesting(script, attests=False))

    async def run_stage(self, stage, cause):
        gate, claimed = STAGES[stage]
        directory = self.root / "gate"
        directory.mkdir(exist_ok=True)
        (directory / "resume").touch()
        hooks = {} if gate is None else {sessions.HOOK_PREFIX + "EXIT_GATE": f"{gate}:{directory}"}
        if cause == "deadline":
            hooks[sessions.CONTROL_TIMEOUT_HOOK] = f"{DEADLINES[gate]}:3000"
        async with self.client("claude", self.stage_script(stage, cause), **hooks) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                if claimed:
                    await self.turn(session, events, "First")
                (directory / "resume").unlink()
                (directory / "exited").unlink(missing_ok=True)
                await self.accepted(session.send("/clear"))
                reached = directory / "exited" if gate else self.root / "reached"
                self.assertTrue(await wait_for_path(reached, BOUND), stage)
                await asyncio.sleep(0.2)
                pending = asyncio.ensure_future(self.stage_cause(session, cause))
                await asyncio.sleep(0.2)
                if cause == "deadline":
                    await asyncio.sleep(3.2)
                (directory / "resume").touch()
                await pending
                outcomes, result = [], None
                async for event in events:
                    if isinstance(event, TurnFinished):
                        outcomes.append(event.outcome)
                        if cause == "interrupt":
                            await self.accepted(session.close())
                    if isinstance(event, SessionFinished):
                        result = event.result
                if cause == "interrupt":
                    self.assertEqual((outcomes, result.native_session_id), (["interrupted"], NEW_ID))
                elif cause != "deadline" and gate is not None:
                    # The attestation can still finish once the gate opens.
                    self.assertIn(result.native_session_id, (None, NEW_ID))
                else:
                    self.assertIsNone(result.native_session_id)
            for native_session_id in (CLAUDE_ID, NEW_ID):
                await self.claimable(client, native_session_id)

    async def stage_cause(self, session, cause):
        if cause == "close":
            await session.close()
        elif cause == "interrupt":
            await session.interrupt()
        elif cause == "eof":
            (self.root / "leave").touch()

    @needs_debug_core
    async def test_the_session_that_is_left_is_claimed_at_the_reset(self):
        script = self.script(user("/clear", "default"), reset(), {"touch": "sent"}, first=None)
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                await self.accepted(session.send("/clear"))
                await self.written("sent")
                await asyncio.sleep(0.5)
                async with await self.open(client, "claude", resume_session_id=CLAUDE_ID) as other:
                    result = (await self.until(other.events(), SessionFinished)).result
                    self.assertEqual(result.error.code, "session_busy")
                await self.accepted(session.close())

    async def goes_on(self, **values):
        script = self.script(*clear(), *message("Next", NEW_ID, 2))
        # The first version that reopens nothing and keeps no session.
        script["version"] = "2.1.400 (Claude Code)"
        async with self.opened(script, **values) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(seen), seen[-1].outcome), ([NEW_ID], "completed"))
            seen = await self.turn(session, events, "Next")
            self.assertEqual((self.texts(seen), seen[-1].outcome), (["next"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_an_ephemeral_chat_goes_on_after_clear(self):
        await self.goes_on(session="ephemeral")

    @needs_debug_core
    async def test_a_core_without_event_credit_ends_an_old_card_at_the_reset(self):
        denied = expected(claude_response("held", {"behavior": "deny"}))
        with legacy_event_stream():
            async with self.old_agent([user("/clear"), reset(), denied, init(NEW_ID), cleared_result(NEW_ID)],
                                      background_card=True) as (_, session):
                events = session.events()
                first = await self.turn(session, events, "First")
                if not any(isinstance(event, ApprovalRequest) for event in first):
                    await self.until(events, ApprovalRequest)
                seen = await self.turn(session, events, "/clear")
                self.assertEqual((self.states(seen), seen[-1].outcome), ([NEW_ID], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_a_core_without_event_credit_goes_on_after_clear(self):
        with legacy_event_stream():
            await self.goes_on()

    @needs_debug_core
    async def test_records_of_the_new_session_before_its_init_still_count(self):
        start = task("task_started", task_type="local_agent", tool_use_id="toolu-2", session_id=NEW_ID)
        approval = claude_child_approval("fresh", behavior="allow", updatedInput={"command": "true"})
        approval[1] = expected(claude_response("fresh", {"behavior": "deny"}))
        script = self.script(*clear(before=[start]), user("Next", NEW_ID), init(NEW_ID), approval[0],
                             expected(claude_response("fresh", {"behavior": "deny"})),
                             said("next", user_message_uuid=MINE, session_id=NEW_ID),
                             ended("next", 3, user_message_uuid=MINE, session_id=NEW_ID))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            seen = await self.turn(session, events, "Next", answer="deny")
            self.assertEqual(len([event for event in seen if isinstance(event, ApprovalRequest)]), 1)
            await self.close(session, events)

    @needs_debug_core
    async def test_too_much_before_the_new_init_ends_the_chat(self):
        noise = native("claude.system_init", session_id=NEW_ID, subtype="hook_response")
        script = self.script(user("/clear", CLAUDE_ID), reset(), *[noise] * 300, init(NEW_ID))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.accepted(session.send("/clear"))
            result = (await self.until(events, SessionFinished)).result
            self.assertEqual((result.status, result.error.code, result.native_session_id),
                             ("failed", "protocol_error", None))
            self.assertIn("before the new session", result.error.message)

    @needs_debug_core
    async def test_activity_of_an_unproven_agent_is_ignored(self):
        child = agent_call("toolu-9", parent_tool_use_id="toolu-8", session_id=NEW_ID)
        ghost = [task("task_notification", task_id="ghost", status="completed", session_id=NEW_ID), child,
                 task("background_tasks_changed", session_id=NEW_ID, tasks=[{"task_id": "ghost"}])]
        script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), user("Next", NEW_ID),
                  init(NEW_ID), *ghost, said("next", user_message_uuid=MINE, session_id=NEW_ID),
                  ended("next", 3, user_message_uuid=MINE, session_id=NEW_ID)]
        async with self.old_agent(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            seen = await self.turn(session, events, "Next")
            self.assertEqual([event for event in seen if isinstance(event, ToolCall)], [])
            await self.close(session, events)

    @needs_debug_core
    async def test_two_identities_arrive_through_a_saturated_transport(self):
        """A reader that does not read until the end, on the queue of a core
        without event credit, so that the transport stops and waits."""
        script = self.script(*clear(), *message("Flood", NEW_ID, 2), *clear(NEW_ID, THIRD_ID, number=3))
        with legacy_event_stream(), patch.dict(SessionQueue.__init__.__kwdefaults__, {"frames": 4}):
            async with self.opened(script) as (_, session):
                events = session.events()
                await self.turn(session, events, "First")
                sending = asyncio.ensure_future(self.send_all(session, ("/clear", "Flood", "/clear")))
                await asyncio.sleep(2)
                closing = asyncio.ensure_future(self.after(sending, session.close))
                states, result = [], None
                async for event in events:
                    if isinstance(event, SessionState):
                        states.append(event.native_session_id)
                    if isinstance(event, SessionFinished):
                        result = event.result
                await asyncio.gather(closing, return_exceptions=True)
        if result.status == "closed":
            self.assertEqual(states, [NEW_ID, THIRD_ID])
        else:
            self.assertEqual(result.error.code, "consumer_stalled")

    async def send_all(self, session, texts):
        for text in texts:
            await session.send(text)
            await asyncio.sleep(0.3)

    async def after(self, sending, command):
        await asyncio.wait([sending], timeout=2)
        return await command()


def _ends(stage, cause):
    async def test(self):
        await self.run_stage(stage, cause)
    return needs_debug_core(test)


# The table: every cause at every stage.
for _stage in STAGES:
    for _cause in ("close", "interrupt", "deadline", "eof"):
        setattr(ClearEndsTest, f"test_{_cause}_while_{_stage.replace(' ', '_')}", _ends(_stage, _cause))
