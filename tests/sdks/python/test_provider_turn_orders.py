"""Orders of frames that must not move an answer, a card or an ending to another turn."""

import asyncio
import unittest
from unittest.mock import patch

import test_provider_turns as turns
from _binaries import needs_debug_core
from agent_subprocess import AnswerSnapshot, ApprovalRequest, ApprovalResolved, SessionFinished, TurnFinished
from agent_subprocess._transport import handshake as _handshake
from test_chat_check import ChatFixture, _HELLO, _LINE, answer
from test_native_sessions import CONTROL_TIMEOUT_HOOK, claude_approval, claude_control, expected, native
from test_session_agents import BASH, claude_child_approval, task

WAITS = turns.WAITS
Kept = turns.Kept
MINE, origin, said, ended, user, notified = (
    turns.MINE, turns.origin, turns.said, turns.ended, turns.user, turns.notified)
# A hold that outlasts the test: whatever happens earlier did not wait for it.
HELD = {CONTROL_TIMEOUT_HOOK: "claude-hold:60000,claude-own-init:300"}
WRITE = turns.WRITE
INIT = native("claude.system_init")


def interrupted(request, *tail):
    return [claude_control("interrupt", request), *tail]


def acknowledged(request):
    return native("claude.control_success", response={"request_id": request})


def denied(request_id):
    return expected({"type": "control_response", "response": {
        "subtype": "success", "request_id": request_id, "response": {"behavior": "deny"}}})


