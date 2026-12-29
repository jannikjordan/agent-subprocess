"""Context use and compactions of a chat, from fake CLIs with recorded frames."""

import asyncio
import unittest
from pathlib import Path
from unittest.mock import patch

import test_native_sessions as sessions
from _binaries import needs_debug_core
from _scenarios import observations
from agent_subprocess import CompactionUpdate, ContextUpdate, SessionFinished, TurnFinished, TurnStarted
from agent_subprocess._transport import handshake as _handshake
from test_native_sessions import (
    CLAUDE_ID, CODEX_ID, CODEX_TURN, claude_control, claude_input, claude_interrupt, claude_response,
    claude_scenario, codex_completed, codex_config, codex_loaded, codex_notification, codex_open, codex_opened, codex_thread,
    codex_preflight, codex_ready, codex_scenario, codex_turn, expected, native,
)

LONG = "Not enough messages to compact. " * 200
SECOND_TURN = "00000000-0000-7000-8000-0000000000a2"
CHILD = "00000000-0000-7000-8000-00000000c41d"


def record(subtype, number, **fields):
    return {"send": {"type": "system", "subtype": subtype, "session_id": CLAUDE_ID,
                     "uuid": f"00000000-0000-4000-8000-0000000002{number:02d}", **fields}}


def compacting(number=1):
    return record("status", number, status="compacting", compact_output_chars=0)


def verdict(result, number=2, **fields):
    return record("status", number, status=None, compact_result=result, **fields)


def boundary(trigger, number=3):
    return record("compact_boundary", number, compact_metadata={"trigger": trigger, "pre_tokens": 39043})


def hooks():
    """The user's `SessionStart:compact` hooks report inside an open compaction."""
    named = {"hook_id": "hook-1", "hook_name": "SessionStart:compact", "hook_event": "SessionStart"}
    return [record("hook_started", 4, **named), record("hook_response", 5, exit_code=0, outcome="success", **named)]


def answered(number, **fields):
    return native("claude.result", uuid=f"00000000-0000-4000-8000-0000000003{number:02d}", **fields)


def asked(number):
    return claude_control("get_context_usage", f"context-{number}")


def reading(number, used, window=200000):
    return {"send": claude_response(f"context-{number}", {"totalTokens": used, "maxTokens": window})}


def codex_usage(used, turn=CODEX_TURN, thread=CODEX_ID, window=95000):
    last = {"totalTokens": used, "inputTokens": used, "cachedInputTokens": 0, "outputTokens": 0,
            "reasoningOutputTokens": 0}
    total = {**last, "totalTokens": used + 40000, "inputTokens": used + 40000}
    return codex_notification("thread/tokenUsage/updated", threadId=thread, turnId=turn,
                              tokenUsage={"total": total, "last": last, "modelContextWindow": window})


def codex_item(phase, turn=CODEX_TURN, thread=CODEX_ID, item=None):
    return codex_notification(f"item/{phase}", threadId=thread, turnId=turn,
                              item={"type": "contextCompaction", "id": item or f"compact-{turn}"})


def codex_failed(message, turn=CODEX_TURN):
    error = {"message": message, "codexErrorInfo": "modelNotFound", "additionalDetails": None}
    return [codex_notification("thread/status/changed", status={"type": "systemError"}),
            codex_notification("error", turnId=turn, willRetry=False, error=error),
            native("codex.turn_completed", params={
                "turn": {"$template": "codex.turn", "id": turn, "status": "failed", "error": error}})]


def held(name):
    """Keep the fake here until the chat's steps reach the same name.

    A reading can arrive before the end of its turn, a newer one replaces one the
    core has not written yet, and a turn of Claude's own can start before the
    turn before it has ended. The hold fixes which of these a test sees.
    """
    return {"wait_for_file": name}


def shown(events):
    """The events of this feature and the turn ends, in order."""
    rows = []
    for event in events:
        if isinstance(event, CompactionUpdate):
            rows.append((event.status, event.trigger))
        elif isinstance(event, ContextUpdate):
            rows.append(("context", event.used_tokens, event.window_tokens))
        elif isinstance(event, TurnFinished):
            rows.append(("turn", event.outcome))
    return rows


