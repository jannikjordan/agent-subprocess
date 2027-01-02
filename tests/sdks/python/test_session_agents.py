"""Approvals and stops of sub-agents, with the real adapters and native fakes."""

import asyncio
import json
from contextlib import asynccontextmanager
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import fake_cli, needs_debug_core
from _session_cases import older_sdk_request
from _scenarios import observations, wait_for_path, write_scenario
from agent_subprocess import ApprovalRequest, ApprovalResolved, SessionNotice, SessionState, ToolCall, TurnFinished
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, CONTROL_TIMEOUT_HOOK, DENIAL, claude_approval, claude_control, claude_input, claude_interrupt,
    claude_response,
    claude_scenario, codex_command, codex_completed, codex_config, codex_decision, codex_loaded, codex_notification,
    codex_open, codex_opened, codex_preflight, codex_ready, codex_scenario, codex_thread, codex_turn, expected, native,
    late_stops,
)

CHILD = "00000000-0000-7000-8000-00000000c41d"
CHILD_TURN = "00000000-0000-7000-8000-0000000000b1"
LATE = "00000000-0000-7000-8000-00000000c41e"
LATE_TURN = "00000000-0000-7000-8000-0000000000b2"
BASH = {"command": "printf child", "description": "Print from a sub-agent"}


def child_spawned(thread=CHILD):
    return codex_notification("item/started", turnId=CODEX_TURN, item={
        "type": "subAgentActivity", "id": f"spawn-{thread}", "kind": "started",
        "agentThreadId": thread, "agentPath": "/root/child",
    })


def child_turn(phase, thread=CHILD, turn=CHILD_TURN, status="inProgress", root=CODEX_TURN):
    return codex_notification(f"turn/{phase}", threadId=thread, turn={
        "id": turn, "rootTurnId": root, "status": status, "items": [],
    })


def interrupted(number, thread, turn):
    return [expected({"method": "turn/interrupt", "id": number,
                      "params": {"threadId": thread, "turnId": turn}}, exact=True),
            {"send": {"id": number, "result": {}}}]


def task(subtype, **fields):
    return {"send": {"type": "system", "subtype": subtype, "task_id": "task-1", "run_id": "run-1",
                     "session_id": CLAUDE_ID, "uuid": "00000000-0000-4000-8000-000000000077", **fields}}


def claude_child_approval(request_id, agent="task-1", **reply):
    steps = claude_approval(request_id, "Bash", BASH, **reply)
    steps[0]["send"]["request"]["agent_id"] = agent
    return steps


def agent_call(call="toolu-1", **frame):
    block = {"type": "tool_use", "id": call, "name": "Agent", "input": {}}
    return native("claude.assistant", message={"content": [block]}, **frame)


def started(call="toolu-1", **fields):
    """The spawning call of the main agent and the start it names."""
    return [agent_call(call), task("task_started", task_type="local_agent", tool_use_id=call, **fields)]


def captured_input(text, thread=CLAUDE_ID):
    """A later message whose ID the script keeps for what answers it."""
    return {**claude_input(text, thread), "capture": {"prompt": "/uuid"}}


def own_result(uuid=None):
    """A result that names the captured message, as the CLI reports it."""
    return native("claude.result", **({"uuid": uuid} if uuid else {}), user_message_uuid={"$var": "prompt"})


def named_input(text):
    """A later message and the reply frame by which the CLI says it works on it."""
    return [captured_input(text), native("claude.assistant", user_message_uuid={"$var": "prompt"},
                           uuid="00000000-0000-4000-8000-00000000000a")]


ALLOW = {"behavior": "allow", "updatedInput": BASH}
NOTICE = {"reason": "unsupported_request", "method": "can_use_tool"}
SECOND_RESULT = "00000000-0000-4000-8000-000000000009"
# How long a stopped sub-agent may run on before the session fails.
STOP_LIMIT = {CONTROL_TIMEOUT_HOOK: "session-agent-stop:1000"}
# Lets a test hold the next approval write of a CLI at the pipe.
WRITE_GATE = sessions.HOOK_PREFIX + "EXIT_GATE"
# Longer than a loaded machine needs; the core ends the CLI long before.
NEVER = {"wait_for_file": "never", "timeout_ms": 60_000}