class ProviderTurnOrderTest(turns.ProviderTurnCase):
    async def second(self, session):
        events = Kept(session.events())
        await self.first_turn(session, events)
        await self.accepted(session.send("Second"))
        return events

    def unplaced(self, *after_interrupt):
        return self.script(
            user("Second"), INIT, said("whose"), ended("whose", 2),
            *interrupted("unassigned-2", *after_interrupt),
        )

    async def failed_unassigned(self, events):
        done = await self.turns(events, 2)
        _, texts, finished = done[-1]
        self.assertEqual((texts, finished.outcome, finished.error.reason), ([], "failed", "answer_unassigned"))

    @needs_debug_core
    async def test_a_late_named_result_does_not_complete_an_unassigned_turn(self):
        script = self.unplaced(
            ended("late", 8, user_message_uuid=MINE), acknowledged("unassigned-2"),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            await self.failed_unassigned(events)
            await self.close(session, events)

    @needs_debug_core
    async def test_a_refused_interrupt_ends_the_session(self):
        script = self.unplaced({"send": {"type": "control_response", "response": {
            "subtype": "error", "request_id": "unassigned-2", "error": "Synthetic."}}})
        async with self.opened(script) as session:
            events = await self.second(session)
            finished = await self.until(events, SessionFinished)
            self.assertEqual((finished.result.status, finished.result.error.code), ("failed", "provider_error"))

    @needs_debug_core
    async def test_an_unnamed_result_alone_beside_background_work_is_not_the_answer(self):
        script = self.first_running(
            user("Second"), INIT, ended("background", 2), *interrupted(
                "unassigned-2", acknowledged("unassigned-2"), ended("", 9, user_message_uuid=MINE)),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome, finished.error.reason), ([], "failed", "answer_unassigned"))
            await self.close(session, events)

    def first_running(self, *steps):
        """The first turn leaves its agent running."""
        return self.script(*steps)

    @needs_debug_core
    async def test_replayed_and_child_results_move_nothing(self):
        script = self.script(
            user("Second"), *notified(), INIT, said("heard"),
            ended("replayed", 5, isReplay=True, **origin()), ended("child", 6, parent_tool_use_id="toolu-1"),
            ended("heard", 2, **origin()), INIT, said("second", user_message_uuid=MINE),
            ended("second", 3, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            done = await self.turns(events, 2)
            self.assertEqual(self.whose(done), [(True, ["heard"], "completed"), (False, ["second"], "completed")])
            await self.close(session, events)

    @needs_debug_core
    async def test_two_cli_turns_read_at_once_both_end(self):
        script = self.script(
            *notified(), INIT, said("one"), ended("one", 2, **origin()),
            INIT, said("two"), ended("two", 3, **origin()),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            done = await self.turns(events, 2)
            self.assertEqual(self.whose(done), [(True, ["one"], "completed"), (True, ["two"], "completed")])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_reused_request_id_withdraws_the_older_card_on_receipt(self):
        script = self.script(
            *claude_child_approval("same")[:1], user("Second"), INIT,
            *claude_approval("same", "Write", WRITE)[:1], {"wait_for_file": "never"},
        )
        async with self.opened(script, **HELD) as session:
            events = Kept(session.events())
            await self.accepted(session.send("First"))
            card = await self.until(events, ApprovalRequest)
            await self.accepted(session.send("Second"))
            resolved = await asyncio.wait_for(self.until(events, ApprovalResolved), 5)
            self.assertEqual(resolved.request_id, card.request_id)

    @needs_debug_core
    async def test_a_policy_request_behind_held_frames_is_decided_at_once(self):
        script = self.script(
            user("Second"), INIT, said("early"), {"send": claude_approval("ask", "Write", WRITE)[0]["send"]},
            denied("ask"), said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        script["version"] = "2.1.347 (Claude Code)"
        async with self.client("claude", script, **HELD) as client:
            async with await self.open(client, "claude", session="ephemeral", effort=None,
                                       approval_policy="auto_deny") as session:
                events = await self.second(session)
                done = await self.turns(events, 2)
                self.assertEqual(done[-1][1], ["card", "mine"])
                await self.close(session, events)

    @needs_debug_core
    async def test_a_refusal_before_the_message_is_named_does_not_fail_its_turn(self):
        script = self.script(
            user("Second"), INIT, native("claude.command_refused"),
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            done = await self.turns(events, 2)
            self.assertEqual((done[-1][1], done[-1][2].outcome), (["mine"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_a_withdrawn_held_request_is_never_shown(self):
        script = self.script(
            user("Second"), INIT, {"send": claude_approval("ask", "Write", WRITE)[0]["send"]},
            native("claude.control_cancel_request", request_id="ask"),
            said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE),
        )
        async with self.opened(script, **HELD) as session:
            events = await self.second(session)
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_interrupting_while_frames_are_held_refuses_the_request(self):
        script = self.script(
            user("Second"), INIT, {"send": claude_approval("ask", "Write", WRITE)[0]["send"]},
            {"touch": "held"}, denied("ask"), claude_control("interrupt", "interrupt-2"),
            acknowledged("interrupt-2"), native("claude.result_interrupted", user_message_uuid=MINE), *notified(),
        )
        async with self.opened(script, **HELD) as session:
            events = await self.second(session)
            await self.written("held")
            await self.accepted(session.interrupt())
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome), ([], "interrupted"))
            await self.close(session, events)

    @needs_debug_core
    async def test_a_held_request_is_shown_once_the_count_bound_is_passed(self):
        filler = [said(f"part {number}") for number in range(64)]
        script = self.script(
            user("Second"), INIT, {"send": claude_approval("ask", "Write", WRITE)[0]["send"]}, *filler,
            {"wait_for_file": "never"},
        )
        async with self.opened(script, **HELD) as session:
            events = await self.second(session)
            await self.until(events, turns.TurnStarted)
            start = await self.until(events, turns.TurnStarted, command_id=None)
            card = await asyncio.wait_for(self.until(events, ApprovalRequest), 5)
            self.assertEqual(card.turn_id, start.turn_id)

    @needs_debug_core
    async def test_the_turn_deadline_stops_both_open_turns(self):
        # The CLI's turn starts after the user's message, so whichever deadline
        # fires first, both turns are open and the order of the test cannot race it.
        script = self.script(
            user("Second"), *notified(), INIT, said("cli"),
            claude_control("interrupt", "interrupt-2"), acknowledged("interrupt-2"),
            native("claude.result_interrupted", **origin()),
            native("claude.result_interrupted", uuid="00000000-0000-4000-8000-000000000199",
                   user_message_uuid=MINE),
        )
        async with self.client("claude", script, **WAITS) as client:
            async with await self.open(client, "claude", turn_deadline_seconds=2) as session:
                events = Kept(session.events())
                await self.first_turn(session, events)
                await self.accepted(session.send("Second"))
                done = await self.turns_of(events, 2)
                self.assertEqual(done, ["interrupted", "interrupted"])
                await self.close(session, events)

    async def turns_of(self, events, count):
        outcomes = []
        async for event in events:
            if isinstance(event, TurnFinished):
                outcomes.append(event.outcome)
            if isinstance(event, SessionFinished) or len(outcomes) == count:
                return outcomes

    @needs_debug_core
    async def test_a_process_exit_ends_both_open_turns(self):
        script = self.script(*notified(), INIT, said("cli"), user("Second"))
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.until(events, AnswerSnapshot, text="cli")
            await self.accepted(session.send("Second"))
            ends = []
            async for event in events:
                if isinstance(event, TurnFinished):
                    ends.append(event.outcome)
                if isinstance(event, SessionFinished):
                    break
            self.assertEqual(ends, ["failed", "failed"])

    @needs_debug_core
    async def test_closing_settles_each_turn_with_its_own_result(self):
        # A second agent stays busy, so an unnamed result stays unclear.
        script = self.script(
            task("task_started", task_type="local_agent", task_id="task-9", run_id="run-9"),
            *notified(), INIT, said("cli"), user("Second"), {"touch": "both"},
            claude_control("interrupt", "interrupt-3"), acknowledged("interrupt-3"),
            ended("cli", 4, **origin()), ended("stale", 5),
        )
        async with self.opened(script) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            started = await self.until(events, turns.TurnStarted, command_id=None)
            await self.accepted(session.send("Second"))
            await self.written("both")
            await self.accepted(session.close())
            ends = {}
            async for event in events:
                if isinstance(event, TurnFinished):
                    ends[event.turn_id == started.turn_id] = event.outcome
                if isinstance(event, SessionFinished):
                    break
            self.assertEqual(ends.keys(), {True, False})
            self.assertNotEqual(ends[False], "completed")
            self.assertEqual(ends[True], "completed")

    @needs_debug_core
    async def test_an_older_sdk_can_interrupt_a_turn_it_does_not_see(self):
        script = self.script(
            *notified(), INIT, said("cli"), {"touch": "working"},
            claude_control("interrupt", "interrupt-1"), acknowledged("interrupt-1"),
            native("claude.result_interrupted", **origin()), {"touch": "stopped"},
        )
        with patch.object(_handshake, "PROVIDER_TURNS_FEATURE", "absent"):
            async with self.opened(script) as session:
                events = Kept(session.events())
                await self.first_turn(session, events)
                await self.written("working")
                await asyncio.sleep(0.2)
                await self.accepted(session.interrupt())
                await self.written("stopped")
                await self.close(session, events)

    async def refused(self, script, count, **options):
        """A question that names another message gets one refusal and no card."""
        async with self.client("claude", script, **HELD) as client:
            async with await self.open(client, "claude", **options) as session:
                events = await self.second(session)
                done = await self.turns(events, count)
                await self.close(session, events)
        self.assertNotIn("card", [text for _, texts, _ in done for text in texts])

    def other_ask(self):
        """A question that names a message which is not the open turn's, and its refusal."""
        sent = claude_approval("ask", "Write", WRITE)[0]["send"]
        return [{"send": {**sent, "user_message_uuid": "00000000-0000-4000-8000-00000000dead"}}, denied("ask")]

    def named(self):
        return [said("mine", user_message_uuid=MINE), ended("mine", 2, user_message_uuid=MINE)]

    @needs_debug_core
    async def test_a_question_of_another_message_is_refused_in_the_open_turn(self):
        first, end = self.named()
        await self.refused(self.script(user("Second"), INIT, first, *self.other_ask(), end), 1)

    @needs_debug_core
    async def test_a_question_of_another_message_is_refused_behind_held_frames(self):
        await self.refused(self.script(user("Second"), INIT, said("early"), *self.other_ask(), *self.named()), 2)

    @needs_debug_core
    async def test_a_question_of_another_message_is_refused_in_a_cli_turn(self):
        script = self.script(
            *notified(), INIT, said("cli"), user("Second"), *self.other_ask(), ended("cli", 3, **origin()),
            INIT, *self.named(),
        )
        async with self.opened(script, **HELD) as session:
            events = Kept(session.events())
            await self.first_turn(session, events)
            await self.until(events, turns.TurnStarted, command_id=None)
            await self.accepted(session.send("Second"))
            seen = []
            async for event in events:
                seen.append(event)
                if isinstance(event, TurnFinished) and len([e for e in seen if isinstance(e, TurnFinished)]) == 2:
                    break
            self.assertFalse([event for event in seen if isinstance(event, ApprovalRequest)])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_policy_does_not_decide_a_question_of_another_message(self):
        script = self.script(user("Second"), INIT, said("early"), *self.other_ask(), *self.named())
        script["version"] = "2.1.347 (Claude Code)"
        await self.refused(script, 2, session="ephemeral", effort=None, approval_policy="auto_deny")


class CheckedFrameTest(turns.ProviderTurnCase):
    """Nothing is decided, shown or granted before the frame is checked."""

    second = ProviderTurnOrderTest.second
    failed_unassigned = ProviderTurnOrderTest.failed_unassigned

    @needs_debug_core
    async def test_a_repeated_ambiguous_result_never_completes_the_users_turn(self):
        script = self.script(
            user("Second"), *notified(), INIT, ended("background", 2), ended("background", 2),
            ended("other", 3), INIT, said("mine", user_message_uuid=MINE),
            ended("mine", 4, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_text_of_a_child_named_only_by_its_agent_is_not_the_answer(self):
        script = self.script(
            user("Second"), INIT, said("child", agent_id="task-9"), ended("mine", 2, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            [(_, texts, finished)] = await self.turns(events)
            self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_a_second_unnamed_result_while_the_init_is_awaited_is_not_the_answer(self):
        script = self.script(
            user("Second"), *notified(), INIT, said("whose"), ended("whose", 2), ended("other", 3),
            *interrupted("unassigned-2", acknowledged("unassigned-2"), ended("", 9, user_message_uuid=MINE)),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            await self.failed_unassigned(events)
            await self.close(session, events)

    @needs_debug_core
    async def test_a_named_answer_only_in_the_result_is_shown_after_a_cli_turn(self):
        script = self.script(
            user("Second"), *notified(), INIT, said("heard"), ended("heard", 2, **origin()),
            INIT, ended("only here", 3, user_message_uuid=MINE),
        )
        async with self.opened(script) as session:
            events = await self.second(session)
            done = await self.turns(events, 2)
            self.assertEqual(done[-1][1], ["only here"])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_named_answer_only_in_the_result_is_shown_without_a_cli_turn(self):
        script = self.script(user("Second"), INIT, ended("only here", 2, user_message_uuid=MINE))
        async with self.opened(script) as session:
            events = await self.second(session)
            [(_, texts, _)] = await self.turns(events)
            self.assertEqual(texts, ["only here"])
            await self.close(session, events)

    def older_sdk(self):
        return patch.multiple(_handshake, AGENT_APPROVALS_FEATURE="absent", PROVIDER_TURNS_FEATURE="absent")

    @needs_debug_core
    async def test_an_older_sdk_gets_no_child_card_for_a_hidden_cli_turn(self):
        script = self.script(
            task("task_started", task_type="local_agent", task_id="task-9", run_id="run-9"),
            *notified(), INIT, said("cli"), user("Second"),
            claude_child_approval("child", agent="task-9")[0], denied("child"),
            ended("cli", 2, **origin()), INIT, said("mine", user_message_uuid=MINE),
            ended("mine", 3, user_message_uuid=MINE),
        )
        with self.older_sdk():
            async with self.opened(script) as session:
                events = await self.second(session)
                [(_, texts, finished)] = await self.turns(events)
                self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_an_older_sdk_gets_no_child_card_when_cli_frames_are_read_after_the_message(self):
        # The adapter can write the message before it reads what the CLI said on its own.
        script = self.script(
            task("task_started", task_type="local_agent", task_id="task-9", run_id="run-9"),
            user("Second"), *notified(), INIT, said("cli"),
            claude_child_approval("child", agent="task-9")[0], denied("child"),
            ended("cli", 2, **origin()), INIT, said("mine", user_message_uuid=MINE),
            ended("mine", 3, user_message_uuid=MINE),
        )
        with self.older_sdk():
            async with self.opened(script) as session:
                events = await self.second(session)
                [(_, texts, finished)] = await self.turns(events)
                self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_an_older_sdks_child_request_is_shown_once_the_message_is_named(self):
        ask, allow = claude_child_approval("child", agent="task-9", behavior="allow", updatedInput=BASH)
        script = self.script(
            task("task_started", task_type="local_agent", task_id="task-9", run_id="run-9"),
            *notified(), user("Second"), INIT, ask, said("mine", user_message_uuid=MINE), allow,
            ended("mine", 2, user_message_uuid=MINE),
        )
        with self.older_sdk():
            async with self.opened(script, **HELD) as session:
                events = await self.second(session)
                [(_, texts, finished)] = await self.turns(
                    events, answer=lambda card: session.reply(card.request_id, "allow"))
                # Both are of this turn; which reaches the app first is not fixed.
                self.assertEqual((sorted(texts), finished.outcome), (["card", "mine"], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_the_grant_of_a_held_request_ends_with_the_cli_turn(self):
        script = self.script(
            task("task_started", task_type="local_agent", task_id="task-9", run_id="run-9"),
            *notified(), user("Second"), INIT, claude_child_approval("child", agent="task-9")[0],
            said("heard"), ended("heard", 2, **origin()), denied("child"),
            INIT, said("mine", user_message_uuid=MINE), ended("mine", 3, user_message_uuid=MINE),
        )
        with self.older_sdk():
            async with self.opened(script, **HELD) as session:
                events = await self.second(session)
                [(_, texts, finished)] = await self.turns(events)
                self.assertEqual((texts, finished.outcome), (["mine"], "completed"))
                await self.close(session, events)

    @needs_debug_core
    async def test_a_child_request_with_a_held_id_leaves_only_its_own_card(self):
        script = self.script(
            user("Second"), INIT, claude_approval("same", "Write", WRITE)[0],
            claude_child_approval("same")[0], said("mine", user_message_uuid=MINE),
            ended("mine", 2, user_message_uuid=MINE), {"wait_for_file": "never"},
        )
        async with self.opened(script, **HELD) as session:
            events = await self.second(session)
            cards, resolved = [], []
            async for event in events:
                if isinstance(event, ApprovalRequest):
                    cards.append(event.agent_id)
                elif isinstance(event, ApprovalResolved):
                    resolved.append(event)
                elif isinstance(event, TurnFinished):
                    break
            self.assertEqual((len(cards), cards[0] is None, resolved), (1, False, []))

    @needs_debug_core
    async def test_a_held_request_is_shown_once_the_byte_bound_is_passed(self):
        script = self.script(
            user("Second"), INIT, claude_approval("ask", "Write", WRITE)[0],
            said("x", padding="p" * 1_100_000), {"wait_for_file": "never"},
        )
        async with self.opened(script, **HELD) as session:
            events = await self.second(session)
            await self.until(events, turns.TurnStarted)
            start = await self.until(events, turns.TurnStarted, command_id=None)
            card = await asyncio.wait_for(self.until(events, ApprovalRequest), 5)
            self.assertEqual(card.turn_id, start.turn_id)


class OlderCoreTest(ChatFixture, unittest.IsolatedAsyncioTestCase):
    async def test_a_core_without_provider_turns_is_refused_before_anything_is_sent(self):
        older = {**_HELLO, "features": [name for name in _HELLO["features"] if name != "provider_turns"]}
        with patch.dict(_HELLO, older):
            self.script(_LINE, answer(), _LINE)
        session = await self.opening(self.request(provider="claude"))
        [finished] = [event async for event in session.events()]
        await self.transports[0].closed()
        self.assertEqual((finished.result.error.code, self.sent()), ("core_error", []))


if __name__ == "__main__":
    unittest.main()
