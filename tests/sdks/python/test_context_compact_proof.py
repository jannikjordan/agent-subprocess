"""What proves a compaction: only evidence of this very turn is a success, and
whatever stays unexplained fails. Also the settings' way to the CLI and to an
older core."""

import unittest

import test_native_sessions as sessions
from _binaries import needs_debug_core
from _scenarios import launches
from agent_subprocess import SessionError
from test_chat_check import ChatFixture, _LINE, answer
from test_context_compact import (
    BUILTIN, COMPACT_TURN, UNADVERTISED, CompactCase, claude_chat, codex_compaction_script, command, compaction,
    reply, requested, started,
)
from test_context_events import answered, asked, boundary, codex_item, compacting, record, shown, verdict
from test_core_check import _HELLO
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, claude_input, codex_completed, codex_config, codex_notification, codex_open,
    codex_opened, codex_preflight, codex_scenario, codex_turn, native,
)

OTHER_SESSION = "00000000-0000-4000-8000-00000000beef"
NEW_ID = "00000000-0000-4000-8000-000000000c2b"
OTHER_TURN = "00000000-0000-7000-8000-00000000d0d0"
WINDOW_VARIABLE = "CLAUDE_CODE_AUTO_COMPACT_WINDOW"


def started_in(session):
    """A compaction that begins in another session."""
    return record("status", 1, session_id=session, status="compacting")


def manual(session):
    """The boundary of a requested compaction in another session."""
    return record("compact_boundary", 3, session_id=session, compact_metadata={"trigger": "manual"})


