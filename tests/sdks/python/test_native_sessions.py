"""Exercise the shared Python API with the real provider adapters and native fakes."""

import asyncio
import os
import unittest
from contextlib import asynccontextmanager
from unittest.mock import Mock, patch

from _binaries import fake_cli, needs_debug_core
from _process_fixture import ProcessHandle, eventually, lock_held
from _scenarios import CODEX_ACCOUNT, install_fake, launches, observations, wait_for_path, write_scenario
from _session_cases import BOUND, legacy_event_stream
from agent_subprocess import (
    AnswerDelta, AnswerSnapshot, ApprovalRequest, ApprovalResolved, ApprovalReviewCompleted,
    ApprovalReviewStarted, Client, CommandResult, SessionFailure, SessionFinished,
    SessionError, SessionNotice, SessionRequest, SessionState, TitleChanged, TurnFinished, TurnStarted,
)
from agent_subprocess._session_queue import SessionQueue
from agent_subprocess import _protocol_tables, _run_rules
from test_conformance import HOOK_PREFIX, _CaseMixin, confined_environment

ELEVATED_MODES = ("auto_review", "full_access")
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
    scenario = {"version": "codex-cli 0.177.0", "account": {"result": CODEX_ACCOUNT}}
    if script:
        scenario["session"] = {"vars": {"cwd": str(workspace)}, "script": list(script)}
    return scenario


def codex_thread(workspace):
    cwd = str(workspace)
    return {"id": CODEX_ID, "cwd": cwd, "environments": [
        {"environmentId": "local", "cwd": cwd, "runtimeWorkspaceRoots": [cwd]},
    ]}


def codex_policy(mode):
    return {"approvalPolicy": "never" if mode == "full_access" else "on-request",
            "approvalsReviewer": "auto_review" if mode == "auto_review" else "user"}


