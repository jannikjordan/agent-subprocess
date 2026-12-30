"""compact() and context_window of a chat, from fake CLIs with recorded frames."""

import asyncio
import unittest

import test_context_events as recorded
import test_native_sessions as sessions
from _binaries import needs_debug_core
from _scenarios import observations
from agent_subprocess import (
    AnswerDelta, AnswerSnapshot, CompactionUpdate, SessionState, TurnFinished, TurnStarted,
)
from test_context_events import (
    CHILD, SECOND_TURN, answered, asked, boundary, codex_failed, codex_item, codex_usage, compacting, reading,
    shown, verdict,
)
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, CONTROL_TIMEOUT_HOOK, claude_input, claude_interrupt, claude_scenario, codex_completed,
    codex_config, codex_loaded, codex_notification, codex_open, codex_opened, codex_preflight, codex_ready,
    codex_scenario, codex_thread, codex_turn, expected, native,
)

COMPACT_TURN = "00000000-0000-7000-8000-0000000000c1"
OTHER_TURN = "00000000-0000-7000-8000-0000000000c2"
BUILTIN = {"name": "compact", "builtin": True}
NOTHING = "Not enough messages to compact."
UNADVERTISED = "Claude did not advertise a local compact command."


def claude_chat(workspace, *steps, commands=(BUILTIN,)):
    scenario = claude_scenario(workspace, "manual", *steps)
    scenario["session"]["script"][1]["send"]["response"]["response"]["commands"] = list(commands)
    return scenario


def command(thread="default"):
    return claude_input("/compact", thread)


def reported():
    """Claude names its session after the verdict, before the answer."""
    return native("claude.system_init")


def attested():
    """Hold the result of a failing turn until the session is verified: the
    core asks for a reading only then."""
    return [reported(), {"wait_for_file": "attested"}]


def started(turn=COMPACT_TURN):
    return codex_notification("turn/started", turn={"$template": "codex.turn", "id": turn, "status": "inProgress"})


def requested(number):
    return expected({"method": "thread/compact/start", "id": number, "params": {"threadId": CODEX_ID}}, exact=True)


def reply(number):
    return {"send": {"id": number, "result": {}}}


def compaction(number, turn=COMPACT_TURN, *tail):
    """One `compact()` turn as Codex reported it: the reply, the turn, its item."""
    return [requested(number), reply(number), started(turn), codex_item("started", turn),
            *(tail or (codex_item("completed", turn), codex_completed(turn_id=turn)))]


def codex_compaction_script(case, *steps, resume=False, replay=(), window=None):
    """A Codex chat opened in `case`'s workspace, then `steps`."""
    opened = codex_opened(case.workspace, resume=resume)
    open_thread = codex_open(case.workspace, opened, resume=resume, mode="ask")
    if window is not None:
        open_thread[0]["expect"]["params"]["config"]["model_context_window"] = window
    return codex_scenario(
        case.workspace, *codex_preflight(case.home), *codex_config(case.workspace, 3, "trusted"),
        *open_thread, *replay, *codex_ready(case.workspace),
        *(codex_loaded(codex_thread(case.workspace)) if resume else []), *steps,
    )


class CompactCase(recorded.ContextCase):
    async def one(self, session, events, command=None, contexts=0):
        """Accept one command and read its turn."""
        result = await self.accepted(command or session.compact())
        seen = await self.read(events, 1, contexts)
        turn = next(event for event in seen if isinstance(event, TurnStarted))
        self.assertEqual(turn.command_id, result.command_id)
        return seen

    async def session(self, provider, scenario, use, **values):
        """Run `use` on an open chat, then close it cleanly."""
        async with self.client(provider, scenario) as client:
            async with await self.open(client, provider, **values) as session:
                events = session.events()
                seen = await use(session, events)
                await self.accepted(session.close())
                rest = [event async for event in events]
        self.assertEqual((rest[-1].result.status, rest[-1].result.error), ("closed", None))
        return seen

    async def refused(self, session, code, message=None):
        result = await session.compact()
        self.assertEqual((result.outcome, result.error.code), ("rejected", code), result)
        if message:
            self.assertEqual(result.error.message, message)

    def finish(self, seen):
        return next(event for event in seen if isinstance(event, TurnFinished))


