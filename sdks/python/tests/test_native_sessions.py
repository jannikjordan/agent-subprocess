"""Exercise the shared Python API with the real provider adapters and native fakes."""

import asyncio
import os
import unittest
from contextlib import asynccontextmanager
from unittest.mock import Mock, patch

from _binaries import needs_debug_core
from _process_fixture import ProcessHandle, lock_held
from _scenarios import CODEX_ACCOUNT, install_fake, launches, observations, wait_for_path, write_scenario
from _session_cases import BOUND
from agent_subprocess import (
    AnswerDelta, AnswerSnapshot, ApprovalRequest, ApprovalResolved, Client, SessionFailure, SessionFinished,
    SessionError, SessionNotice, SessionRequest, SessionState, TitleChanged, TurnFinished, TurnStarted,
)
from agent_subprocess._session_queue import SessionQueue
from test_conformance import HOOK_PREFIX, _CaseMixin, confined_environment

MODE_HOOK = HOOK_PREFIX + "PERMISSION_MODE_CANDIDATE"
PROVIDER_HOOK = HOOK_PREFIX + "INTERACTIVE_PROVIDERS"
CONTROL_TIMEOUT_HOOK = HOOK_PREFIX + "SESSION_CONTROL_TIMEOUT"
CLAUDE_ID = "00000000-0000-4000-8000-000000000c1a"
CODEX_ID = "00000000-0000-7000-8000-00000000c0de"
CODEX_TURN = "00000000-0000-7000-8000-0000000000a1"
QUESTION = {
    "id": "shade", "header": "Shade", "question": "Which shade?",
    "options": [{"label": "Blue", "description": "Cool"}],
}
MODELS = {"claude": "haiku", "codex": "gpt-6-luna"}
TITLE = "Synthetic session"
DENIAL = {"behavior": "deny", "message": "Tool use was denied by the host."}


def expected(frame, *, exact=False):
    return {"expect": frame, "exact": exact}


def native(name, **fields):
    return {"send": {"$template": name, **fields}}


def claude_input(text, thread="default"):
    return expected({"type": "user", "session_id": thread, "message": {"role": "user", "content": text}})


def claude_control(subtype, request_id):
    return expected({"type": "control_request", "request_id": request_id, "request": {"subtype": subtype}})


def claude_interrupt(turn):
    request_id = f"interrupt-{turn}"
    return [claude_control("interrupt", request_id), native("claude.control_success", response={"request_id": request_id})]


def claude_response(request_id, payload):
    return {"type": "control_response", "response": {"request_id": request_id, "subtype": "success", "response": payload}}


def claude_approval(request_id, tool, action, **reply):
    return [
        {"send": {"type": "control_request", "request_id": request_id, "request": {
            "subtype": "can_use_tool", "tool_name": tool, "tool_use_id": request_id, "input": action,
        }}},
        expected(claude_response(request_id, reply), exact=True),
    ]


def claude_scenario(workspace, mode, *steps):
    """Use recorded stream-JSON templates and keep the provider open until EOF."""
    native_mode = "default" if mode == "manual" else mode
    initialize = claude_response("initialize", {
        "current_permission_mode": native_mode, "commands": [{"name": "rename", "builtin": True}],
    })
    return {
        "version": "2.1.340 (Claude Code)",
        "agents": {"result": []},
        "session": {
            "vars": {"cwd": str(workspace), "session_id": CLAUDE_ID, "permission_mode": native_mode},
            "script": [claude_control("initialize", "initialize"), {"send": initialize}, *steps],
        },
    }


def rpc(method, number, result, *, exact=False, **params):
    return [expected({"method": method, "id": number, **({"params": params} if params else {})}, exact=exact),
            {"send": {"id": number, "result": result}}]


def codex_scenario(workspace, *script):
    scenario = {"version": "codex-cli 0.175.0", "account": {"result": CODEX_ACCOUNT}}
    if script:
        scenario["session"] = {"vars": {"cwd": str(workspace)}, "script": list(script)}
    return scenario


def codex_thread(workspace):
    cwd = str(workspace)
    return {"id": CODEX_ID, "cwd": cwd, "environments": [
        {"environmentId": "local", "cwd": cwd, "runtimeWorkspaceRoots": [cwd]},
    ]}


def codex_opened(workspace, *, resume=False, mode="ask"):
    thread = codex_thread(workspace)
    if resume:
        del thread["environments"]
    sandbox = {"type": "readOnly", "networkAccess": False} if mode == "plan" else {
        "type": "workspaceWrite", "networkAccess": False, "writableRoots": [],
        "excludeTmpdirEnvVar": True, "excludeSlashTmp": False,
    }
    return {
        "thread": thread, "cwd": str(workspace), "runtimeWorkspaceRoots": [str(workspace)],
        "activePermissionProfile": None, "model": MODELS["codex"], "reasoningEffort": "low",
        "approvalPolicy": "on-request", "approvalsReviewer": "user", "sandbox": sandbox,
    }


def codex_config(workspace, number, trust):
    cwd = str(workspace)
    config = {"projects": {cwd: {"trust_level": trust}}}
    return rpc("config/read", number, {"config": config, "origins": {}, "layers": []},
               exact=True, cwd=cwd, includeLayers=False)


def codex_preflight(home, requirements=None):
    return [
        expected({"method": "initialize", "id": 1, "params": {"capabilities": {"experimentalApi": True}}}),
        native("codex.initialize_response", id=1, result={"codexHome": str(home)}),
        expected({"method": "initialized"}, exact=True),
        expected({"method": "configRequirements/read", "id": 2, "params": None}, exact=True),
        {"send": {"id": 2, "result": {"requirements": requirements}}},
    ]