class ContextCase(sessions.NativeSessionCase):
    async def rest(self, events):
        return [event async for event in events]

    async def read(self, events, ends=1, contexts=0):
        """Read until that many turns ended and readings arrived."""
        seen = []
        async for event in events:
            seen.append(event)
            self.assertNotIsInstance(event, SessionFinished, f"{event!r}")
            ends -= isinstance(event, TurnFinished)
            contexts -= isinstance(event, ContextUpdate)
            if ends <= 0 and contexts <= 0:
                return seen
        self.fail(f"the stream ended: {seen!r}")

    async def chat(self, provider, scenario, turns, after=None):
        """Send each text and read its turn and reading; then close and read the rest.

        A path in place of a text sends nothing: it releases the fake's `held` step.
        """
        seen = []
        async with self.client(provider, scenario) as client:
            async with await self.open(client, provider) as session:
                events = session.events()
                for text, ends, contexts in turns:
                    if isinstance(text, Path):
                        text.touch()
                    else:
                        await self.accepted(session.send(text))
                    if after:
                        await after(session, events, seen)
                    seen += await self.read(events, ends, contexts)
                await self.accepted(session.close())
                seen += [event async for event in events]
        self.assertEqual((seen[-1].result.status, seen[-1].result.error), ("closed", None))
        return seen