def codex_opened(workspace, *, resume=False, mode="ask"):
    thread = codex_thread(workspace)
    if resume:
        del thread["environments"]
    sandbox = {
        "type": "workspaceWrite", "networkAccess": False, "writableRoots": [],
        "excludeTmpdirEnvVar": True, "excludeSlashTmp": False,
    }
    return {
        "thread": thread, "cwd": str(workspace), "runtimeWorkspaceRoots": [str(workspace)],
        "activePermissionProfile": None, "model": MODELS["codex"], "reasoningEffort": "low",
        **codex_policy(mode), "sandbox": {"type": "dangerFullAccess"} if mode == "full_access" else sandbox,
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


def codex_open(workspace, opened, *, resume, mode):
    params = {
        "model": MODELS["codex"], **codex_policy(mode), "runtimeWorkspaceRoots": [str(workspace)],
        "sandbox": "danger-full-access" if mode == "full_access" else "workspace-write",
        "config": {"model_reasoning_effort": "low"},
    }
    if mode != "full_access":
        params["config"]["sandbox_workspace_write.exclude_tmpdir_env_var"] = True
    if resume:
        params.update(cwd=str(workspace), threadId=CODEX_ID, excludeTurns=True)
    return rpc("thread/resume" if resume else "thread/start", 4, opened, exact=True, **params)


def codex_ready(workspace):
    return [*codex_config(workspace, 5, "trusted"),
            expected({"method": "collaborationMode/list", "id": 6, "params": {}}, exact=True),
            {"send": {"id": 6, "result": {"data": []}}}]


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


def codex_settings(settings):
    return codex_notification("thread/settings/updated", threadSettings=settings)


def codex_question(number):
    return {"send": {"method": "item/tool/requestUserInput", "id": number, "params": {
        "threadId": CODEX_ID, "turnId": CODEX_TURN, "itemId": "question-1", "questions": [QUESTION],
        "isBlocking": True,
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


def codex_notification(method, **params):
    return {"send": {"method": method, "emittedAtMs": 1765300000010, "params": {"threadId": CODEX_ID, **params}}}


def codex_review(workspace, review_id, status, target="item-1", **overrides):
    completed = status != "inProgress"
    phase = "completed" if completed else "started"
    action = ({"type": "command", "source": "unifiedExec", "cwd": str(workspace), "command": "printf notes"}
              if target is not None else
              {"type": "networkAccess", "host": "example.invalid", "target": "example.invalid:443",
               "port": 443, "protocol": "https"})
    timing = {"completedAtMs": 1765300000009, "decisionSource": "agent"} if completed else {}
    return codex_notification(f"item/autoApprovalReview/{phase}", **{
        "turnId": CODEX_TURN, "reviewId": review_id, "targetItemId": target, "review": {"status": status},
        "action": action, "startedAtMs": 1765300000000, **timing, **overrides,
    })


class NativeSessionCase(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """The confined client and event helpers of the native session tests."""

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

    async def observed_step(self, provider, step):
        """Wait for the fake's next blocking step before comparing snapshots."""
        ready = lambda: any(record.get("step") == step for record in observations(self.root, provider))
        self.assertTrue(await asyncio.to_thread(eventually, ready, BOUND), f"{provider} step {step}")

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

class NativeSessionTest(NativeSessionCase):
    def policy_scenario(self, provider, automatic, codex_choices=("accept", "decline")):
        """Return a two-turn native script with a file effect after a grant."""
        effect = [] if automatic else [{"touch": "approval-effect"}]
        if provider == "claude":
            action = {"file_path": "approved.txt", "content": "Synthetic"}
            reply = DENIAL if automatic else {"behavior": "allow", "updatedInput": action}
            scenario = claude_scenario(
                self.workspace, "manual", claude_input("First"), native("claude.system_init"),
                *claude_approval("write", "Write", action, **reply), *effect,
                native("claude.result"), claude_input("Second", CLAUDE_ID),
                native("claude.result", uuid="00000000-0000-4000-8000-000000000009"),
                {"touch": "policy-finished"},
            )
            scenario["version"] = "2.1.347 (Claude Code)"
            scenario["session"]["expect_argv"] = {"contains": ["--no-session-persistence"]}
            return scenario

        opened = codex_opened(self.workspace)
        opened["thread"].update(ephemeral=True, path=None)
        cancel_only = codex_choices == ("cancel",)
        decision = "cancel" if cancel_only else ("decline" if automatic else "accept")
        interrupt = rpc("turn/interrupt", 8, {}, exact=True, threadId=CODEX_ID, turnId=CODEX_TURN) if cancel_only else []
        scenario = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *rpc("thread/start", 4, opened, ephemeral=True), *codex_ready(self.workspace),
            *codex_turn(7, "First"),
            codex_command(100, command="touch approved.txt", cwd=str(self.workspace), environmentId="local",
                          availableDecisions=list(codex_choices)),
            codex_decision(100, decision), *effect, *interrupt,
            codex_completed("interrupted" if cancel_only else "completed"),
            *codex_turn(9 if cancel_only else 8, "Second", turn_id=CODEX_ID), codex_completed(turn_id=CODEX_ID),
            {"touch": "policy-finished"},
        )
        scenario["version"] = "codex-cli 0.177.10"
        return scenario

    @needs_debug_core
    async def test_ephemeral_approval_policy_and_next_turn(self):
        for provider, automatic, codex_choices in (
            ("claude", True, ()), ("codex", True, ("accept", "decline")),
            ("codex", True, ("accept",)), ("codex", True, ("cancel",)),
            ("claude", False, ()), ("codex", False, ("accept", "decline")),
        ):
            with self.subTest(provider=provider, automatic=automatic, codex_choices=codex_choices):
                for name in ("approval-effect", "policy-finished"):
                    (self.root / name).unlink(missing_ok=True)
                scenario = self.policy_scenario(provider, automatic, codex_choices)
                row = ("interactive", provider, _run_rules.host_os(), "ask", "ephemeral", "auto_deny")
                hooks = {HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
                with patch.object(_protocol_tables, "POLICY_EVIDENCE", (row,)):
                    async with self.client(provider, scenario, **hooks) as client:
                        async with await self.open(
                            client, provider, effort="low" if provider == "codex" else None,
                            approval_mode="ask", session="ephemeral",
                            approval_policy="auto_deny" if automatic else None,
                        ) as session:
                            await self.check_policy_turns(session, provider, automatic, codex_choices)

    async def check_policy_turns(self, session, provider, automatic, codex_choices):
        events = session.events()
        send = await self.accepted(session.send("First"))
        refusal_offered = codex_choices != ("accept",)
        cancel_only = codex_choices == ("cancel",)
        refusal = "deny" if provider == "claude" else ("cancel" if cancel_only else "decline")
        grant = "allow" if provider == "claude" else "accept"
        cards, resolutions, receipts = [], [], []
        async for event in events:
            if isinstance(event, ApprovalRequest):
                cards.append(event)
                if not automatic:
                    await self.accepted(session.reply(event.request_id, grant))
            elif isinstance(event, ApprovalResolved):
                resolutions.append(event)
            elif isinstance(event, CommandResult) and event.command_id != send.command_id:
                receipts.append(event.outcome)
            elif isinstance(event, TurnFinished):
                self.assertEqual(event.outcome, "interrupted" if cancel_only else "completed")
                first_turn = event.turn_id
                break
            elif isinstance(event, SessionFinished):
                self.fail("Session ended during the first turn")
        else:
            self.fail("No first turn result")
        self.assertEqual(len(cards), int(refusal_offered))
        self.assertEqual(len(resolutions), len(cards))
        if cards:
            card, resolved = cards[0], resolutions[0]
            self.assertEqual(resolved.request_id, card.request_id)
            self.assertEqual(resolved.reason, "answered")
            self.assertEqual(resolved.decision, refusal if automatic else grant)
            choices = (refusal, "cancel") if provider == "claude" else (refusal,)
            self.assertEqual(tuple(card.decisions), choices if automatic else (grant, *choices))
        self.assertEqual(receipts, ["accepted"] if refusal_offered else [])
        self.assertEqual((self.root / "approval-effect").is_file(), not automatic)
        await self.accepted(session.send("Second"))
        second = await self.until(events, TurnFinished, outcome="completed")
        self.assertNotEqual(first_turn, second.turn_id)
        await self.written("policy-finished")
        await self.accepted(session.close())
        await self.terminal(events, "closed")

    @needs_debug_core
    async def test_unqualified_ephemeral_policy_stops_before_fake_cli(self):
        for provider in MODELS:
            with self.subTest(provider=provider):
                async with self.client(provider, self.policy_scenario(provider, True)) as client:
                    with patch.object(_run_rules, "host_os", return_value="unknown"):
                        with self.assertRaises(SessionError) as caught:
                            await self.open(client, provider, approval_mode="ask", session="ephemeral",
                                            approval_policy="auto_deny")
                    self.assertEqual(caught.exception.code, "unsupported_setting")
                    self.assertEqual(launches(self.root, provider), [])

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
        async with self.client("claude", scenario) as client:
            async with await self.open(client, "claude", approval_mode="full_access") as denied:
                terminal = await self.terminal(denied.events(), "failed")
                self.assert_ack_error(terminal.error)
            self.assertEqual(launches(self.root, "claude"), [])
            async with await self.open(client, "claude", acknowledge_unrestricted=True) as session:
                events = session.events()
                await self.accepted(session.send("Before"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written("before-written")
                await self.observed_step(
                    "claude", scenario["session"]["script"].index(claude_input("After", CLAUDE_ID)),
                )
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

    @needs_debug_core
    async def test_native_full_access_snapshot_waits_for_the_next_step(self):
        # Replay the snapshot immediately before the fake publishes its next step.
        first = True
        recorded = observations

        def snapshot(root, provider):
            nonlocal first
            if first:
                first = False
                self.assertTrue(eventually(
                    lambda: any(record.get("step") == 6 for record in recorded(root, provider)), BOUND,
                ))
                return [record for record in recorded(root, provider) if record.get("step") != 6]
            return recorded(root, provider)

        with patch(f"{__name__}.observations", side_effect=snapshot):
            await self.test_native_full_access_requires_fresh_acknowledgement_on_open_and_switch()

    def assert_ack_error(self, error):
        """Check the typed acknowledgement refusal on both outcomes."""
        self.assertIsInstance(error, SessionFailure)
        self.assertEqual((error.code, error.reason), ("permission_denied", "unrestricted_ack_required"))

    def codex_start(self, *steps, resume=False, opened=None, mode="ask"):
        opened = opened if opened is not None else codex_opened(self.workspace, resume=resume, mode=mode)
        return codex_scenario(self.workspace,
            *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, opened, resume=resume, mode=mode), *steps,
        )

    @asynccontextmanager
    async def codex_session(self, scenario, **options):
        async with self.client("codex", scenario) as client:
            async with await self.open(client, "codex", **options) as session:
                yield session, session.events()

    def codex_methods(self):
        return [entry["received"]["method"] for entry in observations(self.root)
                if "method" in entry.get("received", {})]

    @needs_debug_core
    async def test_codex_interactive_round_trips_exact_approvals_and_two_turns(self):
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
            codex_question(3),
            expected({"id": 3, "result": {"answers": {"shade": {"answers": ["Blue"]}}}}, exact=True),
            native("codex.agent_message_delta", params={"delta": "Blue"}),
            native("codex.agent_message_completed", params={"item": {"text": "Blue"}}),
            native("codex.turn_completed"),
            *codex_turn(8, "Next", second_turn), codex_completed(turn_id=second_turn),
        )
        async with self.client("codex", codex_scenario(self.workspace)) as client:
            provider = next(info for info in await client.list_providers(include_usage=False) if info.provider == "codex")
            self.assertTrue(provider.compatible, provider.error)
            self.assertIn("interactive", provider.features)
            self.assertTrue({"interactive_auto_review", "interactive_full_access"}.issubset(provider.features))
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
                await self.accepted(session.send("Next"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.accepted(session.close())
                await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
        self.assertEqual(len(self.session_launches("codex")), 1)

    @needs_debug_core
    async def test_codex_auto_review_accepts_only_visible_approvals(self):
        mode = "auto_review"
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Approve visible commands"),
            codex_command(0), codex_decision(0, "accept"),
            codex_command(1, command=None), codex_decision(1, "decline"),
            codex_command(2, additionalPermissions={"network": {"enabled": True}}), codex_decision(2, "decline"),
            codex_command(3, kind="humanCommand"), codex_decision(3, "decline"),
            codex_completed(), {"touch": "approvals-written"}, mode=mode,
        )
        async with self.codex_session(scenario, approval_mode=mode) as (session, events):
            await self.until(events, SessionState, state="attested", approval_mode=mode)
            await self.accepted(session.send("Approve visible commands"))
            approval = await self.until(events, ApprovalRequest, preview_complete=True)
            self.assertEqual(approval.action["cwd"], str(self.workspace))
            await self.accepted(session.reply(approval.request_id, "accept"))
            await self.until(events, ApprovalResolved, request_id=approval.request_id)
            stale = await session.reply(approval.request_id, "accept")
            self.assertEqual((stale.outcome, stale.error.reason), ("rejected", "request_not_pending"))
            for _ in range(2):
                approval = await self.until(events, ApprovalRequest, preview_complete=False)
                rejected = await session.reply(approval.request_id, "accept")
                self.assertEqual((rejected.outcome, rejected.error.reason), ("rejected", "decision_not_offered"))
                await self.accepted(session.reply(approval.request_id, "decline"))
            notice = await self.until(events, SessionNotice, reason="unsupported_request")
            self.assertEqual(notice.method, "item/commandExecution/requestApproval")
            await self.until(events, TurnFinished, outcome="completed")
            await self.written("approvals-written")
            await self.accepted(session.close())
            await self.terminal(events, "closed", error=None)
        initialize = next(entry["received"] for entry in observations(self.root, "codex")
                          if entry.get("received", {}).get("method") == "initialize")
        self.assertEqual(initialize["params"]["capabilities"], {"experimentalApi": True})

    @needs_debug_core
    async def test_codex_full_access_answers_questions_and_declines_action_drift(self):
        for mcp in (False, True):
            with self.subTest(mcp=mcp):
                await self.check_codex_full_access_drift(mcp)
        self.assertEqual(self.codex_methods().count("turn/start"), 2)

    async def check_codex_full_access_drift(self, mcp):
        mode = "full_access"
        interrupt = {"method": "turn/interrupt", "id": 8, "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}
        action, decline = codex_command(1), codex_decision(1, "decline")
        late, late_refusal = codex_command(2, itemId="late"), codex_decision(2, "decline")
        if mcp:
            action = {"send": {"method": "mcpServer/elicitation/request", "id": 1, "params": {
                "threadId": CODEX_ID, "turnId": CODEX_TURN, "serverName": "fixture", "mode": "form",
                "message": "Review the tool call", "requestedSchema": {"type": "object", "properties": {}},
                "_meta": {"codex_approval_kind": "mcp_tool_call"},
            }}}
            decline = expected({"id": 1, "result": {"action": "decline"}}, exact=True)
            # Only the marked form can cause drift in this case. The later
            # question must be refused because the connection is draining.
            late = codex_question(2)
            late_refusal = expected({"id": 2, "result": {"answers": {}}}, exact=True)
        proceed, done = f"scope-checked-{mcp}", f"full-access-drained-{mcp}"
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Answer in full access"),
            codex_question(0),
            codex_command(0, threadId="foreign"), codex_command(0, turnId="stale"),
            codex_command(3, turnId="stale"), codex_decision(3, "decline"), {"touch": proceed},
            expected({"id": 0, "result": {"answers": {"shade": {"answers": ["Blue"]}}}}, exact=True),
            codex_review(self.workspace, "ignore-in-full", "approved"),
            action, late, decline, {**late_refusal, "defer": [interrupt]},
            expected(interrupt, exact=True), {"send": {"id": 8, "result": {}}},
            {"touch": done}, codex_completed("interrupted"), mode=mode,
        )
        async with self.codex_session(scenario, approval_mode=mode,
                                      acknowledge_unrestricted=True) as (session, events):
            await self.until(events, SessionState, state="attested", approval_mode=mode)
            await self.accepted(session.send("Answer in full access"))
            question = await self.until(events, ApprovalRequest, approval_kind="question")
            await self.written(proceed)
            await self.accepted(session.reply(question.request_id, "answer", answers={"shade": "Blue"}))
            await self.written(done)
            tail = [event async for event in events]
            self.assertFalse(any(isinstance(event, (ApprovalRequest, ApprovalReviewCompleted)) for event in tail))
            self.assertEqual(tail[-1].result.error.code, "unsupported_setting")
        self.session_launches("codex")

    @needs_debug_core
    async def test_codex_full_access_refuses_a_foreign_request_without_ending_open(self):
        mode = "full_access"
        scenario = self.codex_start(*codex_ready(self.workspace), mode=mode)
        steps = scenario["session"]["script"]
        response = next(i for i, step in enumerate(steps) if step.get("send", {}).get("id") == 4)
        steps[response:response] = [codex_command(0, threadId="foreign"), codex_decision(0, "decline")]
        async with self.codex_session(scenario, approval_mode=mode,
                                      acknowledge_unrestricted=True) as (session, events):
            await self.until(events, SessionState, state="attested", approval_mode=mode)
            await self.accepted(session.close())
            await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
        self.session_launches("codex")
        self.assertNotIn("turn/start", self.codex_methods())

    @needs_debug_core
    async def test_codex_review_notifications_are_correlated_and_observation_only(self):
        mode = "auto_review"
        second_turn = "00000000-0000-7000-8000-0000000000a2"

        def review(*args, **params):
            return codex_review(self.workspace, *args, **params)

        begin, confirm = codex_turn(7, "Observe reviews")
        other_command = {"type": "command", "source": "unifiedExec", "cwd": str(self.workspace),
                         "command": "printf different"}
        other_network = {"type": "networkAccess", "host": "other.invalid", "target": "other.invalid:443",
                         "port": 443, "protocol": "https"}
        scenario = self.codex_start(
            *codex_ready(self.workspace), begin, *([review("a", "inProgress")] * 48),
            {"touch": "replays-written"}, {"wait_for_file": "confirm-turn"}, confirm,
            review("a", "denied", threadId="foreign"), review("a", "aborted", turnId="foreign"),
            review("b", "inProgress"), review("d", "inProgress", None),
            review("a", "denied", "foreign-target"), review("a", "approved", completedAtMs=None),
            review("a", "denied", action=other_command), review("d", "denied", None, action=other_network),
            review("unknown", "approved", action={"type": "unknown"}),
            review("a", "approved"), review("a", "denied"), review("a", "inProgress"),
            review("b", "denied"), review("c", "timedOut", None), review("d", "aborted", None),
            codex_notification("guardianWarning", threadId="foreign", message="Foreign warning"),
            codex_notification("guardianWarning", message="é" * 3000),
            {"wait_for_file": "review-checked"}, codex_completed(),
            *codex_turn(8, "New turn", second_turn), review("a", "denied"),
            review("a", "approved", turnId=second_turn), codex_completed(turn_id=second_turn),
            {"touch": "reviews-written"}, mode=mode,
        )
        async with self.codex_session(scenario, approval_mode=mode) as (session, events):
            await self.accepted(session.send("Observe reviews"))
            await self.written("replays-written")
            (self.root / "confirm-turn").touch()
            opened = await self.until(events, TurnStarted)
            observed = [await anext(events) for _ in range(8)]
            starts, verdicts, warning = observed[:3], observed[3:7], observed[7]
            self.assertTrue(all(isinstance(event, ApprovalReviewStarted) for event in starts))
            self.assertTrue(all(isinstance(event, ApprovalReviewCompleted) for event in verdicts))
            self.assertEqual([event.status for event in verdicts], ["approved", "denied", "timed_out", "aborted"])
            self.assertEqual([event.call_id for event in starts], ["item-1", "item-1", None])
            self.assertEqual([event.call_id for event in verdicts], ["item-1", "item-1", None, None])
            self.assertEqual([event.review_id for event in starts], [verdicts[n].review_id for n in (0, 1, 3)])
            self.assertEqual(len({event.review_id for event in verdicts}), 4)
            self.assertTrue(all(event.turn_id == opened.turn_id for event in starts + verdicts))
            self.assertIsInstance(warning, SessionNotice)
            self.assertEqual((warning.reason, warning.message), ("guardian_warning", "é" * 2048))
            self.assertNotIn(warning.message, repr(warning))
            with self.assertRaises(SessionError) as rejected:
                await session.reply(verdicts[0].review_id, "accept")
            self.assertEqual(rejected.exception.code, "invalid_request")
            (self.root / "review-checked").touch()
            await self.until(events, TurnFinished, outcome="completed")
            await self.accepted(session.send("New turn"))
            next_review = await self.until(events, ApprovalReviewCompleted, status="approved")
            self.assertNotEqual(next_review.review_id, verdicts[0].review_id)
            self.assertNotEqual(next_review.turn_id, opened.turn_id)
            await self.until(events, TurnFinished, outcome="completed")
            await self.written("reviews-written")
            await self.accepted(session.close())
            await self.terminal(events, "closed", error=None)
        self.session_launches("codex")

    @needs_debug_core
    async def test_codex_elevated_start_resume_and_reopen_require_exact_attestation(self):
        for mode in ELEVATED_MODES:
            for entry in ("start", "resume", "reopen"):
                for valid in (False, True):
                    with self.subTest(mode=mode, entry=entry, valid=valid):
                        await self.check_codex_elevated_entry(mode, entry, valid)

    async def check_codex_elevated_entry(self, mode, entry, valid):
        resume, reopen = entry != "start", entry == "reopen"
        done = f"wrote-{mode}-{entry}-{valid}"
        opened = codex_opened(self.workspace, resume=resume, mode=mode)
        if not valid:
            if mode == "full_access":
                opened["sandbox"]["networkAccess"] = True  # Full access has an exact unit projection.
            else:
                opened["approvalsReviewer"] = "user"
        steps = []
        if valid:
            steps = [*codex_ready(self.workspace), *(codex_loaded(codex_thread(self.workspace)) if resume else []),
                     *codex_turn(8 if resume else 7, "After attestation"), codex_completed(), {"touch": done}]
        candidate = self.codex_start(*steps, resume=resume, opened=opened, mode=mode)
        legacy = self.codex_start(*codex_ready(self.workspace), *codex_turn(7, "Before reopen"),
                                  codex_completed(), {"touch": done + "-legacy"})
        full = mode == "full_access"
        options = ({"approval_mode": "ask"} if reopen else
                   {"approval_mode": mode, "resume_session_id": CODEX_ID if resume else None,
                    "acknowledge_unrestricted": full})
        before = len(self.codex_methods())
        async with self.codex_session(legacy if reopen else candidate,
                                      **options) as (session, events):
            if reopen:
                await self.accepted(session.send("Before reopen"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written(done + "-legacy")
                if full:
                    launches_before = launches(self.root, "codex")
                    rejection = await session.set_approval_mode(mode)
                    self.assertEqual(rejection.outcome, "rejected")
                    self.assert_ack_error(rejection.error)
                    self.assertEqual(launches(self.root, "codex"), launches_before)
                write_scenario(self.root / "codex.scenario.json", candidate, "codex.observations.jsonl")
                result = await session.set_approval_mode(mode, acknowledge_unrestricted=full)
                self.assertEqual((result.outcome, result.error and result.error.code),
                                 ("accepted", None) if valid else ("rejected", "unsupported_setting"))
            if valid:
                await self.until(events, SessionState, state="attested", approval_mode=mode, native_session_id=CODEX_ID)
                await self.accepted(session.send("After attestation"))
                await self.until(events, TurnFinished, outcome="completed")
                await self.written(done)
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)
            else:
                terminal = await self.terminal(events, "failed")
                self.assertEqual(terminal.error.code, "unsupported_setting")
        methods = self.codex_methods()[before:]
        self.assertEqual(methods.count("thread/start"), int(reopen or not resume))
        self.assertEqual(methods.count("thread/resume"), int(resume))
        self.assertEqual(methods.count("thread/read"), int(resume and valid))
        self.assertEqual(methods.count("turn/start"), int(valid) + int(reopen))
        self.session_launches("codex")

    @needs_debug_core
    async def test_codex_unacknowledged_full_access_open_or_resume_never_spawns(self):
        for resume in (None, CODEX_ID):
            async with self.codex_session(codex_scenario(self.workspace),
                                          approval_mode="full_access", resume_session_id=resume) as (_, events):
                self.assert_ack_error((await self.terminal(events, "failed")).error)
        self.assertEqual(launches(self.root, "codex"), [])

    @needs_debug_core
    async def test_codex_refuses_managed_profiles_before_open(self):
        for requirements in ({"allowedPermissionProfiles": {}}, {"defaultPermissions": "synthetic"}, []):
            with self.subTest(requirements=requirements):
                scenario = codex_scenario(self.workspace, *codex_preflight(self.home, requirements))
                async with self.codex_session(scenario) as (_, events):
                    result = await self.terminal(events, "failed", native_session_id=None)
                    self.assertEqual(result.error.code, "unsupported_setting")
                self.assertEqual(self.codex_methods()[-1], "configRequirements/read")
                self.assertNotIn("thread/start", self.codex_methods())

    @needs_debug_core
    async def test_codex_cold_resume_requires_same_connection_local_metadata(self):
        thread = codex_thread(self.workspace)
        local, = thread["environments"]
        remote = [{**local, "environmentId": "synthetic-remote"}]
        variants = [thread, {"id": CODEX_ID, "cwd": str(self.workspace)},
                    *[{**thread, "environments": environments} for environments in (
                        None, [], remote, [local, local],
                        [{**local, "runtimeWorkspaceRoots": [str(self.root)]}], [{**local, "cwd": str(self.root)}],
                    )], {**thread, "cwd": str(self.root)},
                    {**thread, "id": "00000000-0000-7000-8000-00000000c0df"}, None]
        for view in variants:
            with self.subTest(view=view):
                opened = codex_opened(self.workspace, resume=True)
                steps = []
                if view is None:
                    opened["thread"]["environments"] = remote
                else:
                    steps = [*codex_ready(self.workspace), *codex_loaded(view)]
                if view is thread:
                    steps += [*codex_turn(8, "Resumed"), native("codex.turn_completed")]
                scenario = self.codex_start(*steps, resume=True, opened=opened)
                begin = len(self.codex_methods())
                async with self.codex_session(scenario, resume_session_id=CODEX_ID) as (session, events):
                    if view is thread:
                        await self.accepted(session.send("Resumed"))
                        await self.until(events, TurnFinished, outcome="completed")
                        await self.accepted(session.close())
                        await self.terminal(events, "closed", native_session_id=CODEX_ID, error=None)
                    else:
                        result = await self.terminal(events, "failed", native_session_id=None)
                        self.assertEqual(result.error.code, "unsupported_setting")
                expected = (["thread/read", "turn/start"] if view is thread else
                            ["thread/resume"] if view is None else ["thread/read"])
                methods = self.codex_methods()[begin:]
                self.assertEqual(methods[-len(expected):], expected)
                self.assertEqual(methods.count("turn/start"), int(view is thread))

    @needs_debug_core
    async def test_codex_drift_refuses_approvals_before_or_after_start_acknowledgement(self):
        for mode in ("ask", *ELEVATED_MODES):
            for acknowledged in (False, True):
                with self.subTest(mode=mode, acknowledged=acknowledged):
                    await self.check_codex_drift(mode, acknowledged)
        self.assertEqual(self.codex_methods().count("turn/start"), 6)

    async def check_codex_drift(self, mode, acknowledged):
        opened = codex_opened(self.workspace, mode=mode)
        update = {name: opened[name] for name in ("cwd", "approvalPolicy", "approvalsReviewer", "activePermissionProfile")}
        update.update(sandboxPolicy=opened["sandbox"], environments=opened["thread"]["environments"])
        begin, started = codex_turn(7, "Check drift")
        interrupt = {"method": "turn/interrupt", "id": 8, "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}
        full = mode == "full_access"
        if full:
            drift = {**update, "approvalPolicy": "on-request"}
            requests = [codex_question(0), codex_question(1)]
            refusals = [expected({"id": n, "result": {"answers": {}}}, exact=True) for n in range(2)]
        else:
            drift = {**update, "approvalsReviewer": "user"} if mode == "auto_review" else None
            requests = [codex_command(0), codex_command(1, itemId="late")]
            refusals = [codex_decision(n, "decline") for n in range(2)]
        early = [started, codex_settings(update), requests[0], {"wait_for_file": "report-drift"}]
        scenario = self.codex_start(
            *codex_ready(self.workspace), begin, *(early if acknowledged else [requests[0]]),
            codex_settings(drift), requests[1],
            {**refusals[1], "defer": [interrupt, {"id": 0}]},
            {**refusals[0], "defer": [interrupt]},
            *([] if acknowledged else [started]),
            expected(interrupt, exact=True), {"send": {"id": 8, "result": {}}},
            {"touch": "drift-drained"}, codex_completed("interrupted"), mode=mode,
        )
        async with self.codex_session(scenario, approval_mode=mode,
                                      acknowledge_unrestricted=full) as (session, events):
            await self.accepted(session.send("Check drift"))
            if acknowledged:
                old = await self.until(events, ApprovalRequest, preview_complete=True)
                (self.root / "report-drift").touch()
            await self.written("drift-drained")
            result = await self.terminal(events, "failed", native_session_id=CODEX_ID)
            self.assertEqual(result.error.code, "unsupported_setting")
            with self.assertRaises(SessionError):
                await session.send("After drift")
            if acknowledged:
                with self.assertRaises(SessionError):
                    await session.reply(old.request_id, "accept")
        (self.root / "drift-drained").unlink()
        (self.root / "report-drift").unlink(missing_ok=True)

    @needs_debug_core
    async def test_codex_review_completions_use_the_interrupt_reserve_and_close_accounting(self):
        for closing in (False, True):
            with self.subTest(closing=closing):
                await self.check_codex_review_backpressure(closing)

    async def check_codex_review_backpressure(self, closing):
        full = asyncio.Event()
        capacity = 4
        mode = "auto_review"

        class ObservedQueue(SessionQueue):
            def __init__(self, session_ref, provider):
                super().__init__(session_ref, provider, frames=capacity)

            def can_read(self, **options):
                reading = super().can_read(**options)
                if not reading:
                    full.set()
                return reading

        def verdicts(start, count):
            return [codex_review(self.workspace, f"review-{n}", "denied") for n in range(start, start + count)]

        fill, done = f"fill-reviews-{closing}", f"reviews-drained-{closing}"
        scenario = self.codex_start(
            *codex_ready(self.workspace), *codex_turn(7, "Fill review queue"), {"wait_for_file": fill},
            *verdicts(0, capacity),
            *rpc("turn/interrupt", 8, {}, exact=True, threadId=CODEX_ID, turnId=CODEX_TURN),
            *verdicts(capacity, 6 if closing else 2),
            {"touch": done}, codex_completed("interrupted"), mode=mode,
        )
        async with self.client("codex", scenario) as client:
            with legacy_event_stream(), patch("agent_subprocess._session_api.SessionQueue", ObservedQueue):
                session = await self.open(client, "codex", approval_mode=mode)
            async with session:
                events = session.events()
                await self.until(events, SessionState)
                await self.accepted(session.send("Fill review queue"))
                await self.until(events, TurnStarted)
                (self.root / fill).touch()
                await asyncio.wait_for(full.wait(), BOUND / 2)
                if not closing:
                    await self.accepted(session.interrupt())
                    await self.written(done)
                    # Preserve the interrupt result and turn terminal in the reserve.
                    seen = [await anext(events) for _ in range(capacity + 4)]
                    self.assertEqual(sum(isinstance(event, TurnFinished) for event in seen), 1)
                    self.assertEqual(sum(isinstance(event, ApprovalReviewCompleted) for event in seen), 6)
                await self.accepted(session.close())
                await self.written(done)
                tail = [event async for event in events]
                self.assertEqual(tail[-1].result.status, "closed")
                notices = [event for event in tail if isinstance(event, SessionNotice)]
                if closing:
                    self.assertEqual(sum(isinstance(event, ApprovalReviewCompleted) for event in tail), 7)
                    self.assertEqual([(event.reason, event.count, event.core_count, event.sdk_count)
                                      for event in notices], [("events_discarded", 4, 0, 4)])
                else:
                    self.assertEqual(notices, [])
        self.session_launches("codex")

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
        async with self.client("codex", scenario) as client:
            with legacy_event_stream(), patch("agent_subprocess._session_api.SessionQueue", ObservedQueue):
                session = await self.open(client, "codex")
            async with session:
                events = session.events()
                await self.until(events, SessionState)
                await self.accepted(session.send("Fill queue"))
                await asyncio.wait_for(full.wait(), BOUND / 2)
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