class ClaudeCompactTest(CompactCase):
    async def release(self, events):
        """Let the fake end its turn once the chat is attested."""
        seen = []
        async for event in events:
            seen.append(event)
            if isinstance(event, SessionState) and event.state == "attested":
                break
        (self.root / "attested").touch()
        return seen

    def assert_no_answer(self, seen):
        self.assertFalse([e for e in seen if isinstance(e, (AnswerDelta, AnswerSnapshot))])

    @needs_debug_core
    async def test_the_first_command_of_a_fresh_and_of_a_resumed_chat(self):
        for resume in (None, CLAUDE_ID):
            thread = resume or "default"
            script = claude_chat(
                self.workspace, command(thread), compacting(), verdict("success"), native("claude.system_init"),
                boundary("manual"), answered(1), asked(1), reading(1, 16194),
                claude_input("Next", CLAUDE_ID), answered(2), asked(2),
            )

            async def use(session, events):
                seen = await self.one(session, events, contexts=1)
                await self.one(session, events, session.send("Next"))
                return seen

            with self.subTest(resume=resume):
                seen = await self.session("claude", script, use, resume_session_id=resume)
                self.assertEqual(shown(seen), [("started", "requested"), ("completed", "requested"),
                                               ("turn", "completed"), ("context", 16194, 200000)])
                self.assertIsNone(self.finish(seen).usage_summary)
                self.assert_no_answer(seen)

    @needs_debug_core
    async def test_only_the_clis_verdict_is_a_success(self):
        failed = [compacting(), verdict("failed", compact_error=NOTHING), native("claude.system_init"),
                  {"wait_for_file": "attested"},
                  native("claude.assistant", message={"content": [{"type": "text", "text": NOTHING}]})]
        cases = {
            "failed": (failed, [("started", "requested"), ("failed", "requested")], "failed", NOTHING),
            "no verdict": ([compacting(), *attested()], [("started", "requested"), ("failed", "requested")],
                           "failed", None),
            "no record": (attested(), [], "failed", None),
            "no boundary": ([compacting(), verdict("success"), *attested()],
                            [("started", "requested"), ("failed", "requested")], "failed", None),
        }
        for name, (records, rows, outcome, message) in cases.items():
            script = claude_chat(self.workspace, command(), *records, answered(1), asked(1),
                                 claude_input("Next", CLAUDE_ID), answered(2), asked(2))

            async def use(session, events):
                await self.accepted(session.compact())
                seen = await self.release(events)
                seen += await self.read(events)
                await self.one(session, events, session.send("Next"))
                return seen

            (self.root / "attested").unlink(missing_ok=True)
            with self.subTest(name):
                seen = await self.session("claude", script, use)
                self.assertEqual(shown(seen), [*rows, ("turn", outcome)])
                error = self.finish(seen).error
                self.assertEqual(error and error.code, "provider_error" if outcome == "failed" else None)
                updates = [e for e in seen if isinstance(e, CompactionUpdate)]
                self.assertEqual(updates[-1].message if updates else None, message)
                self.assert_no_answer(seen)

    @needs_debug_core
    async def test_an_interrupt_ends_it_as_interrupted_and_nothing_runs_beside_it(self):
        script = claude_chat(
            self.workspace, command(CLAUDE_ID), compacting(), *claude_interrupt(1),
            # Claude names its session only now, so the stop is written once more.
            verdict("failed", compact_error="API Error: Request was aborted."), reported(),
            *claude_interrupt(1, again=1), *attested()[1:], answered(1), asked(1),
        )

        async def use(session, events):
            result = await self.accepted(session.compact())
            seen = [await self.until(events, CompactionUpdate, status="started")]
            self.assertEqual((await session.send("Too early")).error.code, "turn_active")
            await self.refused(session, "turn_active")
            # Its receipt comes with the end of the turn.
            stop = asyncio.create_task(session.interrupt())
            seen += await self.release(events)
            seen += await self.read(events)
            self.assertEqual((await stop).outcome, "accepted")
            return seen

        # A resumed chat: a fresh one shows nothing before Claude names its session.
        seen = await self.session("claude", script, use, resume_session_id=CLAUDE_ID)
        self.assertEqual(shown(seen), [("started", "requested"), ("interrupted", "requested"),
                                       ("turn", "interrupted")])
        self.assertIsNone([e for e in seen if isinstance(e, CompactionUpdate)][-1].message)

    @needs_debug_core
    async def test_a_turn_of_the_app_or_of_claude_refuses_it(self):
        origin = {"kind": "task-notification", "producer": "session-task", "runId": "run-1"}
        script = claude_chat(
            self.workspace, claude_input("First"), native("claude.system_init"), {"touch": "open"},
            {"wait_for_file": "refused-own"}, answered(1), asked(1), native("claude.system_init"),
            native("claude.assistant", message={"content": [{"type": "text", "text": "Background."}]}),
            {"wait_for_file": "refused-cli"}, answered(2, origin=origin), asked(2),
        )

        async def use(session, events):
            await self.accepted(session.send("First"))
            await self.written("open")
            await self.refused(session, "turn_active")
            (self.root / "refused-own").touch()
            await self.until(events, TurnFinished)
            await self.until(events, TurnStarted, command_id=None)
            await self.refused(session, "turn_active")
            (self.root / "refused-cli").touch()
            await self.until(events, TurnFinished)

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_a_cli_without_its_own_command_refuses_it_before_anything_is_sent(self):
        lists = {
            "missing": [{"name": "rename", "builtin": True}],
            "custom": [{"name": "compact", "description": "The user's own"}],
            "alias": [BUILTIN, {"name": "plugin", "aliases": ["compact"]}],
        }
        for name, commands in lists.items():
            script = claude_chat(self.workspace, claude_input("Still usable"), native("claude.system_init"),
                                 answered(1), asked(1), commands=commands)

            async def use(session, events):
                await self.refused(session, "unsupported_operation", UNADVERTISED)
                return await self.one(session, events, session.send("Still usable"))

            with self.subTest(name):
                seen = await self.session("claude", script, use)
                self.assertEqual(shown(seen), [("turn", "completed")])

    def windows(self):
        """The value of --autocompact at each launch of the chat."""
        return [argv[argv.index("--autocompact") + 1] if "--autocompact" in argv else None
                for argv in self.session_launches("claude")]

    @needs_debug_core
    async def test_the_window_is_named_at_start_reopen_and_resume_and_only_when_set(self):
        for window in (None, 150000):
            first = claude_chat(self.workspace, claude_input("First"), native("claude.system_init"), answered(1),
                                asked(1))
            (self.root / "claude.observations.jsonl").unlink(missing_ok=True)

            async def use(session, events):
                await self.one(session, events, session.send("First"))
                self.stage_claude("plan", "reopened")
                await self.accepted(session.set_approval_mode("plan"))
                await self.written("reopened")

            with self.subTest(window=window):
                await self.session("claude", first, use, context_window=window)
                second = claude_chat(self.workspace, claude_input("Again", CLAUDE_ID),
                                     native("claude.system_init"), answered(2), asked(1))

                async def again(session, events):
                    await self.one(session, events, session.send("Again"))

                await self.session("claude", second, again, context_window=window,
                                   resume_session_id=CLAUDE_ID)
                self.assertEqual(self.windows(), [None if window is None else str(window)] * 3)
            (self.root / "reopened").unlink(missing_ok=True)

    def stage_claude(self, mode, marker):
        sessions.NativeSessionTest.stage_claude(self, mode, marker)