class ClaudeProofTest(CompactCase):
    async def compact_ends(self, *frames, result=None):
        """One `compact()` in a fresh chat: what the CLI says before its result."""
        script = claude_chat(self.workspace, command(), compacting(), *frames,
                             answered(1, **(result or {})), asked(1))

        async def use(session, events):
            await self.accepted(session.compact())
            seen = []
            async for event in events:
                seen.append(event)
                if getattr(event, "state", None) == "attested":
                    break
            (self.root / "attested").touch()
            return seen + await self.read(events)

        (self.root / "attested").unlink(missing_ok=True)
        seen = await self.session("claude", script, use)
        return self.finish(seen).outcome

    @needs_debug_core
    async def test_only_an_own_verdict_of_this_turn_and_a_good_result_succeed(self):
        attested = [native("claude.system_init"), {"wait_for_file": "attested"}]
        good = verdict("success")
        cases = {
            "own": ([good, *attested, boundary("manual")], None, "completed"),
            "another session": ([verdict("success", session_id=OTHER_SESSION), *attested], None, "failed"),
            "another prompt": ([verdict("success", user_message_uuid="other"), *attested], None, "failed"),
            "a child's": ([*attested, verdict("success", parent_tool_use_id="toolu_child")], None, "failed"),
            "failed after success": ([good, verdict("failed", 7), *attested], None, "failed"),
            "success after failed": ([verdict("failed"), verdict("success", 7), *attested], None, "failed"),
            "a failed result": ([good, *attested, boundary("manual")],
                                {"subtype": "error_during_execution", "is_error": True}, "failed"),
        }
        for name, (frames, result, outcome) in cases.items():
            with self.subTest(name):
                self.assertEqual(await self.compact_ends(*frames, result=result), outcome)

    async def refused_after_a_turn(self, **init):
        script = claude_chat(self.workspace, claude_input("First"), native("claude.system_init", **init),
                             answered(1), asked(1))

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            await self.refused(session, "unsupported_operation", UNADVERTISED)

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_a_name_taken_in_another_inventory_refuses_it(self):
        for name, init in {"a skill": {"skills": ["compact"]},
                           "a second command": {"slash_commands": ["compact", "compact"]}}.items():
            with self.subTest(name):
                await self.refused_after_a_turn(**init)

    def cleared(self, init, *after, commands=(BUILTIN,)):
        """A chat that runs `/clear`; `init` names what the new session lists."""
        script = claude_chat(
            self.workspace, claude_input("/clear"),
            {"send": {"type": "conversation_reset", "trigger": "clear", "session_id": CLAUDE_ID,
                      "new_conversation_id": NEW_ID, "uuid": NEW_ID, "user_message_uuid": {"$var": "prompt"}}},
            native("claude.system_init", session_id=NEW_ID, **init),
            answered(1, session_id=NEW_ID, num_turns=0, user_message_uuid={"$var": "prompt"}), *after,
            commands=commands,
        )
        script["session"]["script"][2]["capture"] = {"prompt": "/uuid"}
        return script

    @needs_debug_core
    async def test_after_clear_the_new_session_has_to_offer_the_command(self):
        after = [command(NEW_ID), started_in(NEW_ID), verdict("success", session_id=NEW_ID),
                 manual(NEW_ID), answered(3, session_id=NEW_ID), asked(1)]
        custom = [{"name": "compact", "source": "project"}]
        cases = {
            "offers it": ({}, [BUILTIN], True),
            "does not list it": ({"slash_commands": ["rename"]}, [BUILTIN], False),
            "a skill takes it": ({"skills": ["compact"]}, [BUILTIN], False),
            "the process never had its own": ({}, custom, False),
        }
        for name, (init, commands, offered) in cases.items():
            script = self.cleared(init, *(after if offered else [asked(1)]), commands=commands)

            async def use(session, events):
                await self.one(session, events, session.send("/clear"))
                if not offered:
                    return await self.refused(session, "unsupported_operation", UNADVERTISED)
                self.assertEqual(self.finish(await self.one(session, events)).outcome, "completed")

            with self.subTest(name):
                await self.session("claude", script, use)

    @needs_debug_core
    async def test_a_later_inventory_replaces_an_earlier_one_and_rename_stays(self):
        script = self.cleared(
            {"slash_commands": []}, claude_input("Next", NEW_ID), native("claude.system_init", session_id=NEW_ID),
            answered(2, session_id=NEW_ID), asked(1), command(NEW_ID), started_in(NEW_ID),
            verdict("success", session_id=NEW_ID), manual(NEW_ID), answered(3, session_id=NEW_ID), asked(2),
            commands=(BUILTIN, {"name": "rename", "builtin": True}),
        )

        async def use(session, events):
            await self.one(session, events, session.send("/clear"))
            await self.refused(session, "unsupported_operation", UNADVERTISED)
            title = await session.set_title(" padded ")
            self.assertEqual(title.error.code, "invalid_request", "rename is still offered")
            await self.one(session, events, session.send("Next"))
            self.assertEqual(self.finish(await self.one(session, events)).outcome, "completed")

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_a_list_that_names_another_origin_ends_the_proof_for_the_process(self):
        def changed(commands):
            return {"send": {"type": "system", "subtype": "commands_changed", "session_id": CLAUDE_ID,
                             "commands": commands}}

        script = claude_chat(
            self.workspace, claude_input("First"), native("claude.system_init"),
            changed([{"name": "compact", "source": "project"}]), changed([BUILTIN]), answered(1), asked(1),
        )

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            await self.refused(session, "unsupported_operation", UNADVERTISED)

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_a_name_without_a_verdict_is_never_a_success(self):
        # A project command added while the chat runs looks like the built-in.
        said = native("claude.assistant", message={"content": [{"type": "text", "text": "The project's text."}]})
        script = claude_chat(self.workspace, command(), native("claude.system_init"), said, answered(1), asked(1))
        seen = await self.session("claude", script, lambda session, events: self.one(session, events))
        self.assertEqual(self.finish(seen).outcome, "failed")

    @needs_debug_core
    async def test_only_the_order_the_cli_reports_is_a_success(self):
        said = [native("claude.system_init"), {"wait_for_file": "attested"}]
        good = verdict("success")
        cases = {
            "as recorded": ([good, *said, boundary("manual")], "completed"),
            "an automatic boundary": ([good, *said, boundary("auto")], "failed"),
            "a boundary without a trigger": ([good, *said, boundary(None)], "failed"),
            "no boundary": ([good, *said], "failed"),
            "a boundary ahead of the verdict": ([boundary("manual"), good, *said], "failed"),
            "a second verdict": ([good, verdict("success", 7), *said, boundary("manual")], "failed"),
            "a failure after the boundary": ([good, *said, boundary("manual"), verdict("failed", 7)], "failed"),
        }
        for name, (frames, outcome) in cases.items():
            with self.subTest(name):
                self.assertEqual(await self.compact_ends(*frames), outcome)

    @needs_debug_core
    async def test_records_that_do_not_fit_before_the_name_are_no_success(self):
        repeated = [compacting(number) for number in range(10, 16)]
        self.assertEqual(
            await self.compact_ends(*repeated, verdict("success"), verdict("failed", 7),
                                    native("claude.system_init"), {"wait_for_file": "attested"},
                                    boundary("manual")),
            "failed",
        )

    async def after_a_missing_verdict(self, *after, use_second):
        script = claude_chat(
            self.workspace, claude_input("First"), native("claude.system_init"), answered(1), asked(1),
            command(CLAUDE_ID), compacting(), answered(2), *after,
        )

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            self.assertEqual(self.finish(await self.one(session, events)).outcome, "failed")
            await use_second(session, events)

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_after_a_compaction_without_its_verdict_no_other_can_be_requested(self):
        async def refused(session, events):
            error = self.finish(await self.one(session, events)).error
            self.assertEqual((error.code, error.message), ("unsupported_operation",
                             "A compaction in this chat ended without its result. Close it and resume the session."))

        # A late success of the first could complete a second one.
        await self.after_a_missing_verdict(use_second=refused)

    @needs_debug_core
    async def test_an_ordinary_automatic_compaction_after_it_is_shown_whole(self):
        async def next_turn(session, events):
            seen = await self.one(session, events, session.send("Next"))
            self.assertEqual(shown(seen), [("started", "automatic"), ("completed", "automatic"),
                                           ("turn", "completed")])

        await self.after_a_missing_verdict(
            claude_input("Next", CLAUDE_ID), compacting(7), verdict("success", 8), boundary("auto", 9),
            answered(3), asked(2), use_second=next_turn,
        )

    @needs_debug_core
    async def test_an_inventory_ahead_of_initialize_still_counts(self):
        script = claude_chat(self.workspace, claude_input("First"), native("claude.system_init"), answered(1),
                             asked(1))
        script["session"]["script"].insert(1, {"send": {
            "type": "system", "subtype": "commands_changed", "session_id": CLAUDE_ID,
            "commands": [{"name": "compact", "source": "project"}]}})

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            await self.refused(session, "unsupported_operation", UNADVERTISED)

        await self.session("claude", script, use)

    @needs_debug_core
    async def test_nothing_is_shown_before_claude_names_the_session(self):
        script = claude_chat(
            self.workspace, command(), record("status", 8, status="compacting", session_id=OTHER_SESSION),
            verdict("failed", 9, session_id=OTHER_SESSION), compacting(), verdict("success"), native("claude.system_init"), boundary("manual"), answered(1),
            asked(1),
        )
        seen = await self.session("claude", script, lambda session, events: self.one(session, events))
        self.assertEqual(shown(seen), [("started", "requested"), ("completed", "requested"),
                                       ("turn", "completed")])

    @needs_debug_core
    async def test_the_compaction_ends_as_its_turn_does(self):
        script = claude_chat(
            self.workspace, command(), native("claude.system_init"), compacting(), verdict("success"),
            boundary("manual"), answered(1, subtype="error_during_execution", is_error=True), asked(1),
        )
        seen = await self.session("claude", script, lambda session, events: self.one(session, events))
        self.assertEqual(shown(seen), [("started", "requested"), ("failed", "requested"), ("turn", "failed")])

    @needs_debug_core
    async def test_the_users_own_window_variable_reaches_claude_beside_the_flag(self):
        script = claude_chat(self.workspace, claude_input("First"), native("claude.system_init"), answered(1),
                             asked(1))
        script["record_env"] = [WINDOW_VARIABLE]

        async def use(session, events):
            await self.one(session, events, session.send("First"))

        async with self.client("claude", script, **{WINDOW_VARIABLE: "120000"}) as client:
            async with await self.open(client, "claude", context_window=150000,
                                       env_passthrough=[WINDOW_VARIABLE]) as session:
                await use(session, session.events())
        [launch] = [item for item in launches(self.root, "claude") if item["kind"] == "session"]
        self.assertEqual(launch["env"][WINDOW_VARIABLE], "120000")
        self.assertEqual(launch["argv"][launch["argv"].index("--autocompact") + 1], "150000")