def codex_open(workspace, opened, *, resume=False, mode="ask"):
    params = {
        "model": MODELS["codex"], "approvalPolicy": "on-request", "approvalsReviewer": "user",
        "sandbox": "read-only" if mode == "plan" else "workspace-write",
        "runtimeWorkspaceRoots": [str(workspace)], "config": {"model_reasoning_effort": "low"},
    }
    if mode != "plan":
        params["config"]["sandbox_workspace_write.exclude_tmpdir_env_var"] = True
    if resume:
        params.update(cwd=str(workspace), threadId=CODEX_ID, excludeTurns=True)
    return rpc("thread/resume" if resume else "thread/start", 4, opened, exact=True, **params)


def codex_ready(workspace, *, trust="trusted", experimental=True):
    return [
        *codex_config(workspace, 5, trust),
        expected({"method": "collaborationMode/list", "id": 6, "params": {}}, exact=True),
        {"send": {"id": 6, **({"result": {"data": []}} if experimental else {
            "error": {"code": -32601, "message": "Method not found"},
        })}},
    ]


def codex_turn(number, text, turn_id=CODEX_TURN):
    return [expected({"method": "turn/start", "id": number, "params": {
        "threadId": CODEX_ID, "input": [{"type": "text", "text": text}],
    }}, exact=True), native("codex.turn_response", id=number, result={
        "turn": {"$template": "codex.turn", "id": turn_id},
    })]


def codex_completed(status="completed", turn_id=CODEX_TURN):
    return native("codex.turn_completed", params={
        "turn": {"$template": "codex.turn", "id": turn_id, "status": status},
    })


def codex_command(number, **params):
    return native("codex.command_approval", id=number, params=params)


def codex_decision(number, decision):
    return expected({"id": number, "result": {"decision": decision}}, exact=True)


def codex_settings(settings, thread_id=CODEX_ID):
    return {"send": {"method": "thread/settings/updated", "params": {
        "threadId": thread_id, "threadSettings": settings,
    }}}


def codex_file(number, change, decision):
    item = f"patch-{number}"
    native_change = {**change, "kind": {"type": change["kind"]}}
    return [
        native("codex.file_change_started", params={"item": {"id": item, "changes": [native_change]}}),
        native("codex.file_change_approval", id=number, params={"itemId": item}),
        codex_decision(number, decision),
    ]


def codex_loaded(thread):
    return rpc("thread/read", 7, {"thread": thread}, exact=True, threadId=CODEX_ID, includeTurns=False)