class CodexCompactTest(CompactCase):
    def script(self, *steps, resume=False, replay=(), window=None):
        return codex_compaction_script(self, *steps, resume=resume, replay=replay, window=window)

    async def compacted(self, script, **values):
        return await self.session("codex", script, lambda session, events: self.one(session, events), **values)

    @needs_debug_core
    async def test_the_first_command_of_a_fresh_and_of_a_resumed_chat(self):
        for resume in (None, CODEX_ID):
            number = 8 if resume else 7
            script = self.script(*compaction(number), resume=bool(resume))
            with self.subTest(resume=resume):
                seen = await self.compacted(script, resume_session_id=resume)
                self.assertEqual(shown(seen), [("started", "requested"), ("completed", "requested"),
                                               ("turn", "completed")])
                self.assertIsNone(self.finish(seen).usage_summary)

    @needs_debug_core
    async def test_the_turn_is_taken_whether_it_starts_before_or_after_the_reply(self):
        script = self.script(
            requested(7), started(), codex_item("started", COMPACT_TURN), reply(7),
            codex_item("completed", COMPACT_TURN), codex_completed(turn_id=COMPACT_TURN),
        )
        seen = await self.compacted(script)
        self.assertEqual(shown(seen), [("started", "requested"), ("completed", "requested"), ("turn", "completed")])

    @needs_debug_core
    async def test_a_late_item_of_a_known_turn_and_a_childs_compaction_are_not_taken(self):
        late = codex_notification("item/completed", turnId=CODEX_TURN,
                                  item={"type": "subAgentActivity", "id": "late", "kind": "completed"})
        childs = [codex_item(phase, turn="child-turn", thread=CHILD) for phase in ("started", "completed")]
        script = self.script(
            *codex_turn(7, "First"), codex_completed(), requested(8), late, *childs, reply(8), late,
            started(), *childs, codex_item("started", COMPACT_TURN), codex_item("completed", COMPACT_TURN),
            codex_completed(turn_id=COMPACT_TURN),
        )

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            return await self.one(session, events)

        seen = await self.session("codex", script, use)
        self.assertEqual(shown(seen), [("started", "requested"), ("completed", "requested"), ("turn", "completed")])

    @needs_debug_core
    async def test_a_turn_without_a_proven_owner_fails_the_chat(self):
        own = codex_item("started", COMPACT_TURN)
        message = codex_notification("item/started", turnId=COMPACT_TURN,
                                     item={"type": "agentMessage", "id": "other", "text": ""})
        cases = {
            "two candidates": [started(), started(OTHER_TURN)],
            "another first item": [started(), message],
            "no item": [started(), codex_completed(turn_id=COMPACT_TURN)],
            "item of no started turn": [own],
        }
        for name, frames in cases.items():
            script = self.script(requested(7), reply(7), *frames)
            with self.subTest(name):
                async with self.client("codex", script) as client:
                    async with await self.open(client, "codex") as session:
                        await self.accepted(session.compact())
                        seen = [event async for event in session.events()]
                self.assertEqual(shown(seen), [("turn", "failed")])
                self.assertEqual((seen[-1].result.status, seen[-1].result.error.code),
                                 ("failed", "protocol_error"))

    @needs_debug_core
    async def test_an_interrupt_before_the_turn_is_known_is_sent_once_it_is(self):
        script = self.script(
            requested(7), reply(7), {"touch": "asked"}, {"wait_for_file": "stopped"}, started(),
            codex_item("started", COMPACT_TURN),
            expected({"method": "turn/interrupt", "id": 8,
                      "params": {"threadId": CODEX_ID, "turnId": COMPACT_TURN}}),
            {"send": {"id": 8, "result": {}}}, codex_completed("interrupted", COMPACT_TURN),
        )

        async def use(session, events):
            await self.accepted(session.compact())
            await self.written("asked")
            self.assertEqual((await session.send("Too early")).error.code, "turn_active")
            await self.refused(session, "turn_active")
            # The interrupt is acknowledged only once its turn is known.
            stop = asyncio.create_task(session.interrupt())
            await asyncio.sleep(0)  # The task writes its command first.
            # This command runs behind the interrupt and proves it was taken.
            await self.refused(session, "turn_active")
            (self.root / "stopped").touch()
            seen = await self.read(events)
            self.assertEqual((await stop).outcome, "accepted")
            return seen

        seen = await self.session("codex", script, use)
        self.assertEqual(shown(seen), [("started", "requested"), ("interrupted", "requested"),
                                       ("turn", "interrupted")])

    @needs_debug_core
    async def test_a_failed_or_unconfirmed_compaction_fails_its_turn_and_the_thread_stays_usable(self):
        cases = {
            "failed": (codex_failed("Unknown model", COMPACT_TURN), "Unknown model"),
            "no completed item": ([codex_completed(turn_id=COMPACT_TURN)], None),
        }
        for name, (tail, message) in cases.items():
            script = self.script(
                *compaction(7, COMPACT_TURN, *tail), *codex_turn(8, "Next", SECOND_TURN),
                codex_completed(turn_id=SECOND_TURN),
            )

            async def use(session, events):
                seen = await self.one(session, events)
                return seen + await self.one(session, events, session.send("Next"))

            with self.subTest(name):
                seen = await self.session("codex", script, use)
                self.assertEqual(shown(seen), [("started", "requested"), ("failed", "requested"),
                                               ("turn", "failed"), ("turn", "completed")])
                self.assertEqual(self.finish(seen).error.code, "provider_error")
                self.assertEqual([e for e in seen if isinstance(e, CompactionUpdate)][1].message, message)

    @needs_debug_core
    async def test_an_unknown_method_fails_the_turn_alone(self):
        for error in ({"code": -32601, "message": "Method not found"},
                      {"code": -32600, "message": "Invalid request: unknown variant `thread/compact/start`"}):
            script = self.script(requested(7), {"send": {"id": 7, "error": error}},
                                 *codex_turn(8, "Next"), codex_completed())

            async def use(session, events):
                seen = await self.one(session, events)
                await self.one(session, events, session.send("Next"))
                return seen

            with self.subTest(error["code"]):
                seen = await self.session("codex", script, use)
                self.assertEqual(shown(seen), [("turn", "failed")])
                self.assertEqual(self.finish(seen).error.code, "unsupported_operation")

    @needs_debug_core
    async def test_the_next_messages_usage_counts_that_turn_alone(self):
        def usage(turn, total):
            part = {"totalTokens": total, "inputTokens": total, "cachedInputTokens": 0, "outputTokens": 0,
                    "reasoningOutputTokens": 0}
            return codex_notification("thread/tokenUsage/updated", turnId=turn, tokenUsage={
                "total": part, "last": part, "modelContextWindow": 95000})

        script = self.script(
            *codex_turn(7, "First"), usage(CODEX_TURN, 1000), codex_completed(),
            *compaction(8, COMPACT_TURN, usage(COMPACT_TURN, 5000), codex_item("completed", COMPACT_TURN),
                        codex_completed(turn_id=COMPACT_TURN)),
            *codex_turn(9, "Second", SECOND_TURN), usage(SECOND_TURN, 5200), codex_completed(turn_id=SECOND_TURN),
        )

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            compact = self.finish(await self.one(session, events))
            second = self.finish(await self.one(session, events, session.send("Second")))
            return compact, second

        compact, second = await self.session("codex", script, use)
        self.assertIsNone(compact.usage_summary)
        self.assertEqual(second.usage_summary.input_tokens, 200)

    @needs_debug_core
    async def test_compaction_is_no_first_message_for_a_mode_change(self):
        script = self.script(*compaction(7))

        async def use(session, events):
            await self.one(session, events)
            self.assertEqual((await session.set_approval_mode("plan")).error.code, "unsupported_operation")

        await self.session("codex", script, use)

    @needs_debug_core
    async def test_the_window_is_named_at_start_and_resume(self):
        for resume in (None, CODEX_ID):
            script = self.script(resume=bool(resume), window=150000)
            with self.subTest(resume=resume):
                async def use(session, events):
                    return None

                await self.session("codex", script, use, resume_session_id=resume, context_window=150000)

    @needs_debug_core
    async def test_a_replayed_reading_under_another_window_is_not_shown(self):
        script = self.script(
            *codex_turn(8, "First"), codex_usage(20842), codex_completed(),
            resume=True, replay=[codex_usage(30000, window=66500)], window=150000,
        )

        async def use(session, events):
            return await self.one(session, events, session.send("First"))

        seen = await self.session("codex", script, use, resume_session_id=CODEX_ID, context_window=150000)
        self.assertEqual(shown(seen), [("context", 20842, 95000), ("turn", "completed")])


