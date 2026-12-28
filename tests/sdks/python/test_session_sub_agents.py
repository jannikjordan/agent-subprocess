"""The live view of sub-agents in a chat, with the real adapters and native fakes."""

from unittest.mock import patch

import test_native_sessions as sessions
import test_session_agents as agents
from _binaries import needs_debug_core
from _scenarios import observations
from agent_subprocess import (
    AgentUpdate, AgentsFinished, AnswerDelta, AnswerSnapshot, RunSettingError, SessionError, SessionFinished,
    SessionNotice, SubAgents, ToolCall, TurnFinished, TurnStarted,
)
from agent_subprocess._transport import handshake as _handshake
from test_operation_discovery import entry
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CONTROL_TIMEOUT_HOOK, claude_control, claude_scenario, codex_completed, codex_notification,
    expected, native,
)
from test_session_agents import (
    CHILD, CHILD_TURN, LATE, LATE_TURN, child_spawned, child_turn, claude_input, started, task,
)
from test_session_clear import NEW_ID, clear, confirmed, stop_task

SHOWN = SubAgents()
# The test's stand-in for the 30 seconds a finished tree waits for a turn of the CLI.
SHORT_WAIT = {CONTROL_TIMEOUT_HOOK: "session-agent-follow:300"}


def read(number, thread=CHILD, **fields):
    """The one `thread/read` of a child and what the CLI says about it."""
    info = {"id": thread, "parentThreadId": CODEX_ID, "modelProvider": "openai", **fields}
    return [expected({"method": "thread/read", "id": number, "params": {"threadId": thread, "includeTurns": False}},
                     exact=True), {"send": {"id": number, "result": {"thread": info}}}]


# The core may emit what it reads after a result before that turn's end: the fake
# goes on once `watched` has seen the end.
TURN_ENDED = {"wait_for_file": "turn-ended", "timeout_ms": 30_000}


def stopped(agent="task-1", run="run-1"):
    return task("task_updated", task_id=agent, run_id=run, patch={"status": "killed"})


def stop_request(request_id):
    return [claude_control("interrupt", request_id),
            native("claude.control_success", response={"request_id": request_id})]


def said(text, agent=None, call="toolu-1", **fields):
    """A text of the main agent, or one the CLI forwards from a sub-agent."""
    if agent:
        fields.update(agent_id=agent, parent_tool_use_id=call)
    return native("claude.assistant", message={"content": [{"type": "text", "text": text}]}, **fields)


def used(agent, call="toolu-1"):
    block = {"type": "tool_use", "id": "child-tool", "name": "Read", "input": {}}
    return native("claude.assistant", message={"content": [block]}, agent_id=agent, parent_tool_use_id=call)


def done(agent="task-1", run="run-1", status="completed"):
    return task("task_notification", task_id=agent, run_id=run, status=status)


def second(call="toolu-2", agent="task-2", run="run-2", **fields):
    return started(call, task_id=agent, run_id=run, **fields)


def child_delta(text, thread=CHILD, turn=CHILD_TURN):
    return codex_notification("item/agentMessage/delta", threadId=thread, turnId=turn, itemId="m1", delta=text)


def child_answer(text, thread=CHILD, turn=CHILD_TURN):
    return codex_notification("item/completed", threadId=thread, turnId=turn, item={
        "type": "agentMessage", "id": "m1", "text": text, "phase": "final_answer",
    })