class ClaudeContextTest(ContextCase):
    def requests(self):
        """The IDs of the context requests the CLI received, asked for or not."""
        received = (entry.get("received", {}) for entry in observations(self.root, "claude"))
        return [frame["request_id"] for frame in received
                if frame.get("request", {}).get("subtype") == "get_context_usage"]

    def script(self, *steps):
        return claude_scenario(self.workspace, "manual", claude_input("First", "default"),
                               native("claude.system_init"), *steps)

    async def one_turn(self, *steps, text="First"):
        script = claude_scenario(self.workspace, "manual", claude_input(text, "default"),
                                 native("claude.system_init"), *steps, asked(1))
        return await self.chat("claude", script, [(text, 1, 0)])

    @needs_debug_core
    async def test_an_automatic_compaction_with_hook_records_and_a_reading(self):
        script = self.script(compacting(), *hooks(), verdict("success"), boundary("auto"), answered(1),
                             asked(1), held("ended"), reading(1, 16194, 100000))
        seen = await self.chat("claude", script, [("First", 1, 0), (self.root / "ended", 0, 1)])
        self.assertEqual(shown(seen), [("started", "automatic"), ("completed", "automatic"),
                                       ("turn", "completed"), ("context", 16194, 100000)])
        self.assertIsNone(next(e for e in seen if isinstance(e, ContextUpdate)).turn_id)

    @needs_debug_core
    async def test_the_users_compact_text_learns_its_trigger_at_the_end(self):
        seen = await self.one_turn(compacting(), verdict("success"), native("claude.system_init"),
                                   boundary("manual"), answered(1), text="/compact")
        self.assertEqual(shown(seen), [("started", None), ("completed", "requested"), ("turn", "completed")])

    @needs_debug_core
    async def test_a_failure_has_no_trigger_and_a_bounded_message(self):
        seen = await self.one_turn(compacting(), verdict("failed", compact_error=LONG), answered(1))
        self.assertEqual(shown(seen), [("started", "automatic"), ("failed", None), ("turn", "completed")])
        failure = [e for e in seen if isinstance(e, CompactionUpdate)][-1]
        self.assertEqual(failure.message, LONG[:4096])
        self.assertNotIn("Not enough", repr(failure))

    @needs_debug_core
    async def test_two_compactions_and_one_end_for_each_missing_one(self):
        cases = {
            "two": ([compacting(1), verdict("success", 2), boundary("auto", 3), compacting(4),
                     verdict("failed", 5, compact_error="too_few_groups")], [
                        ("started", "automatic"), ("completed", "automatic"), ("started", "automatic"),
                        ("failed", None)]),
            "no verdict": ([compacting()], [("started", "automatic"), ("failed", "automatic")]),
            "no boundary": ([compacting(), verdict("success")],
                            [("started", "automatic"), ("completed", "automatic")]),
        }
        for name, (records, rows) in cases.items():
            with self.subTest(name):
                seen = await self.one_turn(*records, answered(1))
                self.assertEqual(shown(seen), [*rows, ("turn", "completed")])

    @needs_debug_core
    async def test_a_repeated_failed_verdict_does_not_end_the_next_compaction(self):
        first = [compacting(1), verdict("failed", 2, compact_error="too_few_groups")]
        seen = await self.one_turn(*first, compacting(4), first[1], verdict("success", 5), boundary("auto", 6),
                                   answered(1))
        self.assertEqual(shown(seen), [("started", "automatic"), ("failed", None), ("started", "automatic"),
                                       ("completed", "automatic"), ("turn", "completed")])

    @needs_debug_core
    async def test_an_interrupt_ends_an_automatic_compaction_as_interrupted(self):
        script = self.script(
            compacting(), *claude_interrupt(1), verdict("failed", compact_error="aborted"),
            native("claude.result_interrupted", terminal_reason="aborted_streaming"), asked(1),
        )

        async def stop(session, events, seen):
            async for event in events:
                seen.append(event)
                if isinstance(event, CompactionUpdate):
                    break
            await self.accepted(session.interrupt())

        seen = await self.chat("claude", script, [("First", 1, 0)], stop)
        self.assertEqual(shown(seen), [("started", "automatic"), ("interrupted", None), ("turn", "interrupted")])
        self.assertIsNone([e for e in seen if isinstance(e, CompactionUpdate)][-1].message)

    @needs_debug_core
    async def test_close_and_process_exit_end_an_open_compaction(self):
        closing = [*claude_interrupt(1), native("claude.result_interrupted")]
        for name, tail, status in (("close", closing, "interrupted"), ("exit", [{"exit": 1}], "failed")):
            with self.subTest(name):
                async with self.client("claude", self.script(compacting(), *tail)) as client:
                    async with await self.open(client, "claude") as session:
                        await self.accepted(session.send("First"))
                        events, seen = session.events(), []
                        async for event in events:
                            seen.append(event)
                            if isinstance(event, CompactionUpdate) and event.status == "started" and name == "close":
                                await session.close()
                self.assertEqual(shown(seen)[:2], [("started", "automatic"), (status, "automatic")])
                self.assertEqual(shown(seen)[2][0], "turn")

    @needs_debug_core
    async def test_a_slow_reader_still_gets_both_ends_at_close(self):
        deltas = [native("claude.stream_event", event={"delta": {"text": "x" * 2000}})] * 1500
        script = self.script(compacting(), *deltas, {"touch": "flooded"})
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                await self.accepted(session.send("First"))
                await self.written("flooded")
                await session.close()
                seen = [event async for event in session.events()]
        # The unread turn can end by the backlog or by the close; either way the pair arrives.
        start, end = [row for row in shown(seen) if row[0] != "turn"]
        outcome = next(row[1] for row in shown(seen) if row[0] == "turn")
        self.assertEqual(start, ("started", "automatic"))
        self.assertEqual(end, ("interrupted" if outcome == "interrupted" else "failed", "automatic"))

    @needs_debug_core
    async def test_a_turn_claude_starts_by_itself_settles_its_own_compaction(self):
        origin = {"kind": "task-notification", "producer": "session-task", "runId": "run-1"}
        script = self.script(answered(1), held("ended"), native("claude.system_init"), compacting(),
                             verdict("success"), answered(2, origin=origin))
        seen = await self.chat("claude", script, [("First", 1, 0), (self.root / "ended", 1, 0)])
        self.assertEqual(shown(seen), [("turn", "completed"), ("started", "automatic"),
                                       ("completed", "automatic"), ("turn", "completed")])
        own = [e for e in seen if isinstance(e, (CompactionUpdate, TurnFinished))]
        self.assertEqual(len({e.turn_id for e in own[1:]}), 1)
        self.assertNotEqual(own[0].turn_id, own[1].turn_id)

    @needs_debug_core
    async def test_a_status_record_of_another_mode_fails_the_chat_before_it_is_placed(self):
        # The record starts a turn of Claude's own, which takes it.
        other = record("status", 1, status="compacting", permissionMode="bypassPermissions")
        script = self.script(answered(1), native("claude.system_init"), other, {"touch": "sent"})
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                await self.written("sent")
                seen = await asyncio.wait_for(self.rest(events), 10)
        self.assertEqual((seen[-1].result.status, seen[-1].result.error.code),
                         ("failed", "unsupported_setting"))

    @needs_debug_core
    async def test_without_the_consent_a_record_starts_no_turn_of_claudes_own(self):
        script = self.script(answered(1), native("claude.system_init"), compacting(), {"touch": "sent"})
        with patch.object(_handshake, "CHAT_CONTEXT_FEATURE", "absent"):
            async with self.client("claude", script) as client:
                async with await self.open(client, "claude") as session:
                    events = session.events()
                    await self.accepted(session.send("First"))
                    await self.written("sent")
                    await asyncio.sleep(0.5)
                    await self.accepted(session.close())
                    seen = [event async for event in events]
        self.assertEqual(sum(isinstance(event, TurnStarted) for event in seen), 1, seen)

    @needs_debug_core
    async def test_an_interrupted_turn_of_claudes_own_ends_its_compaction_as_interrupted(self):
        script = self.script(
            answered(1), held("ended"), native("claude.system_init"), compacting(), *claude_interrupt(1),
            verdict("failed", compact_error="aborted"), native("claude.result_interrupted"),
        )

        async def stop(session, events, seen):
            async for event in events:
                seen.append(event)
                if isinstance(event, CompactionUpdate):
                    break
            await self.accepted(session.interrupt())

        async with self.client("claude", script) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.accepted(session.send("First"))
                seen = await self.read(events)
                (self.root / "ended").touch()
                await stop(session, events, seen)
                seen += await self.read(events)
                await self.accepted(session.close())
        self.assertEqual(shown(seen), [("turn", "completed"), ("started", "automatic"),
                                       ("interrupted", None), ("turn", "interrupted")])

    @needs_debug_core
    async def test_an_error_reply_ends_the_asking(self):
        script = self.script(
            answered(1), asked(1),
            {"send": {"type": "control_response", "response": {
                "request_id": "context-1", "subtype": "error", "error": "Unsupported"}}},
            claude_input("Second", CLAUDE_ID), answered(2), claude_input("Third", CLAUDE_ID), answered(3),
        )
        seen = await self.chat("claude", script, [("First", 1, 0), ("Second", 1, 0), ("Third", 1, 0)])
        self.assertEqual(shown(seen), [("turn", "completed")] * 3)
        self.assertEqual(self.requests(), ["context-1"])

    @needs_debug_core
    async def test_a_late_reply_and_two_turns_never_mix_readings(self):
        script = self.script(
            answered(1), asked(1), claude_input("Second", CLAUDE_ID), answered(2),
            # The reply to the first turn's request arrives after the second turn.
            held("ended"), reading(1, 10), asked(2), held("shown"), reading(2, 20), reading(1, 30),
            claude_input("Third", CLAUDE_ID), answered(3), asked(3),
        )
        seen = await self.chat("claude", script, [
            ("First", 1, 0), ("Second", 1, 0), (self.root / "ended", 0, 1), (self.root / "shown", 0, 1),
            ("Third", 1, 0)])
        self.assertEqual(shown(seen), [("turn", "completed"), ("turn", "completed"), ("context", 10, 200000),
                                       ("context", 20, 200000), ("turn", "completed")])
        self.assertEqual(self.requests(), ["context-1", "context-2", "context-3"])

    @needs_debug_core
    async def test_an_sdk_without_the_consent_sees_nothing_new(self):
        script = self.script(compacting(), verdict("success"), boundary("auto"), answered(1),
                             claude_input("Second", CLAUDE_ID), answered(2))
        with patch.object(_handshake, "CHAT_CONTEXT_FEATURE", "absent"):
            seen = await self.chat("claude", script, [("First", 1, 0), ("Second", 1, 0)])
        self.assertEqual(shown(seen), [("turn", "completed")] * 2)
        self.assertEqual(self.requests(), [])