class NativeSessionTest(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        super().setUp()
        self.workspace = self.root / "workspace"
        self.workspace.mkdir()
        self.home = self.root / "codex-home"
        self.home.mkdir()
        (self.home / "config.toml").write_text("# Synthetic config\n", "utf-8")
        self.claude_config = self.root / "claude-config"
        self.claude_config.mkdir()

    @asynccontextmanager
    async def client(self, provider, scenario, **hooks):
        """Confine both discovery and provider configuration before using the public API."""
        executable = install_fake(self.root, provider, scenario)
        setup = {"host_env": {"CODEX_HOME": str(self.home), "CLAUDE_CONFIG_DIR": str(self.claude_config), **hooks}}
        environment = confined_environment(dict(os.environ), setup, self.root, "")
        executables = dict.fromkeys(MODELS, self.root / "absent.exe")
        executables[provider] = executable
        with patch.dict(os.environ, environment, clear=True):
            async with asyncio.timeout(BOUND):
                yield Client(executables=executables)

    async def open(self, client, provider, *, effort="low", **values):
        """Use one launch shape for both providers, including model selection."""
        return await client.open_session(SessionRequest(
            provider, self.workspace, model=MODELS[provider], effort=effort, workspace_trusted=True, **values,
        ))

    async def until(self, events, kind, **fields):
        """Read to the next typed event and check the specified attributes."""
        async for event in events:
            if isinstance(event, kind):
                for name, value in fields.items():
                    self.assertEqual(getattr(event, name), value, f"{name}: {event!r}")
                return event
            if isinstance(event, SessionFinished):
                self.fail(f"session ended before {kind.__name__}: {event.result!r}")
        self.fail(f"stream ended before {kind.__name__}")

    async def accepted(self, command):
        """Assert a command returned a successful public receipt."""
        result = await command
        self.assertEqual((result.outcome, result.error), ("accepted", None))
        return result

    async def written(self, path):
        """Wait for the provider's final write before asking the core to close."""
        self.assertTrue(await wait_for_path(self.root / path, BOUND), path)

    def session_launches(self, provider):
        """Check fake assertions and return argv without depending on an EOF receipt."""
        return [item["argv"] for item in launches(self.root, provider) if item["kind"] == "session"]

    async def terminal(self, events, status, **fields):
        """Require exactly one terminal event with the specified result fields."""
        result = (await self.until(events, SessionFinished)).result
        self.assertEqual(result.status, status)
        for name, value in fields.items():
            self.assertEqual(getattr(result, name), value, name)
        self.assertEqual([event async for event in events], [])
        return result

    async def test_claude_turns_exact_approvals_interrupt_title_mode_reopen_and_resume(self):
        allow = {"file_path": "approved.txt", "content": "Synthetic text"}
        deny = {"file_path": "declined.txt", "content": "Synthetic text"}
        bash = {"command": "printf synthetic", "description": "Print synthetic text"}
        first = claude_scenario(self.workspace, "manual",
            claude_input("First"), native("claude.system_init"),
            *claude_approval("write-allow", "Write", allow, behavior="allow", updatedInput=allow),
            *claude_approval("write-deny", "Write", deny, **DENIAL),
            *claude_approval("bash-allow", "Bash", bash, behavior="allow", updatedInput=bash),
            native("claude.assistant", message={"content": [{"type": "text", "text": "First answer"}]}),
            native("claude.result"),
            claude_input("Second", CLAUDE_ID), {"touch": "second-received"},
            *claude_interrupt(2),
            native("claude.result_interrupted"),
            claude_input(f"/rename {TITLE}", CLAUDE_ID),
            native("claude.session_title_changed", title=TITLE),
            native("claude.result_renamed", result=f"Session renamed to: {TITLE}"),
            {"touch": "rename-written"},
        )
        async with self.client("claude", first) as client:
            async with await self.open(client, "claude", effort=None) as session:
                events = session.events()
                first_send = await self.accepted(session.send("First"))
                await self.until(events, TurnStarted, command_id=first_send.command_id)
                request_ids = []
                for tool, action, decision in (("Write", allow, "allow"), ("Write", deny, "deny"), ("Bash", bash, "allow")):
                    approval = await self.until(events, ApprovalRequest, preview_complete=True)
                    if not request_ids:
                        self.assertEqual((await session.send("Too early")).error.code, "turn_active")
                        self.assertEqual((await session.set_approval_mode("plan")).error.code, "turn_active")
                        wrong = await session.reply(approval.request_id, "accept")
                        self.assertEqual(wrong.error.reason, "wrong_kind")
                    self.assertEqual(approval.action["tool"], tool)
                    self.assertEqual(approval.action["input"], action)
                    self.assertNotIn(approval.request_id, request_ids)
                    request_ids.append(approval.request_id)
                    await self.accepted(session.reply(approval.request_id, decision))
                await self.until(events, AnswerSnapshot, text="First answer")
                await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Second"))
                await self.written("second-received")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.accepted(session.set_title(TITLE))
                await self.until(events, TitleChanged, title=TITLE, title_source="set")
                await self.written("rename-written")
                self.stage_claude("plan", "mode-reopened", with_turn=True)
                await self.accepted(session.set_approval_mode("plan"))
                await self.until(events, SessionState, state="awaiting_attestation",
                                 approval_mode="plan", native_session_id=CLAUDE_ID)
                stale = await session.reply(request_ids[0], "allow")
                self.assertEqual(stale.error.reason, "request_not_pending")
                await self.accepted(session.send("Resumed"))
                await self.until(events, SessionState, state="attested", approval_mode="plan")
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("mode-reopened")
                await self.accepted(session.close())
                closed = await self.terminal(events, "closed", native_session_id=CLAUDE_ID, error=None)
            self.stage_claude("plan", "resumed", with_turn=True)
            async with await self.open(client, "claude", approval_mode="plan", resume_session_id=closed.native_session_id) as resumed:
                events = resumed.events()
                await self.until(events, SessionState, state="awaiting_attestation")
                await self.accepted(resumed.send("Resumed"))
                await self.until(events, SessionState, state="attested", cwd=str(self.workspace))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("resumed")
                await self.accepted(resumed.close())
                await self.terminal(events, "closed", native_session_id=CLAUDE_ID, error=None)
        first, switched, resumed = self.session_launches("claude")
        self.assertEqual(first[first.index("--model") + 1], MODELS["claude"])
        self.assertEqual(switched[switched.index("--model") + 1], "claude-haiku-5-5")
        for launch in (first, switched):
            self.assertNotIn("--effort", launch)
        for launch in (switched, resumed):
            self.assertEqual(launch[launch.index("--resume") + 1], CLAUDE_ID)
            self.assertEqual(launch[launch.index("--permission-mode") + 1], "plan")

    def stage_claude(self, mode, marker, *, with_turn=False):
        steps = [claude_input("Resumed", CLAUDE_ID), native("claude.system_init"), native("claude.result")] if with_turn else []
        scenario = claude_scenario(self.workspace, mode, *steps, {"touch": marker})
        write_scenario(self.root / "claude.scenario.json", scenario, "claude.observations.jsonl")

    async def test_claude_interrupt_after_first_text_delta_leaves_the_session_usable(self):
        scenario = claude_scenario(
            self.workspace, "manual", claude_input("Count"), native("claude.system_init"),
            native("claude.stream_event", event={"delta": {"text": "1\n"}}), *claude_interrupt(1),
            native("claude.result_interrupted", terminal_reason="aborted_streaming"),
            claude_input("Continue", CLAUDE_ID), native("claude.result"), {"touch": "continued-written"},
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("Count"))
                await self.until(events, AnswerDelta, text="1\n")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished, outcome="interrupted", error=None)
                await self.accepted(session.send("Continue"))
                await self.until(events, TurnFinished, outcome="completed", error=None)
                await self.written("continued-written")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("claude")), 1)

    async def test_claude_question_and_plan_exit_use_their_own_request_ids(self):
        question = {"questions": [{**{key: value for key, value in QUESTION.items() if key != "id"},
                                   "multiSelect": False}]}
        plan = {"plan": "Inspect the notes.", "planFilePath": "plan.md"}
        scenario = claude_scenario(self.workspace, "plan",
            claude_input("Make a plan"), native("claude.system_init"),
            *claude_approval("question", "AskUserQuestion", question, behavior="allow",
                             updatedInput={**question, "answers": {"Which shade?": "Blue"}}),
            *claude_approval("plan", "ExitPlanMode", plan, behavior="deny", interrupt=True,
                             message="The user approved the plan. This turn ends; work continues in a new turn in ask."),
            {"touch": "plan-replied"}, native("claude.result_interrupted"),
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude", approval_mode="plan") as session:
                events = session.events()
                await self.accepted(session.send("Make a plan"))
                question_event = await self.until(events, ApprovalRequest, approval_kind="question")
                shown, = question_event.action["questions"]
                self.assertEqual((shown["id"], shown["options"]), ("Which shade?", QUESTION["options"]))
                await self.accepted(session.reply(question_event.request_id, "answer", answers={shown["id"]: "Blue"}))
                plan_event = await self.until(events, ApprovalRequest, approval_kind="plan_exit")
                self.assertNotEqual(question_event.request_id, plan_event.request_id)
                self.assertEqual(plan_event.action["plan"], plan["plan"])
                stale = await session.reply(question_event.request_id, "accept", next_mode="ask")
                self.assertEqual(stale.error.reason, "request_not_pending")
                self.stage_claude("manual", "plan-reopened")
                await self.accepted(session.reply(plan_event.request_id, "accept", next_mode="ask"))
                await self.until(events, TurnFinished, outcome="plan_accepted", next_mode="ask")
                await self.until(events, SessionState, approval_mode="ask", native_session_id=CLAUDE_ID)
                await self.written("plan-replied")
                await self.written("plan-reopened")
                await self.accepted(session.close())
                await self.terminal(events, "closed", native_session_id=CLAUDE_ID, error=None)
        first, second = self.session_launches("claude")
        self.assertNotIn("--resume", first)
        self.assertEqual(second[second.index("--resume") + 1], CLAUDE_ID)

    async def test_native_close_denies_the_pending_approval_before_cleanup(self):
        approval, refusal = claude_approval("pending", "Write", {"file_path": "note.txt"}, **DENIAL)
        scenario = claude_scenario(
            self.workspace, "manual", claude_input("Write a note"), native("claude.system_init"),
            approval, {"touch": "approval-written"}, refusal, *claude_interrupt(1),
            {"touch": "close-validated"}, native("claude.result_interrupted"),
            # Keep the fake from recording completion after EOF. The proof
            # must survive the core's forced-cleanup path.
            {"expect_eof": True}, {"wait_for_file": "allow-fake-exit"},
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude") as session:
                await self.accepted(session.send("Write a note"))
                events = session.events()
                pending = await self.until(events, ApprovalRequest, approval_kind="tool")
                await self.written("approval-written")
                await self.accepted(session.close())
                await self.until(events, ApprovalResolved, request_id=pending.request_id, reason="draining", decision="deny")
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.terminal(events, "closed", error=None)
        records = observations(self.root, "claude")
        self.assertTrue((self.root / "close-validated").is_file(), "native refusal and interrupt were not verified")
        self.assertFalse(any(record.get("completed") for record in records))
        self.assertEqual(len(self.session_launches("claude")), 1)

    async def test_native_send_waits_for_readiness_or_can_be_interrupted(self):
        for interrupted in (False, True):
            with self.subTest(interrupted=interrupted):
                await self.check_startup_pending_send(interrupted)

    async def check_startup_pending_send(self, interrupted):
        """Hold native initialize while the core queues or interrupts the send."""
        label = "interrupted" if interrupted else "dispatched"
        reading, ready, verified = (f"{label}-{stage}" for stage in ("reading", "ready", "verified"))
        turn = [] if interrupted else [claude_input("Queued"), native("claude.system_init"), native("claude.result")]
        scenario = claude_scenario(self.workspace, "manual", *turn, {"touch": verified})
        scenario["session"]["script"][1:1] = [{"touch": reading}, {"wait_for_file": ready}]
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude") as session, asyncio.TaskGroup() as tasks:
                await self.written(reading)
                pending = tasks.create_task(session.send("Queued"))
                # This command runs behind the send and proves its admission.
                mode = tasks.create_task(session.set_approval_mode("plan"))
                self.assertEqual((await mode).error.code, "turn_active")
                self.assertFalse(pending.done())
                if interrupted:
                    await self.accepted(session.interrupt())
                    self.assertEqual((await pending).error.code, "cancelled")
                (self.root / ready).touch()
                events = session.events()
                if not interrupted:
                    await self.accepted(pending)
                    await self.until(events, TurnFinished, outcome="completed")
                await self.written(verified)
                await self.accepted(session.close())
                if interrupted:
                    tail = [event async for event in events]
                    self.assertFalse({"turn_started", "turn_finished"} & {event.kind for event in tail})
                    self.assertIsInstance(tail[-1], SessionFinished)
                    self.assertEqual(tail[-1].result.status, "closed")
                else:
                    await self.terminal(events, "closed", error=None)
        self.session_launches("claude")

    async def test_native_turn_deadline_interrupts_then_idle_timeout_closes(self):
        scenario = claude_scenario(
            self.workspace, "manual", claude_input("Wait"), native("claude.system_init"),
            *claude_interrupt(1), {"touch": "deadline-validated"}, native("claude.result_interrupted"),
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude", turn_deadline_seconds=1, idle_close_seconds=3) as session:
                await self.accepted(session.send("Wait"))
                events = session.events()
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.written("deadline-validated")
                await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("claude")), 1)

    async def test_native_approval_timeout_refuses_and_the_turn_completes(self):
        scenario = claude_scenario(
            self.workspace, "manual", claude_input("Write a note"), native("claude.system_init"),
            *claude_approval("expired", "Write", {"file_path": "note.txt"}, **DENIAL),
            native("claude.result"), {"touch": "timeout-validated"},
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude", approval_timeout_seconds=0.2) as session:
                await self.accepted(session.send("Write a note"))
                events = session.events()
                pending = await self.until(events, ApprovalRequest)
                await self.until(events, ApprovalResolved, request_id=pending.request_id, reason="timed_out", decision="deny")
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("timeout-validated")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("claude")), 1)

    def _assert_idle_provider_exited(self, lock, process):
        # Windows can keep a lock held after its owning process exits.
        if process is not None:
            self.assertTrue(process.exited(), "The idle provider still runs at the terminal result.")
        else:
            self.assert_released([lock])

    def test_idle_provider_exit_check_allows_delayed_lock_release(self):
        process = Mock(spec=ProcessHandle)
        process.exited.side_effect = (False, True)
        with patch.object(self, "assert_released", side_effect=AssertionError("Lock still held.")):
            with self.assertRaisesRegex(AssertionError, "idle provider still runs"):
                self._assert_idle_provider_exited("idle-provider.lock", process)
            self._assert_idle_provider_exited("idle-provider.lock", process)

    async def test_native_close_stops_an_idle_provider_that_does_not_read(self):
        lock = "idle-provider.lock"
        pid_file = "idle-provider.pid"
        scenario = claude_scenario(
            self.workspace, "manual", {"stop_reading": True}, {"touch": "not-reading"},
            {"wait_for_file": "allow-fake-exit"},
        )
        scenario["session"]["before"] = [{"hold_lock": lock}, {"write_pid": pid_file}]
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.until(events, SessionState)
                await self.written("not-reading")
                self.assertTrue(lock_held(self.root / lock))
                process = None
                if os.name == "nt":
                    process = ProcessHandle(int((self.root / pid_file).read_text(encoding="ascii")))
                    self.addCleanup(process.close)
                    self.assertFalse(process.exited())
                await self.accepted(session.interrupt())
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
                self._assert_idle_provider_exited(lock, process)
        self.assertEqual(len(self.session_launches("claude")), 1)

    @needs_debug_core
    async def test_native_startup_and_initialize_deadlines_have_distinct_errors(self):
        for control_expires in (False, True):
            with self.subTest(control_expires=control_expires):
                marker = f"initialize-read-{control_expires}"
                scenario = claude_scenario(self.workspace, "manual")
                scenario["session"]["script"][1:] = [{"touch": marker}, {"wait_for_file": "release-initialize"}]
                bound = 20 if control_expires else 6
                millis = 1000 if control_expires else 20000
                async with self.client("claude", scenario, **{CONTROL_TIMEOUT_HOOK: f"claude-initialize:{millis}"}) as client:
                    async with await self.open(client, "claude", startup_timeout_seconds=bound) as session:
                        await self.written(marker)
                        result = await self.terminal(session.events(), "failed" if control_expires else "timed_out")
                        self.assertEqual(result.error.code, "provider_error" if control_expires else "timeout")
        self.assertEqual(len(self.session_launches("claude")), 2)

    async def test_claude_resume_checks_workspace_after_matching_early_mode(self):
        approval, refusal = claude_approval("held", "Write", {"file_path": "note.txt"}, **DENIAL)
        scenario = claude_scenario(
            self.workspace, "manual", claude_input("Verify workspace", CLAUDE_ID),
            approval, native("claude.system_init", cwd=str(self.root)), refusal, *claude_interrupt(1),
            {"touch": "mismatch-validated"}, native("claude.result_interrupted"),
        )
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude", resume_session_id=CLAUDE_ID) as session:
                events = session.events()
                await self.until(events, SessionState, state="awaiting_attestation")
                await self.accepted(session.send("Verify workspace"))
                tail = [event async for event in events]
                self.assertFalse(any(isinstance(event, ApprovalRequest) for event in tail))
                self.assertIsInstance(tail[-1], SessionFinished)
                self.assertEqual((tail[-1].result.status, tail[-1].result.error.code), ("failed", "unsupported_setting"))
        self.assertTrue((self.root / "mismatch-validated").is_file())
        self.assertEqual(len(self.session_launches("claude")), 1)

    @needs_debug_core
    async def test_native_full_access_requires_fresh_acknowledgement_on_open_and_switch(self):
        scenario = claude_scenario(self.workspace, "manual",
            claude_input("Before"), native("claude.system_init"), native("claude.result"), {"touch": "before-written"},
            claude_input("After", CLAUDE_ID),
            native("claude.result", uuid="00000000-0000-4000-8000-000000000009"), {"touch": "after-written"},
        )
        async with self.client("claude", scenario, **{MODE_HOOK: "claude:full_access"}) as client:
            async with await self.open(client, "claude", approval_mode="full_access") as denied:
                terminal = await self.terminal(denied.events(), "failed")
                self.assert_ack_error(terminal.error)
            self.assertEqual(launches(self.root, "claude"), [])
            async with await self.open(client, "claude", acknowledge_unrestricted=True) as session:
                events = session.events()
                await self.accepted(session.send("Before"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("before-written")
                before = observations(self.root, "claude")
                result = await session.set_approval_mode("full_access")
                self.assertEqual(result.outcome, "rejected")
                self.assert_ack_error(result.error)
                self.assertEqual(observations(self.root, "claude"), before)
                await self.accepted(session.send("After"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("after-written")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("claude")), 1)

    def assert_ack_error(self, error):
        """Check the typed acknowledgement refusal on both outcomes."""
        self.assertIsInstance(error, SessionFailure)
        self.assertEqual((error.code, error.reason), ("permission_denied", "unrestricted_ack_required"))

    def codex_start(self, *steps, resume=False, mode="ask", opened=None, requirements=None):
        """Use the same fake handshake for fresh opens, resumes and mode reopens."""
        opened = opened if opened is not None else codex_opened(self.workspace, resume=resume, mode=mode)
        return codex_scenario(self.workspace,
            *codex_preflight(self.home, requirements), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=resume, mode=mode), *steps,
        )

    async def codex_inventory(self, client):
        provider = next(info for info in await client.list_providers(include_usage=False) if info.provider == "codex")
        self.assertTrue(provider.compatible, provider.error)
        return provider.features

    def codex_methods(self):
        return [entry["received"]["method"] for entry in observations(self.root)
                if "method" in entry.get("received", {})]

    async def test_codex_inventory_and_open_refuse_without_interactive_evidence(self):
        async with self.client("codex", codex_scenario(self.workspace)) as client:
            self.assertNotIn("interactive", await self.codex_inventory(client))
            before = launches(self.root)
            async with await self.open(client, "codex") as session:
                result = await self.terminal(session.events(), "failed", native_session_id=None)
                self.assertEqual(result.error.code, "unsupported_setting")
            self.assertEqual(launches(self.root), before)

    @needs_debug_core
    async def test_codex_interactive_candidate_round_trips_exact_approvals_and_two_turns(self):
        command = "/bin/zsh -lc 'touch marker'"
        second_turn = "00000000-0000-7000-8000-0000000000a2"
        patches = [
            {"path": str(self.root / f"{decision}.txt"), "kind": "add", "diff": "Synthetic\n"}
            for decision in ("accept", "decline")
        ]
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Choose a shade"),
            codex_command(0), codex_decision(0, "accept"),
            *codex_file(1, patches[0], "accept"), *codex_file(2, patches[1], "decline"),
            {"send": {"method": "item/tool/requestUserInput", "id": 3, "params": {
                "threadId": CODEX_ID, "turnId": CODEX_TURN, "itemId": "question-1",
                "isBlocking": True, "questions": [QUESTION],
            }}},
            expected({"id": 3, "result": {"answers": {"shade": {"answers": ["Blue"]}}}}, exact=True),
            native("codex.agent_message_delta", params={"delta": "Blue"}),
            native("codex.agent_message_completed", params={"item": {"text": "Blue"}}),
            native("codex.turn_completed"),
            *codex_turn(8, "Interrupt me", second_turn), {"touch": "turn-received"},
            *rpc("turn/interrupt", 9, {}, exact=True, threadId=CODEX_ID, turnId=second_turn),
            codex_completed("interrupted", second_turn),
            *rpc("thread/name/set", 10, {}, exact=True, threadId=CODEX_ID, name=TITLE),
            {"touch": "codex-written"},
        )
        async with self.client("codex", codex_scenario(self.workspace), **{PROVIDER_HOOK: "codex"}) as client:
            features = await self.codex_inventory(client)
            self.assertIn("interactive", features)
            self.assertNotIn("interactive_auto_review", features)
            self.assertNotIn("interactive_full_access", features)
            write_scenario(self.root / "codex.scenario.json", scenario, "codex.observations.jsonl")
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.until(events, SessionState, model=MODELS["codex"], native_session_id=CODEX_ID)
                sent = await self.accepted(session.send("Choose a shade"))
                await self.until(events, TurnStarted, command_id=sent.command_id)
                approval = await self.until(events, ApprovalRequest, approval_kind="command", preview_complete=True)
                self.assertEqual(approval.action["command"], command)
                self.assertEqual(approval.action["cwd"], str(self.workspace))
                self.assertNotIn(command, repr(approval))
                self.assertNotIn(str(self.workspace), repr(approval))
                self.assertNotIn(approval.request_id, repr(approval))
                await self.accepted(session.reply(approval.request_id, "accept"))
                for decision, change in zip(("accept", "decline"), patches, strict=True):
                    approval = await self.until(events, ApprovalRequest, approval_kind="file_change", preview_complete=True)
                    self.assertEqual(approval.action["changes"], [change])
                    self.assertIsNone(approval.action["grant_root"])
                    await self.accepted(session.reply(approval.request_id, decision))
                    await self.until(events, ApprovalResolved, request_id=approval.request_id)
                question = await self.until(events, ApprovalRequest, approval_kind="question", preview_complete=True)
                shown, = question.action["questions"]
                self.assertEqual(shown, {**QUESTION, "multi_select": False})
                await self.accepted(session.reply(question.request_id, "answer", answers={shown["id"]: "Blue"}))
                await self.until(events, AnswerDelta, text="Blue")
                await self.until(events, AnswerSnapshot, text="Blue")
                await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.send("Interrupt me"))
                await self.written("turn-received")
                await self.accepted(session.interrupt())
                await self.until(events, TurnFinished, outcome="interrupted")
                await self.accepted(session.set_title(TITLE))
                await self.until(events, TitleChanged, title=TITLE, title_source="set")
                await self.written("codex-written")
                await self.accepted(session.close())
                await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
        self.assertEqual(len(self.session_launches("codex")), 1)

    @needs_debug_core
    async def test_codex_incomplete_command_scope_is_refusal_only(self):
        for number, (requirements, experimental, params) in enumerate((
            ({"featureRequirements": {"request_permissions_tool": True}}, True, {}),
            (None, False, {}),
            (None, True, {"additionalPermissions": {"network": {"enabled": True}}}),
        )):
            with self.subTest(case=number):
                scenario = self.codex_start(
                    *codex_ready(self.workspace, experimental=experimental), *codex_turn(7, "Check"),
                    codex_command(0, **params), codex_decision(0, "decline"),
                    native("codex.turn_completed"), requirements=requirements,
                )
                async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
                    async with await self.open(client, "codex") as session:
                        events = session.events()
                        await self.accepted(session.send("Check"))
                        approval = await self.until(events, ApprovalRequest, preview_complete=False)
                        self.assertNotIn("accept", approval.decisions)
                        await self.accepted(session.reply(approval.request_id, "decline"))
                        await self.until(events, TurnFinished, outcome="completed")
                        await self.accepted(session.close())
                        await self.terminal(events, "closed", error=None)
        self.assertEqual(len(self.session_launches("codex")), 3)

    @needs_debug_core
    async def test_codex_roots_and_profile_are_required_before_start_or_resume_turns(self):
        for resume, conflict in ((False, "roots"), (False, "missing-profile"), (True, "profile"), (True, "missing-roots")):
            with self.subTest(resume=resume, conflict=conflict):
                opened = codex_opened(self.workspace, resume=resume)
                if conflict == "roots":
                    opened["runtimeWorkspaceRoots"].append(str(self.root))
                elif conflict == "profile":
                    opened["activePermissionProfile"] = {"id": "synthetic-profile"}
                else:
                    del opened["activePermissionProfile" if conflict == "missing-profile" else "runtimeWorkspaceRoots"]
                scenario = self.codex_start(resume=resume, opened=opened)
                options = {"resume_session_id": CODEX_ID} if resume else {}
                async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
                    async with await self.open(client, "codex", **options) as session:
                        result = await self.terminal(session.events(), "failed", native_session_id=None)
                        self.assertEqual(result.error.code, "unsupported_setting")
                self.assertEqual(self.codex_methods()[-1], "thread/resume" if resume else "thread/start")
                self.assertNotIn("turn/start", self.codex_methods())

    @needs_debug_core
    async def test_codex_refuses_managed_profiles_before_open(self):
        for requirements in ({"allowedPermissionProfiles": {}}, {"defaultPermissions": "synthetic"}, []):
            with self.subTest(requirements=requirements):
                scenario = codex_scenario(self.workspace, *codex_preflight(self.home, requirements))
                async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
                    async with await self.open(client, "codex") as session:
                        result = await self.terminal(session.events(), "failed", native_session_id=None)
                        self.assertEqual(result.error.code, "unsupported_setting")
                self.assertEqual(self.codex_methods()[-1], "configRequirements/read")
                self.assertNotIn("thread/start", self.codex_methods())

    @needs_debug_core
    async def test_codex_rechecks_workspace_trust_before_ready(self):
        for resume in (False, True):
            with self.subTest(resume=resume):
                scenario = self.codex_start(*codex_config(self.workspace, 5, "untrusted"), resume=resume)
                options = {"resume_session_id": CODEX_ID} if resume else {}
                async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
                    async with await self.open(client, "codex", **options) as session:
                        result = await self.terminal(session.events(), "failed", native_session_id=None)
                        self.assertEqual((result.error.code, result.error.reason),
                                         ("unsupported_setting", "workspace_untrusted"))
                self.assertEqual(self.codex_methods()[-1], "config/read")
                self.assertNotIn("turn/start", self.codex_methods())
        self.assertEqual((self.home / "config.toml").read_text("utf-8"), "# Synthetic config\n")

    @needs_debug_core
    async def test_codex_cold_resume_requires_same_connection_local_metadata(self):
        for case in ("local", "missing", "null", "empty", "remote", "extra", "roots",
                     "cwd", "thread-cwd", "identity", "contradiction"):
            with self.subTest(case=case):
                opened = codex_opened(self.workspace, resume=True)
                thread = codex_thread(self.workspace)
                environment, = thread["environments"]
                if case == "missing":
                    del thread["environments"]
                elif case == "null":
                    thread["environments"] = None
                elif case == "empty":
                    thread["environments"] = []
                elif case in ("remote", "contradiction"):
                    environment["environmentId"] = "synthetic-remote"
                elif case == "extra":
                    thread["environments"].append(dict(environment))
                elif case == "roots":
                    environment["runtimeWorkspaceRoots"].append(str(self.root))
                elif case == "cwd":
                    environment["cwd"] = str(self.root)
                elif case == "thread-cwd":
                    thread["cwd"] = str(self.root)
                elif case == "identity":
                    thread["id"] = "00000000-0000-7000-8000-00000000c0df"

                steps = [*codex_ready(self.workspace), *codex_loaded(thread)]
                if case == "local":
                    steps.extend([*codex_turn(8, "Resumed"), native("codex.turn_completed"), {"touch": "resumed"}])
                elif case == "contradiction":
                    opened["thread"]["environments"] = thread["environments"]
                    steps = []
                scenario = self.codex_start(*steps, resume=True, opened=opened)
                begin = len(self.codex_methods())
                async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
                    async with await self.open(client, "codex", resume_session_id=CODEX_ID) as session:
                        events = session.events()
                        if case == "local":
                            await self.accepted(session.send("Resumed"))
                            await self.until(events, TurnFinished, outcome="completed")
                            await self.written("resumed")
                            await self.accepted(session.close())
                            await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
                        else:
                            result = await self.terminal(events, "failed", native_session_id=None)
                            self.assertEqual(result.error.code, "unsupported_setting")
                suffix = {
                    "local": ["thread/read", "turn/start"], "contradiction": ["thread/resume"],
                }.get(case, ["thread/read"])
                methods = self.codex_methods()[begin:]
                self.assertEqual(methods[-len(suffix):], suffix)
                self.assertEqual(methods.count("turn/start"), int(case == "local"))

    @needs_debug_core
    async def test_codex_settings_drift_declines_held_and_arriving_approvals(self):
        opened = codex_opened(self.workspace)
        update = {name: opened[name] for name in ("cwd", "approvalPolicy", "approvalsReviewer", "activePermissionProfile")}
        update.update(sandboxPolicy=opened["sandbox"], environments=opened["thread"]["environments"])

        interrupt = {"method": "turn/interrupt", "id": 8, "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}
        bad = {**update, "environments": None}
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Check drift"),
            codex_settings(bad, "00000000-0000-7000-8000-00000000c0df"), codex_settings(update),
            codex_command(0), {"wait_for_file": "report-drift"},
            codex_settings(bad), codex_command(1, itemId="late"),
            {**codex_decision(1, "decline"), "defer": [interrupt, {"id": 0}]},
            {**codex_decision(0, "decline"), "defer": [interrupt]},
            expected(interrupt, exact=True), {"send": {"id": 8, "result": {}}},
            codex_completed("interrupted"),
            {"touch": "drift-drained"},
        )
        async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("Check drift"))
                approval = await self.until(events, ApprovalRequest, preview_complete=True)
                (self.root / "report-drift").touch()
                await self.written("drift-drained")
                result = await self.terminal(events, "failed", native_session_id=CODEX_ID)
                self.assertEqual(result.error.code, "unsupported_setting")
                for command in (session.reply(approval.request_id, "accept"), session.send("Next")):
                    with self.assertRaises(SessionError):
                        await command
        self.assertEqual(self.codex_methods().count("turn/start"), 1)

    @needs_debug_core
    async def test_codex_drift_refuses_requests_before_the_start_acknowledgement(self):
        begin, started = codex_turn(7, "Check drift")
        scenario = self.codex_start(
            *codex_ready(self.workspace), begin,
            codex_command(0), codex_settings(None), codex_command(1, itemId="late"),
            codex_decision(0, "decline"), codex_decision(1, "decline"), started,
            *rpc("turn/interrupt", 8, {}, exact=True, threadId=CODEX_ID, turnId=CODEX_TURN),
            codex_completed("interrupted"), {"touch": "drift-drained"},
        )
        async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
            async with await self.open(client, "codex") as session:
                await self.accepted(session.send("Check drift"))
                await self.written("drift-drained")
                result = await self.terminal(session.events(), "failed", native_session_id=CODEX_ID)
                self.assertEqual(result.error.code, "unsupported_setting")
        self.assertIn("turn/interrupt", self.codex_methods())

    @needs_debug_core
    async def test_codex_interrupt_and_close_drain_a_saturated_unread_queue(self):
        full = asyncio.Event()

        class ObservedQueue(SessionQueue):
            def __init__(self, session_ref, provider):
                super().__init__(session_ref, provider, frames=8)

            def can_read(self, **options):
                reading = super().can_read(**options)
                if not reading:
                    full.set()
                return reading

        titles = [native("codex.thread_name_updated", params={"threadName": f"Synthetic {n}"}) for n in range(24)]
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Fill queue"),
            *[native("codex.agent_message_completed", params={"item": {"id": f"msg-{n}", "text": "Full"}})
              for n in range(8)],
            *rpc("turn/interrupt", 8, {}, exact=True, threadId=CODEX_ID, turnId=CODEX_TURN),
            codex_completed("interrupted"), {"wait_for_file": "interrupt-returned"},
            *titles, {"send": {"id": 0, "method": "item/tool/call", "params": {}}},
            expected({"id": 0, "result": {"success": False, "contentItems": []}}, exact=True),
            {"touch": "flood-processed"}, {"wait_for_file": "allow-fake-exit"},
        )
        lock, pid_file = "saturated-provider.lock", "saturated-provider.pid"
        scenario["session"]["before"] = [{"hold_lock": lock}, {"write_pid": pid_file}]
        async with self.client("codex", scenario, **{PROVIDER_HOOK: "codex"}) as client:
            with patch("agent_subprocess._session_api.SessionQueue", ObservedQueue):
                session = await self.open(client, "codex")
            async with session:
                events = session.events()
                await self.until(events, SessionState)
                await self.accepted(session.send("Fill queue"))
                await full.wait()
                process = ProcessHandle(int((self.root / pid_file).read_text("ascii"))) if os.name == "nt" else None
                if process is not None:
                    self.addCleanup(process.close)
                self.assertTrue(lock_held(self.root / lock))
                await self.accepted(session.interrupt())
                (self.root / "interrupt-returned").touch()
                await self.written("flood-processed")
                await self.accepted(session.close())
                discarded = await self.until(events, SessionNotice, reason="events_discarded")
                self.assertGreater(discarded.count, 0)
                await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
                self._assert_idle_provider_exited(lock, process)

    @needs_debug_core
    async def test_codex_mode_reopen_invalidates_old_approval_and_reattests(self):
        first = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "First"),
            codex_command(0, availableDecisions=["decline"]), codex_decision(0, "decline"),
            native("codex.turn_completed"),
        )
        second = self.codex_start(
            *codex_ready(self.workspace), *codex_loaded(codex_thread(self.workspace)), *codex_turn(8, "Next"),
            codex_command(0, availableDecisions=["decline"]), codex_decision(0, "decline"),
            native("codex.turn_completed"),
            resume=True, mode="plan",
        )
        hooks = {PROVIDER_HOOK: "codex", MODE_HOOK: "codex:auto_review,codex:full_access"}
        async with self.client("codex", first, **hooks) as client:
            for mode in ("auto_review", "full_access"):
                async with await self.open(client, "codex", approval_mode=mode,
                                           acknowledge_unrestricted=mode == "full_access") as session:
                    result = await self.terminal(session.events(), "failed", native_session_id=None)
                    self.assertEqual(result.error.code, "unsupported_setting")
            self.assertEqual(self.session_launches("codex"), [])
            async with await self.open(client, "codex") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                old = await self.until(events, ApprovalRequest)
                await self.accepted(session.reply(old.request_id, "decline"))
                await self.until(events, TurnFinished, outcome="completed")
                for mode in ("auto_review", "full_access"):
                    denied = await session.set_approval_mode(mode, acknowledge_unrestricted=mode == "full_access")
                    self.assertEqual((denied.outcome, denied.error.code), ("rejected", "unsupported_setting"))
                write_scenario(self.root / "codex.scenario.json", second, "codex.observations.jsonl")
                await self.accepted(session.set_approval_mode("plan"))
                await self.until(events, SessionState, approval_mode="plan", native_session_id=CODEX_ID)
                await self.accepted(session.send("Next"))
                current = await self.until(events, ApprovalRequest)
                self.assertNotEqual(old.request_id, current.request_id)
                stale = await session.reply(old.request_id, "accept")
                self.assertEqual((stale.outcome, stale.error.code), ("rejected", "invalid_request"))
                await self.accepted(session.reply(current.request_id, "decline"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.close())
                await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
        self.assertEqual(len(self.session_launches("codex")), 2)