class WindowRefusalTest(CompactCase):
    async def refusal(self, provider, scenario, window):
        """The refusal ends the chat's event stream, before the CLI is asked for a session."""
        async with self.client(provider, scenario) as client:
            async with await self.open(client, provider, context_window=window) as session:
                seen = [event async for event in session.events()]
            _, claude = await client.list_providers(operation="interactive")
        self.assertEqual(self.session_launches(provider), [])
        self.assertEqual((seen[-1].result.status, len(seen)), ("failed", 1))
        return seen[-1].result.error.code, claude

    @needs_debug_core
    async def test_an_unusable_window_is_refused_before_any_session_start(self):
        cases = [(provider, value, "invalid_request") for provider in ("claude", "codex")
                 for value in (0, -1, 1.5, "200000", True)]
        cases.append(("claude", 99999, "unsupported_setting"))
        for provider, value, code in cases:
            scenario = claude_chat(self.workspace) if provider == "claude" else codex_scenario(self.workspace)
            with self.subTest(provider=provider, value=value):
                self.assertEqual((await self.refusal(provider, scenario, value))[0], code)

    @needs_debug_core
    async def test_a_cli_without_the_flag_is_refused_and_reported_alike(self):
        scenario = {**claude_chat(self.workspace), "help": {"omit": ["--autocompact"]}}
        code, claude = await self.refusal("claude", scenario, 200000)
        window = next(status for status in claude.feature_status(
            operation="interactive", selected=("context_window",)) if status.name == "context_window")
        self.assertEqual((code, window.name, window.available, window.code),
                         ("unsupported_setting", "context_window", False, "unsupported_setting"))

    @needs_debug_core
    async def test_both_features_are_reported_for_a_chat(self):
        async with self.client("claude", claude_chat(self.workspace)) as client:
            _, claude = await client.list_providers(operation="interactive")
        found = {status.name: status for status in claude.feature_status(
            operation="interactive", selected=("context_window", "compact"))}
        self.assertTrue(found["context_window"].available and found["compact"].available)
        self.assertIn("cli_commands", found["compact"].deferred_checks)

    @needs_debug_core
    async def test_a_compaction_codex_never_reports_ends_at_the_control_deadline(self):
        script = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *codex_open(self.workspace, codex_opened(self.workspace), resume=False, mode="ask"),
            *codex_ready(self.workspace), requested(7), reply(7), {"expect_eof": True},
        )
        async with self.client("codex", script, **{CONTROL_TIMEOUT_HOOK: "codex-turn-start:500"}) as client:
            async with await self.open(client, "codex") as session:
                await self.accepted(session.compact())
                seen = [event async for event in session.events()]
        self.assertEqual(shown(seen), [("turn", "failed")])
        self.assertEqual((seen[-1].result.status, seen[-1].result.error.code), ("failed", "provider_error"))


if __name__ == "__main__":
    unittest.main()