class SubAgentSessionTest(sessions.NativeSessionCase):
    def codex_script(self, *steps):
        opened = codex_opened(self.workspace)
        return codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=False, mode="ask"), *codex_ready(self.workspace),
            *codex_turn(7, "First"), *steps,
        )

    async def cards_and_turn_end(self, events, count=1):
        """The first `count` cards and the end of their turn. A sub-agent's card
        may come before or after that end, so neither is awaited on its own."""
        finished, cards = None, []
        async for event in events:
            if isinstance(event, ApprovalRequest):
                cards.append(event)
            elif isinstance(event, TurnFinished):
                self.assertIsNone(finished)
                finished = event
            if finished and len(cards) == count:
                break
        self.assertEqual((len(cards), finished and finished.outcome), (count, "completed"))
        self.assertEqual({card.turn_id for card in cards}, {finished.turn_id})
        return cards

    def child_command(self, decision):
        return [codex_command(100, threadId=CHILD, turnId=CHILD_TURN, command="touch child.txt",
                              cwd=str(self.workspace), environmentId="local",
                              availableDecisions=["accept", "decline"]),
                codex_decision(100, decision)]

    @needs_debug_core
    async def test_codex_child_approval_outlives_the_turn_and_stop_reaches_the_child(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), codex_completed(),
            *self.child_command("accept"),
            *interrupted(8, CHILD, CHILD_TURN),
            child_spawned(LATE), child_turn("started", LATE, LATE_TURN),
            *interrupted(9, LATE, LATE_TURN),
            child_turn("completed", status="interrupted"),
            child_turn("completed", LATE, LATE_TURN, "interrupted"),
            {"touch": "stopped"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                [request] = await self.cards_and_turn_end(events)
                self.assertIsNotNone(request.agent_id)
                self.assertNotIn(CHILD, request.agent_id)
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, ApprovalResolved, reason="answered", agent_id=request.agent_id)
                await self.accepted(session.interrupt())
                await self.written("stopped")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_interrupt_stops_the_parent_and_then_its_child(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), {"touch": "child-running"},
            *interrupted(8, CODEX_ID, CODEX_TURN), *interrupted(9, CHILD, CHILD_TURN),
            codex_completed("interrupted"), child_turn("completed", status="interrupted"),
            {"touch": "stopped"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.written("child-running")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.written("stopped")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_child_is_refused_with_a_notice_for_an_sdk_without_the_field(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), *self.child_command("decline"),
            child_turn("completed", status="completed"), codex_completed(), {"touch": "refused"},
        )
        with older_sdk_request("agent_approvals"):
            async with self.client("codex", script) as client:
                async with await self.open(client, "codex") as session:
                    events = session.events()
                    await self.accepted(session.send("First"))
                    await self.until(events, SessionNotice, reason="unsupported_request",
                                     method="item/commandExecution/requestApproval")
                    await self.until(events, TurnFinished, outcome="completed")
                    await self.written("refused")
                    await self.accepted(session.close())
                    await self.terminal(events, "closed", error=None)

    def claude_script(self, *steps):
        return claude_scenario(
            self.workspace, "manual", claude_input("First"), native("claude.system_init"),
            *started(), native("claude.result"), *steps,
        )

    @needs_debug_core
    async def test_claude_child_approval_outlives_the_turn_and_idle_stop_interrupts(self):
        allow = {"behavior": "allow", "updatedInput": BASH}
        script = self.claude_script(
            *claude_child_approval("child-bash", **allow),
            claude_control("interrupt", "stop-task-1"),
            native("claude.control_success", response={"request_id": "stop-task-1"}),
            task("task_updated", patch={"status": "killed"}), {"touch": "stopped"},
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                [request] = await self.cards_and_turn_end(events)
                self.assertIsNotNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, ApprovalResolved, reason="answered", agent_id=request.agent_id)
                await self.accepted(session.interrupt())
                await self.written("stopped")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_claude_child_request_is_withdrawn_when_its_execution_ends(self):
        steps = claude_child_approval("child-bash", behavior="deny")
        script = self.claude_script(
            steps[0], {"wait_for_file": "end"}, task("task_notification", status="completed"),
            {"touch": "ended"},
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                (self.root / "end").touch()
                await self.until(events, ApprovalResolved, request_id=request.request_id,
                                 reason="provider_withdrawn", agent_id=request.agent_id)
                await self.written("ended")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_child_request_waits_for_its_start_record(self):
        script = self.codex_script(
            child_turn("started"), *self.child_command("accept")[:1], child_spawned(),
            *self.child_command("accept")[1:],
            codex_command(101, threadId=LATE, turnId=LATE_TURN, command="touch late.txt",
                          cwd=str(self.workspace), environmentId="local", availableDecisions=["accept", "decline"]),
            codex_decision(101, "decline"), child_turn("completed", status="completed"), codex_completed(),
            {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, SessionNotice, reason="unsupported_request",
                                 method="item/commandExecution/requestApproval")
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_cancel_ends_only_the_child(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"),
            codex_command(100, threadId=CHILD, turnId=CHILD_TURN, command="touch child.txt",
                          cwd=str(self.workspace), environmentId="local",
                          availableDecisions=["accept", "cancel"]),
            codex_decision(100, "cancel"), child_turn("completed", status="interrupted"), codex_completed(),
            {"touch": "cancelled"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(request.request_id, "cancel"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("cancelled")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_child_that_ignores_the_stop_ends_the_session(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), codex_completed(), *interrupted(8, CHILD, CHILD_TURN),
        )
        async with self.client("codex", script, **STOP_LIMIT) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished, outcome="completed")
                stopped = await session.interrupt()
                self.assertEqual(stopped.outcome, "rejected")
                await self.terminal(events, "failed")

    @needs_debug_core
    async def test_claude_mode_change_stops_the_child_first(self):
        script = self.claude_script(
            {"touch": "parent-done"}, claude_control("interrupt", "stop-task-1"),
            native("claude.control_success", response={"request_id": "stop-task-1"}),
            task("task_updated", patch={"status": "killed"}),
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("parent-done")
                write_scenario(self.root / "claude.scenario.json",
                               claude_scenario(self.workspace, "plan", {"touch": "reopened"}),
                               "claude.observations.jsonl")
                await self.accepted(session.set_approval_mode("plan"))
                await self.written("reopened")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("claude")), 2)

    @needs_debug_core
    async def test_claude_policy_decides_child_requests_only_while_the_turn_is_open(self):
        script = claude_scenario(
            self.workspace, "manual", claude_input("First"), native("claude.system_init"),
            *started(),
            *claude_child_approval("during", **DENIAL), native("claude.result"),
            *claude_child_approval("after", **DENIAL), {"touch": "refused"},
            task("task_notification", status="completed"),
        )
        script["version"] = "2.1.347 (Claude Code)"
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        async with self.client("claude", script, **hooks) as client:
            async with await self.open(client, "claude", effort=None, session="ephemeral",
                                       approval_policy="auto_deny") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                self.assertIsNotNone(request.agent_id)
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("refused")
                await self.accepted(session.close())
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)

    @needs_debug_core
    async def test_claude_accepted_plan_ends_its_children_with_the_process(self):
        script = claude_scenario(
            self.workspace, "plan", claude_input("First"), native("claude.system_init"), *started(),
            *claude_approval("plan", "ExitPlanMode", {"plan": "Do it"}, behavior="deny", interrupt=True,
                             message="The user approved the plan. This turn ends; work continues in a new turn in ask."),
            native("claude.result_interrupted"),
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", approval_mode="plan") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                plan = await self.until(events, ApprovalRequest, approval_kind="plan_exit")
                resumed = claude_scenario(
                    self.workspace, "manual", claude_input("Resumed", CLAUDE_ID), native("claude.system_init"),
                    native("claude.result"), {"touch": "next-done"},
                )
                write_scenario(self.root / "claude.scenario.json", resumed, "claude.observations.jsonl")
                await self.accepted(session.reply(plan.request_id, "accept", next_mode="ask"))
                await self.until(events, TurnFinished, outcome="plan_accepted", next_mode="ask")
                await self.until(events, SessionState, approval_mode="ask")
                await asyncio.wait_for(self.accepted(session.send("Resumed")), 5)
                await asyncio.wait_for(self.until(events, TurnFinished, outcome="completed"), 5)
                await self.written("next-done")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
        controls = [record["received"]["request_id"] for record in observations(self.root, "claude")
                    if record.get("received", {}).get("type") == "control_request"]
        self.assertEqual([request for request in controls if request.startswith("stop-")], [])

    @needs_debug_core
    async def test_claude_refuses_child_plan_exits_and_never_an_unrecorded_agent(self):
        plan = claude_child_approval("plan", **DENIAL)
        plan[0]["send"]["request"].update(tool_name="ExitPlanMode", input={"plan": "Child plan"})
        unrecorded = claude_child_approval("workflow", behavior="allow", updatedInput=BASH)
        unrecorded[0]["send"]["request"]["agent_id"] = "workflow-1"
        script = claude_scenario(
            self.workspace, "plan", claude_input("First"), native("claude.system_init"),
            *started(), *plan, *unrecorded, native("claude.result"),
            task("task_notification", status="completed"), {"touch": "answered"},
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", approval_mode="plan") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, SessionNotice, reason="unsupported_request", method="can_use_tool")
                request = await self.until(events, ApprovalRequest)
                self.assertIsNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_claude_start_counts_for_the_turn_of_its_tool_call(self):
        call = {"type": "tool_use", "id": "toolu-1", "name": "Agent", "input": {}}
        late = task("task_started", task_type="local_agent", tool_use_id="toolu-1")
        shell = task("task_updated", task_id="shell-1", patch={"description": "shell"})
        script = claude_scenario(
            self.workspace, "manual", claude_input("First"), native("claude.system_init"),
            native("claude.assistant", message={"content": [call]}), native("claude.result"),
            captured_input("Second"), late, shell,
            *claude_child_approval("child", behavior="allow", updatedInput=BASH),
            task("task_notification", status="completed"),
            own_result(SECOND_RESULT), {"touch": "answered"},
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                first = await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Second"))
                request = await self.until(events, ApprovalRequest)
                self.assertEqual(request.turn_id, first.turn_id)
                self.assertIsNotNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_automatic_decisions_do_not_depend_on_the_negotiation(self):
        # Neither policy can grant this command; the core tests cover grants and revocation.
        for policy in ("auto_approve", "auto_deny"):
            with self.subTest(policy=policy):
                await self.compare_negotiations(policy)

    async def compare_negotiations(self, policy):
        def script():
            scenario = claude_scenario(
                self.workspace, "manual", claude_input("First"), native("claude.system_init"),
                *started(),
                *claude_child_approval("running", **DENIAL),
                task("task_notification", status="completed"),
                *claude_child_approval("ended", **DENIAL), native("claude.result"),
                *claude_child_approval("after", **DENIAL), {"touch": "decided"},
            )
            scenario["version"] = "2.1.347 (Claude Code)"
            return scenario

        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        outcomes = []
        for left_out in ((), ("agent_approvals",)):
            (self.root / "decided").unlink(missing_ok=True)
            with older_sdk_request(*left_out):
                async with self.client("claude", script(), **hooks) as client:
                    async with await self.open(client, "claude", effort=None, session="ephemeral",
                                               approval_policy=policy) as session:
                        events = session.events()
                        await self.accepted(session.send("First"))
                        seen = []
                        async for event in events:
                            if isinstance(event, (ApprovalRequest, ApprovalResolved)):
                                seen.append((event.kind, getattr(event, "decision", None),
                                             getattr(event, "reason", None)))
                            elif isinstance(event, TurnFinished):
                                break
                        await self.written("decided")
                        await self.accepted(session.close())
                        seen += [event.kind async for event in events
                                 if isinstance(event, (ApprovalRequest, ApprovalResolved))]
                        outcomes.append(seen)
        self.assertEqual(outcomes[0], outcomes[1])
        # The request after the end of its run is refused without a card.
        self.assertEqual(len(outcomes[0]), 2)

    @needs_debug_core
    async def test_codex_follow_ups_from_two_turns_and_a_sibling(self):
        def interacted(turn_id, **sender):
            return codex_notification("item/started", turnId=turn_id, **sender, item={
                "type": "subAgentActivity", "id": f"send-{turn_id}", "kind": "interacted",
                "agentThreadId": CHILD, "agentPath": "/root/child",
            })

        second = "00000000-0000-7000-8000-0000000000b3"
        third = "00000000-0000-7000-8000-0000000000b4"

        def asks(number, turn, decision):
            return [codex_command(number, threadId=CHILD, turnId=turn, command="touch child.txt",
                                  cwd=str(self.workspace), environmentId="local",
                                  availableDecisions=["accept", "decline"]),
                    codex_decision(number, decision)]

        script = self.codex_script(
            child_spawned(), child_turn("started"), child_spawned(LATE), child_turn("started", LATE, LATE_TURN),
            child_turn("completed", status="completed"), codex_completed(),
            *codex_turn(8, "Second", turn_id=second), interacted(second),
            interacted(LATE_TURN, threadId=LATE),
            # Messages of two turns start one execution under the first root.
            child_turn("started", turn=third), *asks(100, third, "accept"),
            # An ended execution stays ended, also after a later one.
            child_turn("started"), *asks(101, third, "accept"),
            # A completion that comes first leaves nothing to start.
            child_turn("completed", turn=CODEX_TURN, status="completed"),
            child_turn("started", turn=CODEX_TURN, root=second), *asks(102, CODEX_TURN, "decline"),
            child_turn("completed", turn=third, status="completed"),
            child_turn("completed", LATE, LATE_TURN, "completed"),
            codex_completed(turn_id=second), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                first = await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Second"))
                for _ in range(2):
                    request = await self.until(events, ApprovalRequest)
                    self.assertEqual(request.turn_id, first.turn_id)
                    await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_claude_nested_agent_waits_for_its_parent(self):
        nested = started("toolu-2", task_id="task-2", run_id="run-2", parent_task_id="task-1")
        asks = claude_child_approval("nested", behavior="allow", updatedInput=BASH)
        asks[0]["send"]["request"]["agent_id"] = "task-2"
        script = claude_scenario(
            self.workspace, "manual", claude_input("First"), native("claude.system_init"),
            *nested, *started(), *asks,
            task("task_notification", status="completed", task_id="task-2", run_id="run-2"),
            task("task_notification", status="completed"), native("claude.result"), {"touch": "answered"},
        )
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                self.assertIsNotNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    def child_asks(self, number=100, decision="accept", thread=CHILD, turn=CHILD_TURN):
        return [codex_command(number, threadId=thread, turnId=turn, command="touch child.txt",
                              cwd=str(self.workspace), environmentId="local",
                              availableDecisions=["accept", "decline"]),
                codex_decision(number, decision)]

    async def accept_the_card(self, script, then=None):
        """One card, which is accepted; `then` checks it."""
        late_stops(script)
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                if then:
                    then(request)
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    async def no_card(self, script, *notices):
        late_stops(script)
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                seen = []
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)
                    if isinstance(event, SessionNotice):
                        seen.append(event.reason)
                    if isinstance(event, TurnFinished):
                        break
                self.assertEqual(seen, list(notices))
                await self.ended(session, events)

    def codex_end(self, *steps):
        return [*steps, codex_completed(), {"touch": "answered"}]

    @needs_debug_core
    async def test_codex_nested_agent_of_a_sender_that_is_named_later(self):
        activity = {"type": "subAgentActivity", "id": "activity", "agentThreadId": LATE, "agentPath": "/root/child"}
        names_late = codex_notification("item/started", threadId=CHILD, turnId=CHILD_TURN,
                                        item={**activity, "kind": "started"})
        # A "completed" activity opens and ends nothing.
        completed = codex_notification("item/completed", threadId=CHILD, turnId=CHILD_TURN,
                                       item={**activity, "kind": "completed"})
        asks = self.child_asks(thread=LATE, turn=LATE_TURN)
        script = self.codex_script(*self.codex_end(
            child_turn("started"), names_late, child_turn("started", LATE, LATE_TURN), completed, asks[0],
            child_spawned(), asks[1],
        ))
        await self.accept_the_card(script, lambda request: self.assertIsNotNone(request.agent_id))

    @needs_debug_core
    async def test_codex_child_that_starts_before_the_turn_response(self):
        opened = codex_opened(self.workspace)
        start, response = codex_turn(7, "First")
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=False, mode="ask"), *codex_ready(self.workspace),
            start, child_turn("started"), response,
            *self.codex_end(child_spawned(), *self.child_asks()),
        )
        await self.accept_the_card(script)

    @needs_debug_core
    async def test_codex_waiting_file_card_shows_the_last_patch(self):
        def change(text):
            return [{"path": str(self.workspace / "child.txt"), "kind": {"type": "add"}, "diff": text}]

        place = {"threadId": CHILD, "turnId": CHILD_TURN}
        script = self.codex_script(*self.codex_end(
            native("codex.file_change_started", params={
                **place, "item": {"id": "patch-1", "changes": change("first\n")}}),
            child_turn("started"),
            native("codex.file_change_approval", id=100, params={**place, "itemId": "patch-1"}),
            codex_notification("item/fileChange/patchUpdated", **place, itemId="patch-1",
                               changes=change("second\n")),
            child_spawned(), codex_decision(100, "accept"),
        ))

        def shows_the_last(request):
            self.assertIn("second", str(request.action))
            self.assertNotIn("first", str(request.action))

        await self.accept_the_card(script, shows_the_last)

    @needs_debug_core
    async def test_codex_resolved_of_another_thread_leaves_the_request(self):
        asks = self.child_asks()
        script = self.codex_script(*self.codex_end(
            child_turn("started"), asks[0],
            codex_notification("serverRequest/resolved", threadId=LATE, requestId=100),
            child_spawned(), asks[1],
        ))
        await self.accept_the_card(script)

    @needs_debug_core
    async def test_codex_reused_id_ends_the_request_that_waits(self):
        command = self.child_asks(decision="decline")
        elicitation = [
            {"send": {"id": 100, "method": "mcpServer/elicitation/request",
                      "params": {"threadId": CHILD, "turnId": CHILD_TURN}}},
            expected({"id": 100, "result": {"action": "decline"}}, exact=True),
        ]
        for again, notices in ((command, ()), (elicitation, ("unsupported_request",))):
            with self.subTest(again=notices):
                (self.root / "answered").unlink(missing_ok=True)
                script = self.codex_script(*self.codex_end(
                    child_turn("started"), command[0], *again, child_spawned(),
                ))
                await self.no_card(script, *notices)

    @needs_debug_core
    async def test_codex_child_of_a_stopped_turn_is_refused_before_its_naming_record(self):
        second = "00000000-0000-7000-8000-0000000000b3"
        script = self.codex_script(
            {"touch": "held"}, *interrupted(8, CODEX_ID, CODEX_TURN), codex_completed("interrupted"),
            *codex_turn(9, "Second", turn_id=second), child_turn("started"),
            *interrupted(10, CHILD, CHILD_TURN), *self.child_asks(decision="decline"),
            child_turn("completed", status="interrupted"), codex_completed(turn_id=second), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.written("held")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.accepted(session.send("Second"))
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)
                    if isinstance(event, TurnFinished):
                        break
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_policy_refuses_a_child_at_once(self):
        opened = codex_opened(self.workspace)
        opened["thread"].update(ephemeral=True, path=None)
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *sessions.rpc("thread/start", 4, opened, ephemeral=True), *codex_ready(self.workspace),
            *codex_turn(7, "First"),
            # No record names the thread: nothing is waited for.
            *self.codex_end(child_turn("started"), *self.child_asks(decision="decline")),
        )
        script["version"] = "codex-cli 0.177.10"
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        late_stops(script)
        async with self.client("codex", script, **hooks) as client:
            async with await self.open(client, "codex", effort="low", session="ephemeral",
                                       approval_policy="auto_deny") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, SessionNotice, reason="unsupported_request",
                                 method="item/commandExecution/requestApproval")
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_full_access_child_that_is_named_after_its_request_fails(self):
        opened = codex_opened(self.workspace, mode="full_access")
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=False, mode="full_access"),
            *codex_ready(self.workspace), *codex_turn(7, "First"),
            child_turn("started"), self.child_asks()[0], child_spawned(), codex_decision(100, "decline"),
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", approval_mode="full_access",
                                       acknowledge_unrestricted=True) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                result = await self.terminal(events, "failed")
                self.assertEqual(result.error.code, "unsupported_setting")

    @needs_debug_core
    async def test_codex_mode_change_ends_the_runs_of_the_old_process(self):
        """A foreign thread stops counting after a while, but its run is still open."""
        script = self.codex_script(child_turn("started", root="unknown"), codex_completed(), {"touch": "first"})
        opened = codex_opened(self.workspace, resume=True)
        second = "00000000-0000-7000-8000-0000000000b3"
        reopened = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=True, mode="ask"), *codex_ready(self.workspace),
            *codex_loaded(codex_thread(self.workspace)), *codex_turn(8, "Second", turn_id=second),
            codex_completed(turn_id=second), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("first")
                # Longer than an unnamed thread counts as running.
                await asyncio.sleep(6)
                write_scenario(self.root / "codex.scenario.json", reopened, "codex.observations.jsonl")
                await self.accepted(session.set_approval_mode("ask"))
                await self.accepted(session.interrupt())
                await self.accepted(session.send("Second"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)
        self.assertEqual(len(self.session_launches("codex")), 2)

    @needs_debug_core
    async def test_codex_stop_waits_only_so_long_for_a_child_that_never_starts(self):
        script = self.codex_script(child_spawned(), codex_completed(), {"touch": "answered"})
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished, outcome="completed")
                await asyncio.wait_for(self.accepted(session.interrupt()), 15)
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_late_child_that_ignores_the_stop_of_its_turn_ends_the_session(self):
        script = self.codex_script(
            {"touch": "held"}, *interrupted(8, CODEX_ID, CODEX_TURN), codex_completed("interrupted"),
            # The stop is answered when this child appears.
            {"wait_for_file": "stopped"}, child_turn("started"), *interrupted(9, CHILD, CHILD_TURN),
            {"wait_for_file": "never"},
        )
        async with self.client("codex", script, **STOP_LIMIT) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.written("held")
                await self.accepted(session.interrupt())
                (self.root / "stopped").touch()
                # Well before the fake CLI gives up and exits.
                result = await asyncio.wait_for(self.terminal(events, "failed"), 5)
                self.assertEqual(result.error.code, "provider_error")

    async def queued_reply(self, provider, script, decision, reason):
        """Reply while the write is held, let the CLI end what was asked, resume."""
        gate = self.root / "gate"
        gate.mkdir()
        async with self.client(provider, script, **{WRITE_GATE: f"{provider}-approval-write:{gate}"}) as client:
            async with await self.open(client, provider) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                reply = asyncio.ensure_future(session.reply(request.request_id, decision))
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                (self.root / "queued").touch()
                if reason == "turn_ended":
                    await self.until(events, SessionNotice, reason="unsupported_request")
                    (gate / "resume").touch()
                await self.until(events, ApprovalResolved, reason=reason)
                (gate / "resume").touch()
                await reply
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_queued_allow_is_not_written_after_its_execution_ends(self):
        script = self.claude_turns(
            *started(), claude_child_approval("child", **ALLOW)[0], {"wait_for_file": "queued"},
            task("task_notification", status="completed"), {"wait_for_file": "gate/resume"},
            native("claude.result"),
        )
        await self.queued_reply("claude", script, "allow", "provider_withdrawn")

    @needs_debug_core
    async def test_codex_queued_accept_is_not_written_after_its_execution_ends(self):
        script = self.codex_script(*self.codex_end(
            child_spawned(), child_turn("started"), self.child_asks()[0], {"wait_for_file": "queued"},
            child_turn("completed", status="completed"), {"wait_for_file": "gate/resume"},
        ))
        await self.queued_reply("codex", script, "accept", "provider_withdrawn")

    @needs_debug_core
    async def test_claude_queued_allow_is_refused_after_its_turn_closed(self):
        ask = claude_approval("main", "Bash", BASH, **DENIAL)
        # Outside plan mode this is unsupported: its notice shows that the result was read.
        other = claude_approval("other", "ExitPlanMode", {"plan": "Plan"}, **DENIAL)
        script = self.claude_turns(
            ask[0], {"wait_for_file": "queued"}, native("claude.result"), other[0], ask[1], other[1],
        )
        await self.queued_reply("claude", script, "allow", "turn_ended")

    @needs_debug_core
    async def test_codex_queued_accept_is_declined_after_its_turn_closed(self):
        script = self.codex_script(
            codex_command(100, command="touch a.txt", cwd=str(self.workspace), environmentId="local",
                          availableDecisions=["accept", "decline"]),
            {"wait_for_file": "queued"}, codex_completed(),
            {"send": {"id": 101, "method": "item/unknown/request",
                      "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}},
            codex_decision(100, "decline"), expected({"id": 101}), {"touch": "answered"},
        )
        await self.queued_reply("codex", script, "accept", "turn_ended")

    @needs_debug_core
    async def test_codex_cancel_refuses_the_other_card_of_its_execution_without_more_records(self):
        def asks(number):
            return codex_command(number, threadId=CHILD, turnId=CHILD_TURN, command="touch child.txt",
                                 cwd=str(self.workspace), environmentId="local",
                                 availableDecisions=["accept", "cancel", "decline"])

        script = self.codex_script(
            child_spawned(), child_turn("started"), asks(100), asks(101), codex_decision(100, "cancel"),
            codex_decision(101, "decline"), codex_completed(), {"touch": "answered"},
        )
        late_stops(script)
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                first = await self.until(events, ApprovalRequest)
                second = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(first.request_id, "cancel"))
                await self.until(events, ApprovalResolved, reason="answered")
                await asyncio.wait_for(self.until(
                    events, ApprovalResolved, request_id=second.request_id, reason="turn_ended"), 5)
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_late_conflict_of_a_sender_refuses_the_card_of_its_child(self):
        second = "00000000-0000-7000-8000-0000000000b3"
        activity = {"type": "subAgentActivity", "id": "activity", "agentThreadId": LATE,
                    "agentPath": "/root/child", "kind": "started"}
        script = self.codex_script(
            child_spawned(), child_turn("started"),
            codex_notification("item/started", threadId=CHILD, turnId=CHILD_TURN, item=activity),
            child_turn("started", LATE, LATE_TURN), self.child_asks(thread=LATE, turn=LATE_TURN)[0],
            codex_completed(), *codex_turn(8, "Second", turn_id=second),
            # The same execution of the sender, now under another root.
            child_turn("started", root=second), codex_decision(100, "decline"),
            codex_completed(turn_id=second), {"touch": "answered"},
        )
        late_stops(script)
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                [card] = await self.cards_and_turn_end(events)
                await self.accepted(session.send("Second"))
                await self.until(events, ApprovalResolved, request_id=card.request_id, reason="turn_ended")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_unsupported_request_retires_the_waiting_one_of_its_id(self):
        waiting = claude_child_approval("same", "workflow-1", **ALLOW)[0]
        other = {"send": {"type": "control_request", "request_id": "same",
                          "request": {"subtype": "something_else"}}}
        script = self.claude_turns(
            waiting, other, expected(claude_response("same", DENIAL)), native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)
                    if isinstance(event, TurnFinished):
                        break
                await self.ended(session, events)

    def stopped_call_turns(self, announced, *steps):
        """A first turn with a spawning call, which Claude announces before the
        stop or only after it."""
        if announced:
            return self.claude_turns(agent_call(), *claude_interrupt(1), *steps)
        return self.stopped_turns(agent_call(), *steps)

    async def stop_call_turn(self, session, events, announced):
        if announced:
            # The call shows that the core has read the `init` before it.
            await self.until(events, ToolCall)
        else:
            # An interrupt before the write drops the prompt the CLI expects.
            await self.written("prompted")
        await self.accepted(session.interrupt())
        await self.until(events, TurnFinished)

    @needs_debug_core
    async def test_claude_late_child_that_ignores_the_stop_of_a_healthy_turn_ends_the_session(self):
        await self.late_child_ignores_the_stop(announced=False)

    @needs_debug_core
    async def test_claude_late_child_of_an_announced_call_that_ignores_the_stop_ends_the_session(self):
        await self.late_child_ignores_the_stop(announced=True)

    async def late_child_ignores_the_stop(self, *, announced):
        script = self.stopped_call_turns(
            announced,
            *self.second_turn(task("task_started", task_type="local_agent", tool_use_id="toolu-1")),
            claude_control("interrupt", "stop-task-1"), {"touch": "stop-asked"}, {"wait_for_file": "never"},
        )
        async with self.client("claude", script, **STOP_LIMIT) as client:
            session, events = await self.claude_session(client)
            async with session:
                await self.stop_call_turn(session, events, announced)
                await self.accepted(session.send("Second"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("stop-asked")
                result = await asyncio.wait_for(self.terminal(events, "failed"), 5)
                self.assertEqual((result.error.code, result.error.message),
                                 ("provider_error", "A provider control request timed out."))

    async def fails_over_a_limit(self, shown, held, *reads):
        """`shown` child cards, then `held` requests that a later verification
        holds back. The session fails; `reads` are the first frames the CLI reads."""
        def ask(number):
            return claude_child_approval(f"child-{number}", **DENIAL)

        requests = shown + held
        script = self.claude_turns(
            *started(), *(ask(number)[0] for number in range(shown)), native("claude.result"),
            {"wait_for_file": "go"}, native("claude.system_init"), {"wait_for_file": "held"},
            *(ask(number)[0] for number in range(shown, requests)), {"touch": "sent"},
            *reads, NEVER,
        )
        gate = self.root / "gate"
        gate.mkdir()
        (gate / "resume").touch()
        hooks = {WRITE_GATE: f"claude-store-attest:{gate}"}
        async with self.client("claude", script, **hooks) as client:
            session, events = await self.claude_session(client)
            async with session:
                if shown:
                    await self.cards_and_turn_end(events, shown)
                else:
                    await self.until(events, TurnFinished)
                (gate / "resume").unlink()
                (gate / "exited").unlink(missing_ok=True)
                (self.root / "go").touch()
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                (self.root / "held").touch()
                if await wait_for_path(self.root / "sent", sessions.BOUND):
                    await asyncio.sleep(0.5)
                (gate / "resume").touch()
                result = await self.terminal(events, "failed")
                self.assertEqual(result.error.code, "protocol_error")

    @needs_debug_core
    async def test_claude_requests_over_the_limit_get_an_answer_and_fail_the_session(self):
        # One more than the core keeps unshown: it is answered first.
        answer = expected({"type": "control_response", "response": {"request_id": "child-258"}})
        first = {**answer, "timeout_ms": 60_000}
        await self.fails_over_a_limit(0, 259, first)

    @needs_debug_core
    async def test_claude_failed_publication_fails_the_session_as_a_protocol_error(self):
        # 257 live cards are the limit; the sweep stops with requests left.
        await self.fails_over_a_limit(200, 100)

    @needs_debug_core
    async def test_codex_stop_refuses_many_waiting_requests_at_once(self):
        asks = [self.child_asks(number, "decline") for number in range(100, 130)]
        script = self.codex_script(
            child_turn("started"), *(ask[0] for ask in asks), codex_completed(), {"touch": "asked"},
            *(ask[1] for ask in asks), *interrupted(8, CHILD, CHILD_TURN),
            child_turn("completed", status="interrupted"), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                await self.written("asked")
                await self.accepted(session.interrupt())
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_failed_publication_refuses_every_request_left(self):
        def ask(number, thread=CHILD, turn=CHILD_TURN):
            return self.child_asks(number, "decline", thread, turn)[0]

        named = {"type": "subAgentActivity", "id": "activity", "agentThreadId": LATE,
                 "agentPath": "/root/child", "kind": "started"}
        script = self.codex_script(
            child_spawned(), child_turn("started"), *(ask(number) for number in range(240)),
            # More unread events than the writer holds would interrupt the turn
            # instead, so the rest waits until the app has the first cards.
            {"wait_for_file": "read"}, child_turn("started", LATE, LATE_TURN),
            *(ask(number, LATE, LATE_TURN) for number in range(240, 270)),
            codex_notification("item/started", turnId=CODEX_TURN, item=named),
            # 257 cards are the limit: the 18th of the late child fails.
            NEVER,
        )
        async with self.client("codex", script, **self.log_writes()) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                for _ in range(240):
                    await self.until(events, ApprovalRequest)
                (self.root / "read").touch()
                result = await self.terminal(events, "failed")
                self.assertEqual(result.error.code, "protocol_error")
        self.assertEqual(self.written_answers(), [(number, {"decision": "decline"}) for number in range(257, 270)])

    @needs_debug_core
    async def test_codex_failing_session_never_writes_a_queued_allow(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), self.child_asks()[0],
            # One that still waits, so the failing session waits for its refusal.
            child_turn("started", LATE, LATE_TURN), self.child_asks(101, thread=LATE, turn=LATE_TURN)[0],
            {"wait_for_file": "queued"},
            # A record without its turn fails the session.
            {"send": {"method": "turn/started", "params": {"threadId": CHILD}}}, NEVER,
        )
        gate = self.root / "gate"
        gate.mkdir()
        hooks = {WRITE_GATE: f"codex-approval-write:{gate}", **self.log_writes()}
        async with self.client("codex", script, **hooks) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                reply = asyncio.ensure_future(session.reply(request.request_id, "accept"))
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                (self.root / "queued").touch()
                self.assertTrue(await wait_for_path(gate / "abandoned", sessions.BOUND))
                (gate / "resume").touch()
                await self.terminal(events, "failed")
                await reply
        self.assertEqual(self.written_answers(), [(100, {"decision": "decline"}), (101, {"decision": "decline"})])

    def log_writes(self):
        """The core logs what it writes: a CLI it ends right after may not have recorded it."""
        return {sessions.HOOK_PREFIX + "WRITTEN_FRAMES": str(self.root / "written")}

    def written_answers(self):
        """Every answer the core wrote to the CLI, sorted by request ID."""
        frames = map(json.loads, (self.root / "written").read_text("utf-8").splitlines())
        answers = [(frame["id"], frame["result"]) for frame in frames if "result" in frame]
        return sorted(answers, key=lambda answer: answer[0])

    async def held_send(self, *steps, closes_running=False):
        """A Codex chat whose second send waits at its store check while
        `steps` run, with the gate and the pending send."""
        script = self.codex_script(codex_completed(), {"wait_for_file": "go"}, *steps)
        if closes_running:
            late_stops(script)
        gate = self.root / "gate"
        gate.mkdir()
        (gate / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"store-send:{gate}"}
        async with self.client("codex", script, **hooks) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, TurnFinished)
                (gate / "resume").unlink()
                (gate / "exited").unlink()
                second = asyncio.ensure_future(session.send("Second"))
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                (self.root / "go").touch()
                yield session, events, gate, second

    @needs_debug_core
    async def test_codex_failed_store_check_refuses_the_waiting_request(self):
        unsupported = {"send": {"id": 101, "method": "item/unknown/request",
                                "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}}
        steps = (child_turn("started", LATE, LATE_TURN), self.child_asks(thread=LATE, turn=LATE_TURN)[0],
                 unsupported, expected({"id": 101}), codex_decision(100, "decline"), NEVER)
        async with asynccontextmanager(self.held_send)(*steps) as (session, events, gate, second):
            await self.notice_of(events, "item/unknown/request")
            # The store the CLI reported is another directory now.
            self.home.rename(self.root / "moved-home")
            self.home.mkdir()
            (gate / "resume").touch()
            result = await self.terminal(events, "failed")
            self.assertEqual(result.error.code, "core_error")
            await second
        self.assertIn({"decision": "decline"}, [
            entry["received"].get("result") for entry in observations(self.root) if "received" in entry])

    @needs_debug_core
    async def test_codex_request_waiting_for_its_record_is_decided_while_a_send_is_prepared(self):
        steps = (child_turn("started", LATE, LATE_TURN), self.child_asks(thread=LATE, turn=LATE_TURN)[0],
                 codex_decision(100, "decline"), *codex_turn(8, "Second", turn_id=LATE_TURN),
                 codex_completed(turn_id=LATE_TURN), {"touch": "answered"})
        held = asynccontextmanager(self.held_send)(*steps, closes_running=True)
        async with held as (session, events, gate, second):
            await asyncio.wait_for(
                self.notice_of(events, "item/commandExecution/requestApproval"), 15)
            (gate / "resume").touch()
            await self.accepted(second)
            await self.until(events, TurnFinished)
            await self.ended(session, events)

    async def notice_of(self, events, method):
        """Skip to the notice of this method: others can come first."""
        async for event in events:
            if isinstance(event, SessionNotice) and event.method == method:
                return event
        self.fail(f"no notice for {method}")

    def stopped_before_its_id(self, *steps):
        """A child outlives turn 1; turn 2 is stopped before the CLI named it."""
        return self.codex_script(
            child_spawned(), child_turn("started"), codex_completed(),
            codex_turn(8, "Second", turn_id=LATE_TURN)[0], {"touch": "second-read"}, *steps,
        )

    async def stop_second_turn(self, client):
        session = await self.open(client, "codex")
        events = session.events()
        await self.accepted(session.send("First"))
        await self.until(events, TurnFinished)
        await self.accepted(session.send("Second"))
        # Before that, a stop ends the send and no turn starts at all.
        await self.written("second-read")
        return session, events, asyncio.ensure_future(session.interrupt())

    @needs_debug_core
    async def test_codex_child_is_interrupted_after_the_turn_that_got_its_id_late(self):
        script = self.stopped_before_its_id(
            {"wait_for_file": "go"}, codex_turn(8, "Second", turn_id=LATE_TURN)[1],
            *interrupted(9, CODEX_ID, LATE_TURN), *interrupted(10, CHILD, CHILD_TURN),
            codex_completed("interrupted", LATE_TURN),
            child_turn("completed", status="interrupted"), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            session, events, stopped = await self.stop_second_turn(client)
            async with session:
                # The stop reaches the core before the CLI names the turn.
                await asyncio.sleep(0.5)
                (self.root / "go").touch()
                await self.accepted(stopped)
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_turn_that_never_gets_an_id_ends_with_its_start_limit(self):
        script = self.stopped_before_its_id(NEVER)
        hooks = {CONTROL_TIMEOUT_HOOK: "codex-turn-start:2000"}
        async with self.client("codex", script, **hooks) as client:
            session, events, stopped = await self.stop_second_turn(client)
            async with session:
                result = await asyncio.wait_for(self.terminal(events, "failed"), 15)
                self.assertEqual(result.error.code, "provider_error")
                await stopped
        self.assertNotIn("turn/interrupt", [
            entry["received"].get("method") for entry in observations(self.root) if "received" in entry])

    async def claude_session(self, client, **options):
        session = await self.open(client, "claude", **options)
        events = session.events()
        await self.accepted(session.send("First"))
        return session, events

    async def ended(self, session, events):
        await self.written("answered")
        await self.accepted(session.close())
        await self.terminal(events, "closed", error=None)

    def claude_turns(self, *steps, opening=(native("claude.system_init"),)):
        return claude_scenario(
            self.workspace, "manual", captured_input("First", "default"), {"touch": "prompted"}, *opening, *steps,
            {"touch": "answered"},
        )

    def stopped_turns(self, *steps):
        """The first turn is stopped before its `init`, so the stop is written again."""
        opening = (*claude_interrupt(1), native("claude.system_init"), *claude_interrupt(1, again=1))
        return self.claude_turns(*steps, opening=opening)

    @needs_debug_core
    async def test_claude_start_without_a_recorded_call_serves_no_turn(self):
        script = self.claude_turns(
            task("task_started", task_type="local_agent"), *claude_child_approval("child", **ALLOW),
            task("task_notification", status="completed"), own_result(),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertEqual((request.turn_id, request.agent_id is None), ("t0", False))
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_nested_start_keeps_the_turn_of_its_call(self):
        nested_call = agent_call("toolu-2", agent_id="task-1", parent_tool_use_id="toolu-1")
        script = self.claude_turns(
            *started(), nested_call, native("claude.result"), *named_input("Second"),
            task("task_notification", status="completed"),
            # The parent works for the second turn before the child's start arrives.
            *started("toolu-3", run_id="run-3"),
            task("task_started", task_type="local_agent", task_id="task-2", run_id="run-2",
                 tool_use_id="toolu-2", parent_task_id="task-1"),
            *claude_child_approval("child", "task-2", **ALLOW),
            native("claude.result", uuid=SECOND_RESULT, user_message_uuid={"$var": "prompt"}),
        )
        late_stops(script)
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                first = await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Second"))
                request = await self.until(events, ApprovalRequest)
                self.assertEqual(request.turn_id, first.turn_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_waiting_request_never_passes_as_unrecorded_once_its_start_arrived(self):
        script = self.claude_turns(
            task("task_started", task_type="local_agent", tool_use_id="missing"),
            *claude_child_approval("child", **ALLOW)[:1], own_result(),
            *claude_child_approval("child", **ALLOW)[1:],
        )
        late_stops(script)
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertEqual((request.turn_id, request.agent_id is None), ("t0", False))
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_recycled_request_id_replaces_a_waiting_request(self):
        later = claude_approval("same", "Bash", BASH, **ALLOW)
        script = self.claude_turns(
            claude_child_approval("same", behavior="deny")[0], *later, *started(),
            task("task_notification", status="completed"), native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertIsNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.written("answered")
                await self.accepted(session.close())
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)

    @needs_debug_core
    async def test_claude_child_is_shown_without_the_start_of_its_parent(self):
        """A parent named by its call or by its task, whose start never comes."""
        nested = (
            agent_call(), agent_call("toolu-2", parent_tool_use_id="toolu-1"),
            task("task_started", task_type="local_agent", task_id="task-2", run_id="run-2",
                 tool_use_id="toolu-2"),
        )
        for starts, agent in ((nested, "task-2"), (started(parent_task_id="ghost"), "task-1")):
            with self.subTest(agent=agent):
                script = self.claude_turns(
                    *starts, *claude_child_approval("child", agent, **ALLOW), native("claude.result"),
                )
                late_stops(script)
                async with self.client("claude", script) as client:
                    session, events = await self.claude_session(client)
                    async with session:
                        request = await asyncio.wait_for(self.until(events, ApprovalRequest), 3)
                        self.assertIsNotNone(request.agent_id)
                        await self.accepted(session.reply(request.request_id, "allow"))
                        await self.until(events, TurnFinished, outcome="completed")
                        await self.ended(session, events)

    @needs_debug_core
    async def test_claude_policy_never_decides_for_a_child_of_an_ended_turn(self):
        script = self.claude_turns(
            *started(), native("claude.result"), captured_input("Second"),
            *claude_child_approval("old", **DENIAL), own_result(SECOND_RESULT),
        )
        script["version"] = "2.1.347 (Claude Code)"
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        late_stops(script)
        async with self.client("claude", script, **hooks) as client:
            session, events = await self.claude_session(
                client, effort=None, session="ephemeral", approval_policy="auto_deny")
            async with session:
                await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Second"))
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)
                    if isinstance(event, TurnFinished):
                        break
                await self.ended(session, events)

    async def stop_unplaced_child(self, *before, **after):
        """A known agent whose start names no user turn, and a stop that it ignores."""
        script = self.codex_script(child_spawned(), child_turn("started", root="unknown"), *before)
        async with self.client("codex", script, **STOP_LIMIT) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await after["ready"](events)
                stopped = await session.interrupt()
                self.assertEqual(stopped.outcome, "rejected")
                await self.terminal(events, "failed")

    @needs_debug_core
    async def test_codex_idle_stop_supervises_an_unplaced_child(self):
        await self.stop_unplaced_child(
            codex_completed(), *interrupted(8, CHILD, CHILD_TURN),
            ready=lambda events: self.until(events, TurnFinished))

    @needs_debug_core
    async def test_codex_turn_stop_supervises_an_unplaced_child(self):
        await self.stop_unplaced_child(
            {"touch": "held"}, *interrupted(8, CODEX_ID, CODEX_TURN), codex_completed("interrupted"),
            *interrupted(9, CHILD, CHILD_TURN), ready=lambda events: self.written("held"))

    @needs_debug_core
    async def test_codex_stop_reaches_a_child_whose_start_record_expired(self):
        script = self.codex_script(
            child_spawned(), child_turn("started", root="unknown"), codex_completed(),
            *interrupted(8, CHILD, CHILD_TURN), child_turn("completed", status="interrupted"),
            {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, SessionNotice, reason="unsupported_request", method="turn/started")
                await self.accepted(session.interrupt())
                await self.ended(session, events)

    @needs_debug_core
    async def test_codex_collaboration_tool_call_spawns_a_child(self):
        spawn = codex_notification("item/completed", turnId=CODEX_TURN, item={
            "type": "collabAgentToolCall", "id": "call-1", "tool": "spawnAgent", "status": "completed",
            "senderThreadId": CODEX_ID, "receiverThreadIds": [CHILD],
        })
        script = self.codex_script(
            spawn, child_turn("started"), *self.child_command("accept"),
            child_turn("completed", status="completed"), codex_completed(), {"touch": "answered"},
        )
        await self.answer_one_child_request(script)

    async def answer_one_child_request(self, script):
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                request = await self.until(events, ApprovalRequest)
                self.assertIsNotNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_many_agents_and_repeated_starts(self):
        def agent(number):
            return f"00000000-0000-7000-8000-{number:012x}", f"00000000-0000-7000-8001-{number:012x}"

        steps = []
        for number in range(1100):
            thread, turn = agent(number)
            steps += [child_spawned(thread), child_turn("started", thread, turn),
                      child_turn("completed", thread, turn, "completed")]
        thread, turn = agent(1099)
        # A repeated start of a retired execution revives nothing.
        steps += [child_spawned(thread), child_turn("started", thread, turn),
                  codex_command(99, threadId=thread, turnId=turn, command="touch old.txt",
                                cwd=str(self.workspace), environmentId="local",
                                availableDecisions=["accept", "decline"]),
                  codex_decision(99, "decline"),
                  child_spawned(), child_turn("started"), *self.child_command("accept"),
                  child_turn("completed", status="completed"), codex_completed(), {"touch": "answered"}]
        await self.answer_one_child_request(self.codex_script(*steps))

    @needs_debug_core
    async def test_codex_resumed_chat_tracks_only_agents_it_hears_of(self):
        opened = codex_opened(self.workspace, resume=True)
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=True, mode="ask"), *codex_ready(self.workspace),
            *codex_loaded(codex_thread(self.workspace)), *codex_turn(8, "First"),
            codex_command(101, threadId=LATE, turnId=LATE_TURN, command="touch earlier.txt",
                          cwd=str(self.workspace), environmentId="local",
                          availableDecisions=["accept", "decline"]),
            codex_decision(101, "decline"),
            child_spawned(), child_turn("started"), *self.child_command("accept"),
            child_turn("completed", status="completed"), codex_completed(), {"touch": "answered"},
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", resume_session_id=CODEX_ID) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.until(events, SessionNotice, reason="unsupported_request")
                request = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_child_reply_while_the_next_turn_is_prepared(self):
        script = self.codex_script(
            child_spawned(), child_turn("started"), codex_completed(),
            *self.child_command("accept"), {"touch": "replied"},
            *codex_turn(8, "Second", turn_id=LATE_TURN), child_turn("completed", status="completed"),
            codex_completed(turn_id=LATE_TURN), {"touch": "answered"},
        )
        gate = self.root / "gate"
        gate.mkdir()
        (gate / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"store-send:{gate}"}
        async with self.client("codex", script, **hooks) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                [request] = await self.cards_and_turn_end(events)
                (gate / "resume").unlink()
                (gate / "exited").unlink()
                second = asyncio.ensure_future(session.send("Second"))
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                await self.accepted(session.reply(request.request_id, "accept"))
                await self.written("replied")
                (gate / "resume").touch()
                await self.accepted(second)
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("answered")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)

    @needs_debug_core
    async def test_codex_child_request_in_full_access_fails_like_the_parents(self):
        opened = codex_opened(self.workspace, mode="full_access")
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=False, mode="full_access"),
            *codex_ready(self.workspace), *codex_turn(7, "First"),
            child_spawned(), child_turn("started"), *self.child_command("decline"),
        )
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", approval_mode="full_access",
                                       acknowledge_unrestricted=True) as session:
                events = session.events()
                await self.accepted(session.send("First"))
                result = await self.terminal(events, "failed")
                self.assertEqual(result.error.code, "unsupported_setting")

    @asynccontextmanager
    async def policy_session(self, script, policy):
        """A Claude session whose driver decides by an automatic policy."""
        script["version"] = "2.1.347 (Claude Code)"
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        async with self.client("claude", script, **hooks) as client:
            session, events = await self.claude_session(
                client, effort=None, session="ephemeral", approval_policy=policy)
            async with session:
                yield session, events

    async def still_waiting(self, events, kind, seconds):
        """The next event of a kind, which must not come within `seconds`.

        A cancelled read would end the stream, so the task stays for the caller.
        """
        waiting = asyncio.ensure_future(self.until(events, kind))
        done, _ = await asyncio.wait({waiting}, timeout=seconds)
        self.assertFalse(done)
        return waiting

    async def refused_by_policy(self, script, second=True):
        """No card ever appears, and every request of the script is refused."""
        late_stops(script)
        async with self.policy_session(script, "auto_approve") as (session, events):
            turns = 0
            async for event in events:
                self.assertNotIsInstance(event, ApprovalRequest)
                if isinstance(event, TurnFinished):
                    turns += 1
                    if turns > 1 or not second:
                        break
                    await self.accepted(session.send("Second"))
            await self.ended(session, events)

    def second_turn(self, *steps):
        return [native("claude.result"), captured_input("Second"), *steps, own_result(SECOND_RESULT)]

    @needs_debug_core
    async def test_claude_policy_waits_for_the_call_of_a_start_and_never_guesses_a_turn(self):
        script = self.claude_turns(native("claude.result"), *self.second_turn(
            task("task_started", task_type="local_agent", tool_use_id="missing"),
            *claude_child_approval("child", **DENIAL))[1:])
        await self.refused_by_policy(script)

    @needs_debug_core
    async def test_claude_policy_never_decides_for_a_nested_agent_of_two_turns(self):
        script = self.claude_turns(
            *started(), native("claude.result"), *named_input("Second"),
            task("task_notification", status="completed"), *started("toolu-3", run_id="run-3"),
            agent_call("toolu-2", agent_id="task-1", parent_tool_use_id="toolu-1"),
            task("task_started", task_type="local_agent", task_id="task-2", run_id="run-2",
                 tool_use_id="toolu-2", parent_task_id="task-1"),
            *claude_child_approval("child", "task-2", **DENIAL),
            native("claude.result", uuid=SECOND_RESULT, user_message_uuid={"$var": "prompt"}),
        )
        await self.refused_by_policy(script)

    @needs_debug_core
    async def test_claude_request_of_a_run_that_ends_before_it_is_placed_is_not_shown(self):
        script = self.claude_turns(
            task("task_started", task_type="local_agent", tool_use_id="missing"),
            claude_child_approval("child", behavior="deny")[0], task("task_notification", status="completed"),
            own_result(),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                async for event in events:
                    self.assertNotIsInstance(event, ApprovalRequest)
                    if isinstance(event, TurnFinished):
                        break
                await self.ended(session, events)

    async def after_reattestation(self, *record, **reply):
        """A request arrives while a later `init` is verified, then `record`."""
        script = self.claude_turns(
            *started(), native("claude.result"), {"wait_for_file": "go"}, native("claude.system_init"),
            {"wait_for_file": "held"}, claude_child_approval("child", behavior="deny")[0], *record,
            {"wait_for_file": "never"},
        )
        script["session"]["script"].pop()
        gate = self.root / "gate"
        gate.mkdir(exist_ok=True)
        (gate / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"claude-store-attest:{gate}"}
        async with self.client("claude", script, **hooks) as client:
            session, events = await self.claude_session(client)
            async with session:
                await self.until(events, TurnFinished)
                (gate / "resume").unlink()
                (gate / "exited").unlink(missing_ok=True)
                (self.root / "go").touch()
                self.assertTrue(await wait_for_path(gate / "exited", 5))
                (self.root / "held").touch()
                await self.written("sent")
                await asyncio.sleep(0.5)
                (gate / "resume").touch()
                (await self.still_waiting(events, ApprovalRequest, 2)).cancel()

    @needs_debug_core
    async def test_claude_end_during_a_later_verification_shows_nothing(self):
        await self.after_reattestation(task("task_notification", status="completed"), {"touch": "sent"})

    @needs_debug_core
    async def test_claude_cancel_during_a_later_verification_shows_nothing(self):
        await self.after_reattestation(
            {"send": {"type": "control_cancel_request", "request_id": "child"}}, {"touch": "sent"})

    @needs_debug_core
    async def test_claude_later_verification_keeps_the_card_and_holds_the_waiting_request(self):
        first = claude_child_approval("first", **ALLOW)
        second = claude_child_approval("second", **ALLOW)
        script = self.claude_turns(
            *started(), first[0], native("claude.result"), {"wait_for_file": "go"},
            native("claude.system_init"), {"wait_for_file": "held"}, second[0], {"touch": "sent"},
            first[1], second[1],
        )
        gate = self.root / "gate"
        gate.mkdir()
        (gate / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"claude-store-attest:{gate}"}
        late_stops(script)
        async with self.client("claude", script, **hooks) as client:
            session, events = await self.claude_session(client)
            async with session:
                [card] = await self.cards_and_turn_end(events)
                (gate / "resume").unlink()
                (gate / "exited").unlink(missing_ok=True)
                (self.root / "go").touch()
                self.assertTrue(await wait_for_path(gate / "exited", 5))
                (self.root / "held").touch()
                await self.written("sent")
                await self.accepted(session.reply(card.request_id, "allow"))
                await self.until(events, ApprovalResolved, reason="answered")
                (gate / "resume").touch()
                waiting = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(waiting.request_id, "allow"))
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_start_without_a_call_after_a_stop_leaves_the_next_turn_alone(self):
        script = self.stopped_turns(*self.second_turn(task("task_started", task_type="local_agent")))
        late_stops(script)
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                # An interrupt before the write drops the prompt the CLI expects.
                await self.written("prompted")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished)
                await self.accepted(session.send("Second"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_stopped_agent_is_interrupted_after_the_healthy_turn(self):
        await self.stopped_agent_after_the_healthy_turn(announced=False)

    @needs_debug_core
    async def test_claude_stopped_agent_of_an_announced_call_is_interrupted_after_the_healthy_turn(self):
        await self.stopped_agent_after_the_healthy_turn(announced=True)

    async def stopped_agent_after_the_healthy_turn(self, *, announced):
        script = self.stopped_call_turns(
            announced,
            *self.second_turn(task("task_started", task_type="local_agent", tool_use_id="toolu-1")),
            claude_control("interrupt", "stop-task-1"),
            native("claude.control_success", response={"request_id": "stop-task-1"}),
            {"wait_for_file": "killed"}, task("task_updated", patch={"status": "killed"}),
            captured_input("Third"), own_result("00000000-0000-4000-8000-000000000010"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                await self.stop_call_turn(session, events, announced)
                await self.accepted(session.send("Second"))
                await self.until(events, TurnFinished, outcome="completed")
                third = asyncio.ensure_future(self.accepted(session.send("Third")))
                done, _ = await asyncio.wait({third}, timeout=1)
                self.assertFalse(done)
                (self.root / "killed").touch()
                await third
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_turn_end_shows_and_closes_a_waiting_request_in_order(self):
        steps = claude_child_approval("child", "workflow-1", **DENIAL)
        script = self.claude_turns({"wait_for_file": "verified"}, steps[0], native("claude.result"), steps[1])
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                # A turn that ends before its session is verified shows nothing.
                async for event in events:
                    if isinstance(event, SessionState) and event.state == "attested":
                        break
                (self.root / "verified").touch()
                seen = []
                reply = None
                async for event in events:
                    if isinstance(event, ApprovalRequest):
                        # Queued against the turn end: it must not be written.
                        reply = asyncio.ensure_future(session.reply(event.request_id, "allow"))
                    if isinstance(event, (ApprovalRequest, ApprovalResolved, TurnFinished)):
                        seen.append((event.kind, getattr(event, "reason", None)))
                    if isinstance(event, TurnFinished):
                        break
                await reply
                self.assertEqual([("approval_request", None), ("approval_resolved", "turn_ended"),
                                  ("turn_finished", None)], seen)
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_agent_that_is_never_recorded_waits_only_once(self):
        script = self.claude_turns(
            *claude_child_approval("one", "workflow-1", **ALLOW),
            *claude_child_approval("two", "workflow-1", **ALLOW), native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                first = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(first.request_id, "allow"))
                second = await asyncio.wait_for(self.until(events, ApprovalRequest), 3)
                await self.accepted(session.reply(second.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    def ended_run(self, *asks):
        """An agent whose end arrives before its start, then its request."""
        return self.claude_turns(
            agent_call(), task("task_notification", status="completed"),
            task("task_started", task_type="local_agent", tool_use_id="toolu-1"), *asks,
            native("claude.result"),
        )

    @needs_debug_core
    async def test_claude_end_before_start_leaves_a_person_an_unrecorded_request(self):
        script = self.ended_run(*claude_child_approval("child", **ALLOW))
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await (await self.still_waiting(events, ApprovalRequest, 2))
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_end_before_start_is_refused_by_a_policy_with_a_notice(self):
        script = self.ended_run(*claude_child_approval("child", **DENIAL))
        async with self.policy_session(script, "auto_approve") as (session, events):
            await self.until(events, SessionNotice, **NOTICE)
            await self.until(events, TurnFinished, outcome="completed")
            await self.ended(session, events)

    async def card_of_a_resumed_agent_stays(self, repeated):
        card = claude_child_approval("card", **ALLOW)
        script = self.claude_turns(
            *started(), task("task_notification", status="completed"),
            *started("toolu-3", run_id="run-3"), card[0], repeated, {"wait_for_file": "reply"},
            card[1], native("claude.result"),
        )
        late_stops(script)
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                resolved = await self.still_waiting(events, ApprovalResolved, 1)
                (self.root / "reply").touch()
                await self.accepted(session.reply(request.request_id, "allow"))
                self.assertEqual((await resolved).reason, "answered")
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_delayed_start_of_an_ended_run_leaves_the_resumed_one(self):
        await self.card_of_a_resumed_agent_stays(
            task("task_started", task_type="local_agent", tool_use_id="toolu-1"))

    @needs_debug_core
    async def test_claude_repeated_end_leaves_the_resumed_run(self):
        await self.card_of_a_resumed_agent_stays(task("task_notification", status="completed"))