class CodexProofTest(CompactCase):
    async def chat_fails(self, *frames):
        """The chat ends, for a native turn may still run."""
        script = codex_compaction_script(self, requested(7), *frames)
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex") as session:
                await self.accepted(session.compact())
                seen = [event async for event in session.events()]
        self.assertEqual((seen[-1].result.status, seen[-1].result.error.code), ("failed", "protocol_error"))

    @needs_debug_core
    async def test_a_turn_beside_the_compaction_ends_the_chat(self):
        adopted = [reply(7), started(), codex_item("started", COMPACT_TURN)]
        cases = {
            "a turn after the adoption": [*adopted, started(OTHER_TURN)],
            "an item of another turn": [*adopted, codex_item("started", OTHER_TURN)],
            "a reply that names a turn": [{"send": {"id": 7, "result": {"turn": {"id": OTHER_TURN}}}}],
            "a refusal beside a started turn": [
                started(), {"send": {"id": 7, "error": {"code": -32601, "message": "Method not found"}}}],
        }
        for name, frames in cases.items():
            with self.subTest(name):
                await self.chat_fails(*frames)

    @needs_debug_core
    async def test_one_decision_makes_the_event_and_the_outcome(self):
        unnamed = {"type": "contextCompaction", "id": None}
        error = {"message": "No.", "codexErrorInfo": None, "additionalDetails": None}
        done = codex_completed(turn_id=COMPACT_TURN)
        broken = native("codex.turn_completed", params={
            "turn": {"$template": "codex.turn", "id": COMPACT_TURN, "status": "completed", "error": error}})
        cases = {
            "another item": [codex_item("started", COMPACT_TURN),
                             codex_item("completed", COMPACT_TURN, item="another"), done],
            "items without an ID": [
                *(codex_notification(f"item/{phase}", turnId=COMPACT_TURN, item=unnamed)
                  for phase in ("started", "completed")), done],
            "an error beside completed": [codex_item("started", COMPACT_TURN),
                                          codex_item("completed", COMPACT_TURN), broken],
        }
        for name, tail in cases.items():
            script = codex_compaction_script(self, requested(7), reply(7), started(), *tail)
            with self.subTest(name):
                seen = await self.session("codex", script, lambda session, events: self.one(session, events))
                self.assertEqual(shown(seen), [("started", "requested"), ("failed", "requested"),
                                               ("turn", "failed")])

    @needs_debug_core
    async def test_a_turn_replayed_at_start_stays_known(self):
        old = [started(OTHER_TURN), codex_completed(turn_id=OTHER_TURN)]
        script = codex_compaction_script(
            self, requested(8), reply(8), codex_item("completed", OTHER_TURN), *compaction(8)[2:],
            resume=True, replay=old,
        )
        seen = await self.session("codex", script, lambda session, events: self.one(session, events),
                                  resume_session_id=CODEX_ID)
        self.assertEqual(self.finish(seen).outcome, "completed")

    @needs_debug_core
    async def test_a_late_record_of_a_known_turn_beside_a_refusal_changes_nothing(self):
        script = codex_compaction_script(
            self, *codex_turn(7, "First"), codex_completed(), requested(8), codex_item("started"),
            {"send": {"id": 8, "error": {"code": -32601, "message": "Method not found"}}},
            *codex_turn(9, "Next", OTHER_TURN), codex_completed(turn_id=OTHER_TURN),
        )

        async def use(session, events):
            await self.one(session, events, session.send("First"))
            refused = self.finish(await self.one(session, events))
            self.assertEqual((refused.outcome, refused.error.code), ("failed", "unsupported_operation"))
            await self.one(session, events, session.send("Next"))

        await self.session("codex", script, use)

    @needs_debug_core
    async def test_a_turn_of_another_thread_before_the_chats_own_is_not_known(self):
        script = codex_compaction_script(self, *compaction(7))
        steps = script["session"]["script"]
        opened = next(index for index, step in enumerate(steps) if step.get("send", {}).get("id") == 4)
        steps.insert(opened, codex_notification(
            "turn/started", threadId="another-thread",
            turn={"$template": "codex.turn", "id": COMPACT_TURN, "status": "inProgress"}))
        seen = await self.session("codex", script, lambda session, events: self.one(session, events))
        self.assertEqual(self.finish(seen).outcome, "completed")

    @needs_debug_core
    async def test_an_automatic_item_without_an_id_ends_as_it_always_did(self):
        items = [codex_notification(f"item/{phase}", turnId=CODEX_TURN,
                                    item={"type": "contextCompaction", "id": None})
                 for phase in ("started", "completed")]
        script = codex_compaction_script(self, *codex_turn(7, "First"), *items, codex_completed())
        seen = await self.session("codex", script,
                                  lambda session, events: self.one(session, events, session.send("First")))
        self.assertEqual(shown(seen), [("started", "automatic"), ("completed", "automatic"),
                                       ("turn", "completed")])

    @needs_debug_core
    async def test_a_usage_report_ahead_of_the_turn_does_not_hide_it(self):
        part = dict.fromkeys(("totalTokens", "inputTokens", "cachedInputTokens", "outputTokens",
                              "reasoningOutputTokens"), 0)
        ahead = codex_notification("thread/tokenUsage/updated", turnId=COMPACT_TURN,
                                   tokenUsage={"total": part, "last": part, "modelContextWindow": 95000})
        script = codex_compaction_script(
            self, requested(7), reply(7), ahead, started(), codex_item("started", COMPACT_TURN),
            codex_item("completed", COMPACT_TURN), codex_completed(turn_id=COMPACT_TURN),
        )
        seen = await self.session("codex", script, lambda session, events: self.one(session, events))
        self.assertEqual(self.finish(seen).outcome, "completed")

    @needs_debug_core
    async def test_a_window_codex_refuses_at_open_has_its_own_code(self):
        cases = {
            "names the setting": (150000, "model_context_window could not be read", "unsupported_setting"),
            "another reason": (150000, "Something else", "provider_error"),
            "no window set": (None, "model_context_window could not be read", "provider_error"),
        }
        for name, (window, message, code) in cases.items():
            opening = codex_open(self.workspace, codex_opened(self.workspace), resume=False, mode="ask")
            if window:
                opening[0]["expect"]["params"]["config"]["model_context_window"] = window
            opening[1] = {"send": {"id": 4, "error": {"code": -32600, "message": message}}}
            script = codex_scenario(self.workspace, *codex_preflight(self.home),
                                    *codex_config(self.workspace, 3, "trusted"), *opening)
            with self.subTest(name):
                async with self.client("codex", script) as client:
                    async with await self.open(client, "codex", context_window=window) as session:
                        seen = [event async for event in session.events()]
                self.assertEqual(seen[-1].result.error.code, code)


class OlderCoreTest(ChatFixture, unittest.IsolatedAsyncioTestCase):
    async def ended(self, request=None):
        try:
            async with await self.opening(request) as session:
                return [event async for event in session.events()][-1].result.error
        except SessionError as error:
            return error

    async def test_a_core_without_compaction_is_refused_as_outdated(self):
        hello = {**_HELLO, "features": [name for name in _HELLO["features"] if name != "chat_compact"]}
        self.script(_LINE, hello=hello)
        error = await self.ended(self.request(context_window=200000))
        self.assertEqual(error.code, "core_error")
        self.assertEqual(self.sent(), [])

    async def test_an_unset_window_is_no_member_of_the_check(self):
        for window in (None, 200000):
            self.script(_LINE, answer(), _LINE)
            await self.ended(self.request(context_window=window))
            settings = self.sent()[0]
            self.assertEqual("context_window" in str(settings), window is not None, settings)


if __name__ == "__main__":
    unittest.main()
