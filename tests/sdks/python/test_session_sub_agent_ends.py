"""How executions of sub-agents end, and whose events they are, with native fakes."""

import asyncio

import test_native_sessions as sessions
import test_session_agents as agents
import test_session_sub_agents as view
from _binaries import needs_debug_core
from agent_subprocess import (
    AgentUpdate, AgentsFinished, AnswerSnapshot, ApprovalRequest, ApprovalResolved, SessionFinished,
    SessionNotice, SubAgents, ToolCall, TurnFinished, TurnStarted,
)
from agent_subprocess._models import SessionRequest
from agent_subprocess._settings import read_chat
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, claude_control, claude_response, codex_command, codex_completed,
    claude_scenario, codex_decision, codex_notification, codex_turn, expected, native,
)
from test_session_agents import (
    CHILD, CHILD_TURN, LATE_TURN, STOP_LIMIT, child_spawned, child_turn, started, task,
)
from test_provider_turns import MINE, ended, user
from test_session_clear import NEW_ID, clear, confirmed, message, stop_task
from test_session_sub_agents import SHORT_WAIT, SHOWN, child_answer, done, read, said, second, stopped, used

SECOND_TURN = "00000000-0000-7000-8000-0000000000a2"
# The ID of a message that is not the one of the turn that runs.
OTHER = "00000000-0000-4000-8000-000000000095"


def cleared_with_agents(*confirmations):
    """`/clear` of a chat whose agents task-1 and task-2 run: each is stopped."""
    return clear(before=[stop_task("task-1"), stop_task("task-2")]) + list(confirmations)


def tool_result(call="toolu-1", **fields):
    block = {"type": "tool_result", "tool_use_id": call, "content": "done"}
    return {"send": {"type": "user", "message": {"role": "user", "content": [block]}, "parent_tool_use_id": None,
                     "session_id": CLAUDE_ID, "uuid": "00000000-0000-4000-8000-000000000091", **fields}}


def requested(message_id, **fields):
    """A message of the main agent from the model request of this ID."""
    return native("claude.assistant", message={"id": message_id, "role": "assistant",
                                               "content": [{"type": "text", "text": "later"}]}, **fields)


