"""Approvals and stops of sub-agents, with the real adapters and native fakes."""

import asyncio
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import fake_cli, needs_debug_core
from _scenarios import wait_for_path, write_scenario
from agent_subprocess import (
    ApprovalRequest, ApprovalResolved, SessionNotice, TurnFinished, _core, _protocol_tables, _run_rules,
)
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, CONTROL_TIMEOUT_HOOK, DENIAL, claude_approval, claude_control, claude_input,
    claude_scenario, codex_command, codex_completed, codex_config, codex_decision, codex_loaded, codex_notification,
    codex_open, codex_opened, codex_preflight, codex_ready, codex_scenario, codex_thread, codex_turn, expected, native,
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


ALLOW = {"behavior": "allow", "updatedInput": BASH}
SECOND_RESULT = "00000000-0000-4000-8000-000000000009"


class SubAgentSessionTest(sessions.NativeSessionCase):
    def codex_script(self, *steps):
        opened = codex_opened(self.workspace)
        return codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=False, mode="ask"), *codex_ready(self.workspace),
            *codex_turn(7, "First"), *steps,
        )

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
                finished = await self.until(events, TurnFinished, outcome="completed")
                request = await self.until(events, ApprovalRequest, turn_id=finished.turn_id)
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
        with patch.object(_core, "AGENT_APPROVALS_FEATURE", "absent"):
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
                finished = await self.until(events, TurnFinished, outcome="completed")
                request = await self.until(events, ApprovalRequest, turn_id=finished.turn_id)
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
        async with self.client("codex", script, **{CONTROL_TIMEOUT_HOOK: "1"}) as client:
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
        row = ("interactive", "claude", _run_rules.host_os(), "ask", "ephemeral", "auto_deny")
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        with patch.object(_protocol_tables, "POLICY_EVIDENCE", (row,)):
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
            claude_input("Second", CLAUDE_ID), late, shell,
            *claude_child_approval("child", behavior="allow", updatedInput=BASH),
            task("task_notification", status="completed"),
            native("claude.result", uuid="00000000-0000-4000-8000-000000000009"), {"touch": "answered"},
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

        row = ("interactive", "claude", _run_rules.host_os(), "ask", "ephemeral", policy)
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        outcomes = []
        for negotiated in ("agent_approvals", "absent"):
            (self.root / "decided").unlink(missing_ok=True)
            with patch.object(_protocol_tables, "POLICY_EVIDENCE", (row,)), \
                    patch.object(_core, "AGENT_APPROVALS_FEATURE", negotiated):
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
        self.assertEqual(len(outcomes[0]), 4)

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

    async def claude_session(self, client, **options):
        session = await self.open(client, "claude", **options)
        events = session.events()
        await self.accepted(session.send("First"))
        return session, events

    async def ended(self, session, events):
        await self.written("answered")
        await self.accepted(session.close())
        await self.terminal(events, "closed", error=None)

    def claude_turns(self, *steps):
        return claude_scenario(
            self.workspace, "manual", claude_input("First"), native("claude.system_init"), *steps,
            {"touch": "answered"},
        )

    @needs_debug_core
    async def test_claude_start_without_a_recorded_call_serves_no_turn(self):
        script = self.claude_turns(
            task("task_started", task_type="local_agent"), *claude_child_approval("child", **ALLOW),
            task("task_notification", status="completed"), native("claude.result"),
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
            *started(), nested_call, native("claude.result"), claude_input("Second", CLAUDE_ID),
            task("task_notification", status="completed"),
            # The parent works for the second turn before the child's start arrives.
            *started("toolu-3", run_id="run-3"),
            task("task_started", task_type="local_agent", task_id="task-2", run_id="run-2",
                 tool_use_id="toolu-2", parent_task_id="task-1"),
            *claude_child_approval("child", "task-2", **ALLOW),
            native("claude.result", uuid=SECOND_RESULT),
        )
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
            *claude_child_approval("child", **ALLOW)[:1], native("claude.result"),
            *claude_child_approval("child", **ALLOW)[1:],
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertEqual((request.turn_id, request.agent_id is None), ("t0", False))
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_agent_that_ends_before_it_is_placed_keeps_its_request(self):
        script = self.claude_turns(
            task("task_started", task_type="local_agent", tool_use_id="missing"),
            claude_child_approval("child", behavior="deny")[0], task("task_notification", status="completed"),
            native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertIsNotNone(request.agent_id)
                await self.until(events, ApprovalResolved, reason="provider_withdrawn")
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
    async def test_claude_child_waits_for_a_parent_named_by_its_call(self):
        nested_call = agent_call("toolu-2", parent_tool_use_id="toolu-1")
        script = self.claude_turns(
            agent_call(), nested_call,
            task("task_started", task_type="local_agent", task_id="task-2", run_id="run-2",
                 tool_use_id="toolu-2"),
            *claude_child_approval("child", "task-2", **ALLOW)[:1], {"wait_for_file": "parent"},
            task("task_started", task_type="local_agent", tool_use_id="toolu-1"),
            *claude_child_approval("child", "task-2", **ALLOW)[1:], native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                asked = asyncio.ensure_future(self.until(events, ApprovalRequest))
                done, _ = await asyncio.wait({asked}, timeout=1)
                self.assertFalse(done)
                (self.root / "parent").touch()
                request = await asked
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_child_of_a_parent_that_never_appears_is_shown_after_the_wait(self):
        script = self.claude_turns(
            *started(parent_task_id="ghost"), *claude_child_approval("child", **ALLOW), native("claude.result"),
        )
        async with self.client("claude", script) as client:
            session, events = await self.claude_session(client)
            async with session:
                request = await self.until(events, ApprovalRequest)
                self.assertIsNotNone(request.agent_id)
                await self.accepted(session.reply(request.request_id, "allow"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.ended(session, events)

    @needs_debug_core
    async def test_claude_policy_never_decides_for_a_child_of_an_ended_turn(self):
        script = self.claude_turns(
            *started(), native("claude.result"), claude_input("Second", CLAUDE_ID),
            *claude_child_approval("old", **DENIAL), native("claude.result", uuid=SECOND_RESULT),
        )
        script["version"] = "2.1.347 (Claude Code)"
        row = ("interactive", "claude", _run_rules.host_os(), "ask", "ephemeral", "auto_deny")
        hooks = {sessions.HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        with patch.object(_protocol_tables, "POLICY_EVIDENCE", (row,)):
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
        async with self.client("codex", script, **{CONTROL_TIMEOUT_HOOK: "7"}) as client:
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
                await self.until(events, TurnFinished, outcome="completed")
                request = await self.until(events, ApprovalRequest)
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