class CodexContextTest(ContextCase):
    def script(self, *steps, resume=False, replay=()):
        opened = codex_opened(self.workspace, resume=resume)
        open_thread = codex_open(self.workspace, opened, resume=resume, mode="ask")
        return codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *open_thread, *replay, *codex_ready(self.workspace),
            *(codex_loaded(codex_thread(self.workspace)) if resume else []), *steps,
        )

    @needs_debug_core
    async def test_a_compaction_between_tool_calls_stays_in_the_turn_and_a_childs_is_ignored(self):
        script = self.script(
            *codex_turn(7, "First"), codex_usage(20842), held("first"),
            codex_item("started", turn="child-turn", thread=CHILD), codex_usage(5, "child-turn", CHILD),
            codex_item("started"), codex_usage(20850), held("second"), codex_item("completed"),
            codex_item("completed", turn="child-turn", thread=CHILD), codex_usage(20850), codex_usage(17966),
            codex_completed(),
        )
        seen = await self.chat("codex", script, [
            ("First", 0, 1), (self.root / "first", 0, 1), (self.root / "second", 1, 1)])
        self.assertEqual(shown(seen), [
            ("context", 20842, 95000), ("started", "automatic"), ("context", 20850, 95000),
            ("completed", "automatic"), ("context", 17966, 95000), ("turn", "completed")])

    @needs_debug_core
    async def test_a_failed_compaction_names_its_error_and_the_next_turn_works(self):
        script = self.script(
            *codex_turn(7, "First"), codex_item("started"), *codex_failed("Error running remote compact task"),
            *codex_turn(8, "Second", SECOND_TURN), codex_item("started", SECOND_TURN),
            codex_item("completed", SECOND_TURN), codex_completed(turn_id=SECOND_TURN),
        )
        seen = await self.chat("codex", script, [("First", 1, 0), ("Second", 1, 0)])
        self.assertEqual(shown(seen), [
            ("started", "automatic"), ("failed", "automatic"), ("turn", "failed"),
            ("started", "automatic"), ("completed", "automatic"), ("turn", "completed")])
        failure = [e for e in seen if isinstance(e, CompactionUpdate)][1]
        self.assertEqual(failure.message, "Error running remote compact task")

    @needs_debug_core
    async def test_an_interrupted_compaction_has_no_completed_item(self):
        script = self.script(
            *codex_turn(7, "First"), codex_item("started"),
            expected({"method": "turn/interrupt", "id": 8, "params": {"threadId": CODEX_ID, "turnId": CODEX_TURN}}),
            {"send": {"id": 8, "result": {}}}, codex_completed("interrupted"),
        )

        async def stop(session, events, seen):
            async for event in events:
                seen.append(event)
                if isinstance(event, CompactionUpdate):
                    break
            await self.accepted(session.interrupt())

        seen = await self.chat("codex", script, [("First", 1, 0)], stop)
        self.assertEqual(shown(seen), [
            ("started", "automatic"), ("interrupted", "automatic"), ("turn", "interrupted")])

    @needs_debug_core
    async def test_the_end_of_another_item_ends_nothing(self):
        script = self.script(
            *codex_turn(7, "First"), codex_item("started", item="one"), codex_item("completed", item="one"),
            codex_item("started", item="two"), codex_item("completed", item="one"),
            codex_item("started", item="one"), codex_completed(),
        )
        seen = await self.chat("codex", script, [("First", 1, 0)])
        self.assertEqual(shown(seen), [
            ("started", "automatic"), ("completed", "automatic"), ("started", "automatic"),
            ("failed", "automatic"), ("turn", "completed")])

    @needs_debug_core
    async def test_a_repeated_start_of_an_older_item_does_not_hide_the_next_compaction(self):
        items = [step for item in ("one", "two") for step in (codex_item("started", item=item),
                                                             codex_item("completed", item=item))]
        script = self.script(
            *codex_turn(7, "First"), *items, codex_item("started", item="one"),
            codex_item("started", item="three"), codex_item("completed", item="three"), codex_completed(),
        )
        seen = await self.chat("codex", script, [("First", 1, 0)])
        pair = [("started", "automatic"), ("completed", "automatic")]
        self.assertEqual(shown(seen), [*pair, *pair, *pair, ("turn", "completed")])

    @needs_debug_core
    async def test_a_resume_reports_the_replayed_reading(self):
        script = self.script(resume=True, replay=[codex_usage(30000, window=66500)])
        async with self.client("codex", script) as client:
            async with await self.open(client, "codex", resume_session_id=CODEX_ID) as session:
                events = session.events()
                context = await self.until(events, ContextUpdate)
                self.assertEqual((context.used_tokens, context.window_tokens, context.turn_id),
                                 (30000, 66500, None))
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)


if __name__ == "__main__":
    unittest.main()