class SubAgentEndTest(sessions.NativeSessionCase):
    codex_script = agents.SubAgentSessionTest.codex_script
    claude = view.SubAgentViewTest.claude
    seen = view.SubAgentViewTest.seen
    watched = view.SubAgentViewTest.watched
    ends = view.SubAgentViewTest.ends
    updates = view.SubAgentViewTest.updates

    async def cleared(self, script, ends=2, **values):
        """A first turn that leaves two agents running, `/clear`, and every event after it up to the end of
        the `ends` agent, or of the chat."""
        seen, ended = [], 0
        async with self.client("claude", script, **values.pop("hooks", {})) as client:
            async with await self.open(client, "claude", **values) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                await self.accepted(session.send("/clear"))
                async for event in events:
                    seen.append(event)
                    if isinstance(event, TurnFinished):
                        (self.root / "turn-ended").touch()
                    ended += isinstance(event, AgentUpdate) and event.state != "running"
                    if isinstance(event, SessionFinished) or ended == ends:
                        break
                if not isinstance(seen[-1], SessionFinished):
                    await self.accepted(session.close())
        return seen

    @needs_debug_core
    async def test_clear_stops_the_running_agents_and_ends_them_once_claude_confirms(self):
        script = self.claude(*started(), *second(), native("claude.result"),
                             *cleared_with_agents(view.TURN_ENDED, confirmed("task-1"), confirmed("task-2")))
        seen = await self.cleared(script, sub_agents=SHOWN)
        self.assertEqual(self.ends(seen), ["TurnFinished", "stopped", "stopped"])

    @needs_debug_core
    async def test_clear_stops_the_agents_of_a_chat_without_the_option(self):
        script = self.claude(*started(), *second(), native("claude.result"),
                             *cleared_with_agents(confirmed("task-1"), confirmed("task-2")),
                             *message("Next", NEW_ID, 2))
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                for text in ("First", "/clear", "Next"):
                    await self.accepted(session.send(text))
                    finished = await self.until(events, TurnFinished)
                    self.assertEqual(finished.outcome, "completed")
                await self.accepted(session.close())

    @needs_debug_core
    async def test_clear_whose_stop_claude_does_not_confirm_ends_the_chat(self):
        script = self.claude(*started(), *second(), native("claude.result"), *cleared_with_agents())
        seen = await self.cleared(script, ends=None, hooks=STOP_LIMIT, sub_agents=SHOWN)
        if not isinstance(seen[-1], SessionFinished):
            self.fail("the chat went on")
        self.assertEqual(seen[-1].result.error.message, "A provider control request timed out.")

    @needs_debug_core
    async def test_an_end_the_running_turn_answers_expects_no_turn_of_the_cli(self):
        script = self.claude(*started(), done(), tool_result(), requested("msg_next"), native("claude.result"))
        events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
        self.assertEqual(self.ends(events)[:3], ["completed", "TurnFinished", "finished True"])

    @needs_debug_core
    async def test_an_end_that_no_later_request_follows_still_expects_one(self):
        script = self.claude(*started(), done(), tool_result(), requested("msg_fake_1"), native("claude.result"))
        events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
        self.assertEqual(self.ends(events)[:3], ["completed", "TurnFinished", "finished False"])

    @needs_debug_core
    async def test_a_late_record_of_an_earlier_execution_stays_with_it(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *read(8), child_turn("completed", status="completed"),
            child_turn("started", CHILD, LATE_TURN), child_answer("old"),
            child_turn("completed", CHILD, LATE_TURN, "completed"), codex_completed(),
        )
        events = await self.seen("codex", script)
        text = [(event.execution, event.text) for event in events if isinstance(event, AnswerSnapshot)]
        self.assertEqual(text, [(1, "old")])
        results = [event.result for event in events if isinstance(event, AgentUpdate) and event.state != "running"]
        self.assertEqual(results, [None, None])

    @needs_debug_core
    async def test_an_execution_after_its_turns_tree_is_final_belongs_to_the_turn_that_runs(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *read(8), child_turn("completed", status="completed"),
            codex_completed(), *codex_turn(9, "Second", SECOND_TURN), child_turn("started", CHILD, LATE_TURN),
            child_answer("again", turn=LATE_TURN), child_turn("completed", CHILD, LATE_TURN, "completed"),
            codex_completed(turn_id=SECOND_TURN),
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, AgentsFinished)
                await self.accepted(session.send("Second"))
                seen = []
                async for event in events:
                    seen.append(event)
                    if isinstance(event, AgentsFinished):
                        break
                await self.accepted(session.close())
        turn = seen[-1].turn_id
        own = [event for event in seen if getattr(event, "agent_id", None)]
        self.assertTrue(own)
        self.assertEqual({event.turn_id for event in own}, {turn})

    @needs_debug_core
    async def test_a_turn_that_joins_a_tree_counts_its_starts_with_it(self):
        script = self.claude(
            *started(), native("claude.result"), view.TURN_ENDED, done(), native("claude.system_init"),
            said("own"), *second(is_backgrounded=False), done("task-2", "run-2"),
            native("claude.result", uuid="00000000-0000-4000-8000-000000000092",
                   origin={"kind": "task-notification", "producer": "session-task", "runId": "run-1"}),
        )
        events = await self.watched(script, until=AgentsFinished, sub_agents=SubAgents(max_starts=1))
        self.assertIn("SessionNotice", self.ends(events))
        notice = next(event for event in events if isinstance(event, SessionNotice))
        self.assertEqual(notice.reason, "agent_limit")

    @needs_debug_core
    async def test_an_execution_without_a_place_is_not_shown(self):
        starts = [step for number in range(33)
                  for step in started(f"toolu-{number}", task_id=f"task-{number}", run_id=f"run-{number}")]
        script = self.claude(
            *starts, *view.stop_request("interrupt-1"),
            *(stopped(f"task-{number}", f"run-{number}") for number in range(33)),
            native("claude.result_interrupted"),
        )
        events = await self.watched(script, until=AgentsFinished,
                                    sub_agents=SubAgents(max_active=100, max_starts=100))
        states = [event.state for event in events if isinstance(event, AgentUpdate)]
        self.assertEqual((states.count("running"), states.count("stopped")), (32, 32))

    @needs_debug_core
    async def test_an_approval_is_resolved_before_its_execution_ends(self):
        asked = agents.claude_child_approval("child-1", behavior="allow")[0]
        carded = self.root / "carded"  # beside the scenario, where the fake looks
        script = self.claude(*started(is_backgrounded=False), asked, {"wait_for_file": "carded", "timeout_ms": 30_000}, done(),
                             native("claude.result"))
        kinds = []
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                async for event in events:
                    if isinstance(event, ApprovalRequest):
                        carded.touch()
                    if (isinstance(event, (ApprovalRequest, ApprovalResolved))
                            or isinstance(event, AgentUpdate) and event.state != "running"):
                        kinds.append(type(event))
                    if isinstance(event, (AgentsFinished, SessionFinished)):
                        break
                await self.accepted(session.close())
        self.assertEqual(kinds, [ApprovalRequest, ApprovalResolved, AgentUpdate])

    @needs_debug_core
    async def test_a_cli_turn_fails_too_when_an_agent_starts_although_switched_off(self):
        script = self.claude(
            native("claude.result"), native("claude.system_init"), said("own"), *started(),
            claude_control("interrupt", "interrupt-1"),
            native("claude.control_success", response={"request_id": "interrupt-1"}),
            native("claude.result_interrupted", uuid="00000000-0000-4000-8000-000000000093"),
            # The turn over, the ledger interrupts once more for what the agent left.
            claude_control("interrupt", "stop-task-1"),
            native("claude.control_success", response={"request_id": "stop-task-1"}),
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", sub_agents=False) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                finished = await self.until(events, TurnFinished)
                self.assertEqual(finished.error.code, "unsupported_setting")
                await self.accepted(session.close())

    @needs_debug_core
    async def test_claude_record_of_a_child_that_names_a_message_is_shown(self):
        script = self.claude(
            *started(), said("child", "task-1", user_message_uuid="00000000-0000-4000-8000-000000000094"),
            done(), native("claude.result"),
        )
        events = await self.seen("claude", script)
        self.assertIn("child", [event.text for event in events if isinstance(event, AnswerSnapshot)])

    @needs_debug_core
    async def test_a_tool_result_ends_the_call_of_the_execution_that_made_it(self):
        result = tool_result("child-tool", agent_id="task-1", parent_tool_use_id="toolu-1")
        script = self.claude(
            *started(), used("task-1"), done(), *started("toolu-3", run_id="run-3"), result,
            done(run="run-3"), native("claude.result"),
        )
        events = await self.seen("claude", script)
        calls = [(event.status, event.execution) for event in events
                 if isinstance(event, ToolCall) and event.call_id == "child-tool"]
        self.assertEqual(calls, [("started", 1), ("completed", 1)])
    @needs_debug_core
    async def test_no_record_of_an_old_agent_follows_clear_even_in_the_new_session(self):
        origin = {"kind": "task-notification", "producer": "session-task", "runId": "run-1"}
        next_turn = message("Next", NEW_ID, 2)
        next_turn[-1:-1] = [
            said("old agent", "task-1", session_id=NEW_ID),
            said("old run", session_id=NEW_ID, user_message_uuid=MINE, origin=origin),
        ]
        script = self.claude(*started(), native("claude.result"),
                             *clear(before=[stop_task("task-1"), confirmed("task-1")]), *next_turn)
        for shown in (SHOWN, None):
            with self.subTest(sub_agents=shown):
                async with self.client("claude", script) as client:
                    async with await self.open(client, "claude", sub_agents=shown) as session:
                        events = session.events()
                        texts = []
                        for text in ("First", "/clear", "Next"):
                            await self.accepted(session.send(text))
                            async for event in events:
                                texts += [event.text] if isinstance(event, AnswerSnapshot) else []
                                if isinstance(event, TurnFinished):
                                    break
                        await self.accepted(session.close())
                self.assertEqual(texts, ["next"])

    @needs_debug_core
    async def test_a_record_that_names_another_message_answers_no_end(self):
        stale = {"user_message_uuid": OTHER}
        for name, steps in (
            ("result", [tool_result(**stale), requested("msg_next")]),
            ("answer", [tool_result(), requested("msg_next", **stale)]),
        ):
            with self.subTest(late=name):
                script = self.claude(*started(), done(), *steps, native("claude.result"))
                events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
                self.assertEqual(self.ends(events)[:3], ["completed", "TurnFinished", "finished False"])

    async def held_after_an_end(self, *steps, ended=(done(),)):
        """What ends a first turn whose frames after a background end are held until one names its message."""
        script = claude_scenario(
            self.workspace, "manual", user("First", "default"), native("claude.system_init"), *started(), *ended,
            native("claude.system_init"), *steps, requested("msg_next", user_message_uuid=MINE),
            native("claude.result", user_message_uuid=MINE),
        )
        events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
        return self.ends(events)

    @needs_debug_core
    async def test_a_held_tool_result_of_another_turn_answers_no_end(self):
        ends = await self.held_after_an_end(said("own", uuid="00000000-0000-4000-8000-000000000092"), tool_result())
        self.assertIn("finished False", ends)

    @needs_debug_core
    async def test_a_held_tool_result_from_before_an_end_answers_none(self):
        ends = await self.held_after_an_end(tool_result(), done(), ended=())
        self.assertIn("finished False", ends)

    @needs_debug_core
    async def test_a_held_tool_result_of_the_running_turn_still_answers_its_end(self):
        ends = await self.held_after_an_end(tool_result())
        self.assertIn("finished True", ends)

    @needs_debug_core
    async def test_held_frames_answer_their_end_before_a_result_of_another_turn(self):
        # The result names another run, so only the held frames can answer the end.
        background = {"origin": {"kind": "task-notification", "producer": "session-task", "runId": "run-9"}}
        for name, fields in (("background", background), ("unnamed", {})):
            with self.subTest(result=name):
                script = claude_scenario(
                    self.workspace, "manual", user("First", "default"), native("claude.system_init"), *started(),
                    done(), native("claude.system_init"), tool_result(), requested("msg_next"),
                    ended("own", 92, **fields), native("claude.system_init"),
                    requested("msg_last", user_message_uuid=MINE), native("claude.result", user_message_uuid=MINE),
                )
                events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
                self.assertIn("finished True", self.ends(events))

    @needs_debug_core
    async def test_an_end_the_ledger_refused_answers_no_expected_turn(self):
        second_turn = message("Second", CLAUDE_ID, 2)
        second_turn[-1:-1] = [done(), tool_result(), requested("msg_next", user_message_uuid=MINE)]
        script = self.claude(*started(), native("claude.result"), view.TURN_ENDED, done(), *second_turn)
        async with self.client("claude", script, **SHORT_WAIT) as client:
            async with await self.open(client, "claude", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                (self.root / "turn-ended").touch()
                await self.until(events, AgentUpdate, state="completed")
                await self.accepted(session.send("Second"))
                finished = await self.until(events, AgentsFinished)
                await self.accepted(session.close())
        self.assertFalse(finished.complete)

    @needs_debug_core
    async def test_an_approval_of_a_replaced_execution_is_resolved_before_its_end(self):
        asked = agents.claude_child_approval("child-1", behavior="allow")[0]
        script = self.claude(
            *started(is_backgrounded=False), asked, {"wait_for_file": "carded", "timeout_ms": 30_000},
            *started(is_backgrounded=False, run_id="run-2"),
            expected(claude_response("child-1", {"behavior": "deny"})), done(run="run-2"), native("claude.result"),
        )
        kinds = []
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                async for event in events:
                    if isinstance(event, ApprovalRequest):
                        (self.root / "carded").touch()
                    if (isinstance(event, (ApprovalRequest, ApprovalResolved))
                            or isinstance(event, AgentUpdate) and event.state != "running"):
                        kinds.append(type(event))
                    if isinstance(event, (AgentsFinished, SessionFinished)):
                        break
                await self.accepted(session.close())
        self.assertEqual(kinds[:3], [ApprovalRequest, ApprovalResolved, AgentUpdate])

    @needs_debug_core
    async def test_a_reassigned_execution_keeps_the_turn_of_its_start(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *read(8), child_turn("completed", status="completed"),
            codex_completed(), *codex_turn(9, "Second", SECOND_TURN), child_turn("started", CHILD, LATE_TURN),
            codex_command(100, threadId=CHILD, turnId=LATE_TURN, command="touch child.txt",
                          cwd=str(self.workspace), environmentId="local",
                          availableDecisions=["accept", "decline"]),
            codex_decision(100, "accept"), child_turn("completed", CHILD, LATE_TURN, "completed"),
            child_answer("late", turn=LATE_TURN), codex_completed(turn_id=SECOND_TURN),
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, AgentsFinished)
                await self.accepted(session.send("Second"))
                seen = []
                async for event in events:
                    seen.append(event)
                    if isinstance(event, ApprovalRequest):
                        await self.accepted(session.reply(event.request_id, "accept"))
                    if isinstance(event, AgentsFinished):
                        break
                await self.accepted(session.close())
        turn = next(event.turn_id for event in seen if isinstance(event, TurnStarted))
        cards = [event.turn_id for event in seen if isinstance(event, (ApprovalRequest, ApprovalResolved))]
        self.assertEqual(cards, [turn, turn])
        self.assertEqual([event.turn_id for event in seen if isinstance(event, AnswerSnapshot)], [turn])

    @needs_debug_core
    async def test_an_unwanted_agent_during_an_interrupt_still_fails_the_turn(self):
        finished = await self.interrupted(started(), sub_agents=False)
        self.assertEqual((finished.outcome, finished.error.code), ("failed", "unsupported_setting"))

    @needs_debug_core
    async def test_a_limit_after_the_users_interrupt_leaves_the_turn_interrupted(self):
        finished = await self.interrupted([*started(), *second()], sub_agents=SubAgents(max_starts=1))
        self.assertEqual((finished.outcome, finished.error), ("interrupted", None))

    async def interrupted(self, starts, **values):
        """The end of a turn in which `starts` arrive after the user's interrupt and before its answer."""
        script = self.claude(
            said("busy"), claude_control("interrupt", "interrupt-1"), *starts,
            native("claude.control_success", response={"request_id": "interrupt-1"}),
            native("claude.result_interrupted"),
            # The turn over, the ledger interrupts once more for what the agents left.
            claude_control("interrupt", "stop-task-1"),
            native("claude.control_success", response={"request_id": "stop-task-1"}),
            stopped(), stopped("task-2", "run-2"),
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", **values) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, AnswerSnapshot)
                stopping = asyncio.ensure_future(self.accepted(session.interrupt()))
                finished = await self.until(events, TurnFinished)
                await stopping
                await self.accepted(session.close())
        return finished


    def test_the_settings_check_names_sub_agents_only_when_it_is_set(self):
        request = SessionRequest(provider="claude", cwd="/tmp", workspace_trusted=True)
        self.assertNotIn("sub_agents", read_chat(request).selection)
