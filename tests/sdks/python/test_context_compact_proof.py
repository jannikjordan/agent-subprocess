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
    codex_opened, codex_preflight, codex_scenario, native,
)

OTHER_SESSION = "00000000-0000-4000-8000-00000000beef"
NEW_ID = "00000000-0000-4000-8000-000000000c2b"
OTHER_TURN = "00000000-0000-7000-8000-00000000d0d0"
WINDOW_VARIABLE = "CLAUDE_CODE_AUTO_COMPACT_WINDOW"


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

    @needs_debug_core
    async def test_a_new_session_has_to_list_the_command_again(self):
        for listed in ([], ["compact"]):
            after = [command(NEW_ID), compacting(), verdict("success", session_id=NEW_ID),
                     answered(3, session_id=NEW_ID), asked(1)] if listed else [asked(1)]
            script = claude_chat(
                self.workspace, claude_input("/clear"),
                {"send": {"type": "conversation_reset", "trigger": "clear", "session_id": CLAUDE_ID,
                          "new_conversation_id": NEW_ID, "uuid": NEW_ID, "user_message_uuid": {"$var": "prompt"}}},
                native("claude.system_init", session_id=NEW_ID, slash_commands=listed),
                answered(1, session_id=NEW_ID, num_turns=0, user_message_uuid={"$var": "prompt"}),
                *after,
            )
            script["session"]["script"][2]["capture"] = {"prompt": "/uuid"}

            async def use(session, events):
                await self.one(session, events, session.send("/clear"))
                if not listed:
                    return await self.refused(session, "unsupported_operation", UNADVERTISED)
                await self.one(session, events)

            with self.subTest(listed=listed):
                await self.session("claude", script, use)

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
    async def test_only_the_end_of_the_started_item_is_a_success(self):
        script = codex_compaction_script(self, *compaction(
            7, COMPACT_TURN, codex_item("completed", COMPACT_TURN, item="another"),
            codex_completed(turn_id=COMPACT_TURN)))

        async def use(session, events):
            return await self.one(session, events)

        seen = await self.session("codex", script, use)
        self.assertEqual(shown(seen), [("started", "requested"), ("failed", "requested"), ("turn", "failed")])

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