class SubAgentViewTest(sessions.NativeSessionCase):
    codex_script = agents.SubAgentSessionTest.codex_script

    def claude(self, *steps, thread="default"):
        opening = claude_input("First", thread), native("claude.system_init")
        return claude_scenario(self.workspace, "manual", *opening, *steps)

    async def seen(self, provider, script, *, turns=1, **values):
        """Every event of the first turns, then close."""
        events_seen = []
        values.setdefault("sub_agents", SHOWN)
        async with self.client(provider, script) as client:
            async with await self.open(client, provider, **values) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                async for event in events:
                    events_seen.append(event)
                    self.assertNotIsInstance(event, SessionFinished, repr(event))
                    turns -= isinstance(event, TurnFinished)
                    if not turns:
                        break
                await self.accepted(session.close())
                async for event in events:
                    events_seen.append(event)
        return events_seen

    def updates(self, events):
        return [(event.agent_id, event.execution, event.state) for event in events if isinstance(event, AgentUpdate)]

    def texts(self, events, agent=None):
        kinds = (AnswerDelta, AnswerSnapshot)
        return "".join(event.text for event in events if isinstance(event, kinds) and event.agent_id == agent)

    @needs_debug_core
    async def test_claude_parallel_agents_keep_their_text_apart_from_the_answer(self):
        script = self.claude(
            *started(description="one", prompt="Do one."), *second(description="two"),
            said("first ", "task-1"), said("main"), said("second ", "task-2", "toolu-2"), used("task-1"),
            said("more", "task-1"), done(), done("task-2", "run-2", "failed"), native("claude.result"),
        )
        events = await self.seen("claude", script)
        running = [event for event in events if isinstance(event, AgentUpdate) and event.state == "running"]
        one, two = (event.agent_id for event in running)
        self.assertEqual([(event.name, event.task, event.execution) for event in running],
                         [("one", "Do one.", 1), ("two", None, 1)])
        self.assertNotIn("task-1", (one, two))
        self.assertEqual((self.texts(events), self.texts(events, one), self.texts(events, two)),
                         ("main", "first more", "second "))
        self.assertEqual(self.updates(events), [
            (one, 1, "running"), (two, 1, "running"), (one, 1, "completed"), (two, 1, "failed"),
        ])
        tool = next(event for event in events if isinstance(event, ToolCall) and event.tool == "Read")
        self.assertEqual((tool.agent_id, tool.execution), (one, 1))
        results = [event.result for event in events if isinstance(event, AgentUpdate) and event.state == "completed"]
        self.assertEqual(results, ["more"])

    @needs_debug_core
    async def test_claude_second_execution_of_an_agent_is_counted_and_a_shell_task_is_no_agent(self):
        script = self.claude(
            {"send": {"type": "system", "subtype": "task_started", "task_type": "local_bash", "task_id": "shell-1",
                      "run_id": "run-9", "session_id": CLAUDE_ID, "uuid": "00000000-0000-4000-8000-000000000078"}},
            *started(), done(), *started("toolu-3", run_id="run-3"), done(run="run-3"), native("claude.result"),
        )
        events = await self.seen("claude", script)
        agent = next(event.agent_id for event in events if isinstance(event, AgentUpdate))
        self.assertEqual(self.updates(events), [
            (agent, 1, "running"), (agent, 1, "completed"), (agent, 2, "running"), (agent, 2, "completed"),
        ])

    @needs_debug_core
    async def test_claude_child_of_a_child_names_its_parent(self):
        script = self.claude(
            *started(), *second(parent_task_id="task-1"), done("task-2", "run-2"), done(), native("claude.result"),
        )
        events = await self.seen("claude", script, sub_agents=SubAgents(max_depth=2))
        parent, child = (event for event in events if isinstance(event, AgentUpdate) and event.state == "running")
        self.assertEqual((parent.parent_agent_id, child.parent_agent_id), (None, parent.agent_id))

    @needs_debug_core
    async def test_claude_text_of_an_unknown_agent_is_dropped(self):
        script = self.claude(*started(), said("stray", "task-9"), said("main"), done(), native("claude.result"))
        events = await self.seen("claude", script)
        self.assertEqual("".join(event.text for event in events if isinstance(event, AnswerSnapshot)), "main")

    @needs_debug_core
    async def test_claude_resumed_chat_shows_its_agents(self):
        script = self.claude(*started(), said("child", "task-1"), done(), native("claude.result"),
                             thread=CLAUDE_ID)
        events = await self.seen("claude", script, resume_session_id=CLAUDE_ID)
        self.assertEqual([state for _, _, state in self.updates(events)], ["running", "completed"])

    @needs_debug_core
    async def test_claude_clear_ends_the_old_agents_before_the_new_session(self):
        script = self.claude(
            *started(), *second(), native("claude.result"),
            *clear(before=[stop_task("task-1"), stop_task("task-2"), confirmed("task-1"), confirmed("task-2"),
                           said("old", "task-1"), said("older", "task-2", "toolu-2")]),
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                await self.accepted(session.send("/clear"))
                seen = []
                async for event in events:
                    seen.append(event)
                    if isinstance(event, TurnFinished):
                        break
                ends = [(agent, state) for agent, _, state in self.updates(seen)]
                self.assertEqual([state for _, state in ends], ["stopped", "stopped"])
                self.assertEqual(len({agent for agent, _ in ends}), 2)
                new = next(index for index, event in enumerate(seen)
                           if getattr(event, "native_session_id", None) == NEW_ID)
                last = max(index for index, event in enumerate(seen)
                           if isinstance(event, (AgentUpdate, AgentsFinished)) or getattr(event, "agent_id", None))
                self.assertLess(last, new)
                self.assertEqual(self.ends(seen)[:3], ["stopped", "stopped", "finished True"])
                await self.accepted(session.close())

    @needs_debug_core
    async def test_codex_child_text_and_end_states(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *read(8), child_spawned(LATE),
            child_turn("started", LATE, LATE_TURN), *read(9, LATE),
            child_delta("half "), child_delta("late", LATE, LATE_TURN), child_delta("done"),
            child_answer("half done"), child_turn("completed", status="completed"),
            child_turn("completed", LATE, LATE_TURN, "interrupted"), codex_completed(),
        )
        events = await self.seen("codex", script)
        running = [event for event in events if isinstance(event, AgentUpdate) and event.state == "running"]
        one, two = (event.agent_id for event in running)
        self.assertEqual([event.name for event in running], ["child", "child"])
        self.assertEqual(self.updates(events)[2:], [(one, 1, "completed"), (two, 1, "stopped")])
        self.assertTrue(self.texts(events, one).startswith("half done"))
        self.assertEqual((self.texts(events), self.texts(events, two)), ("", "late"))
        self.assertNotIn(CHILD, repr(events))

    @needs_debug_core
    async def test_an_agent_that_starts_although_switched_off_ends_the_turn(self):
        script = self.claude(*started(), expected({"type": "control_request", "request_id": "interrupt-1",
                                                   "request": {"subtype": "interrupt"}}),
                             native("claude.control_success", response={"request_id": "interrupt-1"}),
                             native("claude.result"))
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", sub_agents=False) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                finished = await self.until(events, TurnFinished)
                self.assertEqual(finished.error.code, "unsupported_setting")
                await self.accepted(session.close())

    @needs_debug_core
    async def test_the_cli_is_launched_with_the_settings(self):
        for sub_agents, expect in (
            (None, []), (False, ["--disallowedTools", "Agent,Workflow"]),
            (SHOWN, ["--forward-subagent-text", "--disallowedTools", "Workflow"]),
        ):
            with self.subTest(sub_agents=sub_agents):
                script = self.claude(native("claude.result"))
                async with self.client("claude", script) as client:
                    async with await self.open(client, "claude", sub_agents=sub_agents) as session:
                        await self.accepted(session.send("First"))
                        await self.until(session.events(), TurnFinished)
                        await self.accepted(session.close())
                argv = [record["argv"] for record in observations(self.root, "claude")
                        if "--input-format" in record.get("argv", [])][-1]
                options = [word for word in argv if word in {
                    "--forward-subagent-text", "--disallowedTools", "Agent,Workflow", "Workflow",
                }]
                self.assertEqual(options, expect)

    async def refused(self, error=SessionError, **values):
        async with self.client("claude", self.claude()) as client:
            with self.assertRaises(error) as caught:
                async with await self.open(client, "claude", **values):
                    pass
        return caught.exception

    @needs_debug_core
    async def test_bad_limits_are_refused(self):
        for value in (SubAgents(max_active=0), SubAgents(max_depth=-1), True, {"max_active": 1}):
            with self.subTest(value=value):
                await self.refused(RunSettingError, sub_agents=value)

    @needs_debug_core
    async def test_the_view_needs_both_consents(self):
        for constant in ("AGENT_APPROVALS_FEATURE", "PROVIDER_TURNS_FEATURE"):
            with self.subTest(constant), patch.object(_handshake, constant, "absent"):
                self.assertEqual((await self.refused(sub_agents=SHOWN)).code, "invalid_request")

    @needs_debug_core
    async def test_without_the_option_no_event_names_an_agent(self):
        script = self.claude(*started(), said("child", "task-1"), done(), native("claude.result"))
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                async for event in events:
                    self.assertNotIsInstance(event, AgentUpdate)
                    self.assertEqual((event.agent_id, event.execution), (None, None))
                    if isinstance(event, TurnFinished):
                        break
                await self.accepted(session.close())


    @needs_debug_core
    async def test_codex_is_launched_with_the_settings(self):
        for sub_agents, expect in (
            (False, ["agents.enabled=false", "features.multi_agent_v2=false"]),
            (SHOWN, ["agents.max_concurrent_threads_per_session=3"]),
        ):
            with self.subTest(sub_agents=sub_agents):
                script = self.codex_script(codex_completed())
                async with self.client("codex", script) as client:
                    async with await self.open(client, "codex", sub_agents=sub_agents) as session:
                        await self.accepted(session.send("First"))
                        await self.until(session.events(), TurnFinished)
                        await self.accepted(session.close())
                argv = [record["argv"] for record in observations(self.root, "codex")
                        if "app-server" in record.get("argv", [])][-1]
                self.assertLessEqual(set(expect), set(argv))
                self.assertFalse([word for word in argv if word.startswith("agents.max_depth")])

    def ends(self, events):
        """What ends the trees and the chat, in the order the app saw it."""
        kinds = (AgentUpdate, TurnFinished, AgentsFinished, SessionNotice, SessionFinished)
        names = []
        for event in events:
            if isinstance(event, AgentUpdate) and event.state != "running":
                names.append(event.state)
            elif isinstance(event, AgentsFinished):
                names.append(f"finished {event.complete}")
            elif isinstance(event, kinds) and not isinstance(event, AgentUpdate):
                names.append(type(event).__name__)
        return names

    async def watched(self, script, *, until, hooks=None, **values):
        """Every event of a first turn up to the first `until`, then close."""
        seen = []
        values.setdefault("sub_agents", SHOWN)
        async with self.client("claude", script, **(hooks or {})) as client:
            async with await self.open(client, "claude", **values) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                async for event in events:
                    seen.append(event)
                    if isinstance(event, TurnFinished):
                        (self.root / "turn-ended").touch()  # beside the scenario, where the fake looks
                    if isinstance(event, (until, SessionFinished)):
                        break
                await self.accepted(session.close())
                async for event in events:
                    seen.append(event)
        return seen

    @needs_debug_core
    async def test_a_tree_is_final_after_its_turn_and_a_turn_without_agents_reports_none(self):
        script = self.claude(*started(is_backgrounded=False), done(), native("claude.result"))
        events = await self.watched(script, until=AgentsFinished)
        self.assertEqual(self.ends(events), ["completed", "TurnFinished", "finished True", "SessionFinished"])
        self.assertEqual(events[[type(event) for event in events].index(AgentsFinished)].turn_id,
                         next(event.turn_id for event in events if isinstance(event, TurnFinished)))
        events = await self.watched(self.claude(native("claude.result")), until=TurnFinished)
        self.assertEqual(self.ends(events), ["TurnFinished", "SessionFinished"])

    @needs_debug_core
    async def test_closing_ends_each_running_agent_once_before_the_session(self):
        script = self.claude(*started(), *second(), native("claude.result"))
        events = await self.watched(script, until=TurnFinished)
        self.assertEqual(self.ends(events), ["TurnFinished", "stopped", "stopped", "finished True", "SessionFinished"])

    @needs_debug_core
    async def test_an_expected_turn_of_the_cli_that_never_comes_leaves_the_tree_incomplete(self):
        script = self.claude(*started(), native("claude.result"), TURN_ENDED, done())
        events = await self.watched(script, until=AgentsFinished, hooks=SHORT_WAIT)
        self.assertEqual(self.ends(events), ["TurnFinished", "completed", "finished False", "SessionFinished"])

    @needs_debug_core
    async def test_the_turn_deadline_stops_a_child_that_runs_alone(self):
        script = self.claude(*started(), native("claude.result"), *stop_request("stop-task-1"), stopped())
        events = await self.watched(script, until=AgentsFinished, turn_deadline_seconds=1)
        self.assertEqual(self.ends(events)[:3], ["TurnFinished", "stopped", "finished True"])

    @needs_debug_core
    async def test_a_limit_fails_the_open_turn(self):
        script = self.claude(
            *started(), *second(), *stop_request("interrupt-1"), stopped(), stopped("task-2", "run-2"),
            native("claude.result_interrupted"),
        )
        events = await self.watched(script, until=AgentsFinished, sub_agents=SubAgents(max_active=1))
        finished = next(event for event in events if isinstance(event, TurnFinished))
        self.assertEqual((finished.outcome, finished.error.code), ("failed", "agent_limit"))
        self.assertIn("max_active=1", finished.error.message)
        self.assertNotIn("SessionNotice", self.ends(events))

    @needs_debug_core
    async def test_a_limit_without_an_open_turn_stops_the_tree_with_one_notice(self):
        script = self.claude(
            *started(), native("claude.result"), TURN_ENDED, *second(), *stop_request("stop-task-1"),
            stopped(), stopped("task-2", "run-2"),
        )
        events = await self.watched(script, until=AgentsFinished, sub_agents=SubAgents(max_starts=1))
        self.assertEqual(self.ends(events)[:5],
                         ["TurnFinished", "SessionNotice", "stopped", "stopped", "finished False"])
        notice = next(event for event in events if isinstance(event, SessionNotice))
        self.assertEqual(notice.reason, "agent_limit")
        self.assertIn("max_starts=1", notice.message)

    async def codex_ends(self, *steps, **values):
        script = self.codex_script(child_spawned(), child_turn("started"), *steps)
        return await self.seen("codex", script, **values)

    @needs_debug_core
    async def test_codex_child_of_another_model_provider_ends_the_chat(self):
        script = self.codex_script(child_spawned(), child_turn("started"),
                                   *read(8, modelProvider="elsewhere"))
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", sub_agents=SHOWN) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                finished = await self.until(events, SessionFinished)
        self.assertEqual(finished.result.error.code, "unsupported_setting")
        self.assertIn("model provider", finished.result.error.message)

    @needs_debug_core
    async def test_codex_child_that_cannot_be_read_gets_a_notice_and_the_chat_goes_on(self):
        for reply in ({"error": {"code": -32600, "message": "no such thread"}},
                      {"result": {"thread": {"id": CHILD, "parentThreadId": "x", "modelProvider": "openai"}}}):
            with self.subTest(reply=reply):
                asked = read(8)[0]
                events = await self.codex_ends(asked, {"send": {"id": 8, **reply}},
                                               child_turn("completed", status="completed"), codex_completed())
                notice = next(event for event in events if isinstance(event, SessionNotice))
                self.assertEqual((notice.reason, notice.method), ("unsupported_request", "thread/read"))
                self.assertIn("finished True", self.ends(events))

    @needs_debug_core
    async def test_codex_agent_that_starts_although_switched_off_ends_the_turn(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *agents.interrupted(8, CODEX_ID, agents.CODEX_TURN),
            *agents.interrupted(9, CHILD, CHILD_TURN), codex_completed("interrupted"),
            child_turn("completed", status="interrupted"),
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", sub_agents=False) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                finished = await self.until(events, TurnFinished)
                self.assertEqual(finished.error.code, "unsupported_setting")
                await self.accepted(session.close())

    @needs_debug_core
    async def test_codex_that_refuses_the_thread_limit_fails_the_open(self):
        refusal = [{"stderr": "Error: unknown configuration field `agents.max_concurrent_threads_per_session`\n"},
                   {"exit": 1}]
        script = self.codex_script()
        script["session"]["script"] = refusal
        # Only a Codex that was given the setting refuses it.
        script["session"]["select_argv"] = {"contains": ["agents.max_concurrent_threads_per_session=3"]}
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", sub_agents=SHOWN) as session:
                async for event in session.events():
                    self.assertNotIsInstance(event, (TurnStarted, TurnFinished), repr(event))
                    if isinstance(event, SessionFinished):
                        break
        self.assertEqual((event.result.status, event.result.error.code), ("failed", "provider_error"))

    def test_feature_status_answers_for_sub_agents_in_chats(self):
        info = entry("claude", bits=("interactive", "agent_approvals", "provider_turns", "sub_agents"))
        for selected, names in ((("sub_agents",), ["sub_agents"]), ((), [])):
            with self.subTest(selected=selected):
                statuses = info.feature_status(operation="interactive", permissions="user_cli", session="persistent",
                                               selected=selected)
                found = [status for status in statuses if status.name == "sub_agents"]
                self.assertEqual([(status.name, status.available) for status in found],
                                 [(name, True) for name in names])
