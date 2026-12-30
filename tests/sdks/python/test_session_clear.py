"""`/clear` in a chat: the conversation goes on in a new native session."""

import asyncio
from contextlib import asynccontextmanager

import test_native_sessions as sessions
from _binaries import needs_debug_core
from _scenarios import install_fake
from agent_subprocess import (
    AnswerSnapshot, ApprovalRequest, SessionFinished, SessionState, ToolCall, TurnFinished,
    TurnStarted,
)
from test_native_sessions import (
    CLAUDE_ID, claude_approval, claude_response, claude_scenario, expected, native,
)
from test_provider_turns import MINE, ended, notified, origin, said, user
from test_session_agents import claude_child_approval, started, task, wait_for_path

NEW_ID = "00000000-0000-4000-8000-000000000c2b"
THIRD_ID = "00000000-0000-4000-8000-000000000c3c"
# The real CLI names another ID here than the one its next `init` reports.
CONVERSATION_ID = "00000000-0000-4000-8000-000000000d0d"
WRITE = {"file_path": "made.txt", "content": "Synthetic"}
DENIED = {"behavior": "deny"}


def reset(session=CLAUDE_ID, prompt=None, trigger="clear"):
    return {"send": {"type": "conversation_reset", "trigger": trigger, "session_id": session,
                     "new_conversation_id": CONVERSATION_ID, "uuid": CONVERSATION_ID,
                     "user_message_uuid": MINE if prompt is None else prompt}}


def init(session, **fields):
    return native("claude.system_init", session_id=session, **fields)


def stop_task(agent):
    """The stop a reset sends for an agent that still runs."""
    return expected({"type": "control_request", "request_id": f"clear-{agent}",
                     "request": {"subtype": "stop_task", "task_id": agent}})


def confirmed(agent):
    return native("claude.control_success", response={"request_id": f"clear-{agent}"})


def cleared_result(session, number=1):
    return ended("", number, user_message_uuid=MINE, session_id=session, num_turns=0)


def clear(old=CLAUDE_ID, new=NEW_ID, before=(), number=1):
    """What the CLI sends for `/clear` while `old` is its session."""
    return [user("/clear", old), reset(old), *before, init(new), cleared_result(new, number)]


def message(text, session, number):
    return [user(text, session), init(session), said(text.lower(), user_message_uuid=MINE, session_id=session),
            ended(text.lower(), number, user_message_uuid=MINE, session_id=session)]


class ClearCase(sessions.NativeSessionCase):
    """How a chat with a `/clear` is scripted and read."""

    def script(self, *steps, first="First"):
        opening = [user(first, "default"), *message(first, CLAUDE_ID, 90)[1:]] if first else []
        return claude_scenario(self.workspace, "manual", *opening, *steps)

    @asynccontextmanager
    async def opened(self, script, **values):
        async with self.client("claude", script) as client:
            async with await self.open(client, "claude", **values) as session:
                yield client, session

    @asynccontextmanager
    async def holding(self, client):
        """Another writer of `NEW_ID`, which has its claim and lives until the block ends."""
        script = self.script(first=None)
        script["session"]["eof_timeout_ms"] = int(sessions.BOUND * 1000)
        install_fake(self.root, "claude", script)
        async with await self.open(client, "claude", resume_session_id=NEW_ID) as holder:
            await self.until(holder.events(), SessionState)  # reported only after the claim
            yield
            await self.accepted(holder.close())

    async def turn(self, session, events, text, answer=None):
        """Send `text` and read to the end of its turn: the states, texts, cards and the end."""
        await self.accepted(session.send(text))
        seen = []
        async for event in events:
            seen.append(event)
            if isinstance(event, ApprovalRequest) and answer:
                await self.accepted(session.reply(event.request_id, answer))
            if isinstance(event, TurnFinished):
                return seen
            self.assertNotIsInstance(event, SessionFinished, f"{event!r}")

    async def read(self, events, seen, *, ends, busy=False):
        """Read on into `seen` until it has `ends` turn ends and, if asked, the text "busy". Turns overlap,
        so their events come in no fixed order between them."""
        while (sum(isinstance(event, TurnFinished) for event in seen) < ends
               or busy and "busy" not in self.texts(seen)):
            event = await anext(events)
            self.assertNotIsInstance(event, SessionFinished, f"{event!r}")
            seen.append(event)

    def turns(self, seen):
        """Each turn in the order it started: whether the CLI started it, its texts and its outcome."""
        ends = {event.turn_id: event.outcome for event in seen if isinstance(event, TurnFinished)}
        return [(started.command_id is None,
                 self.texts([event for event in seen if getattr(event, "turn_id", None) == started.turn_id]),
                 ends.get(started.turn_id))
                for started in seen if isinstance(started, TurnStarted)]

    def states(self, seen):
        return [event.native_session_id for event in seen if isinstance(event, SessionState)]

    def texts(self, seen):
        return [event.text for event in seen if isinstance(event, AnswerSnapshot)]

    async def close(self, session, events, native_session_id=NEW_ID):
        await self.accepted(session.close())
        await self.terminal(events, "closed", error=None, native_session_id=native_session_id)

    def old_agent(self, script_tail, *, background_card=False, running=True):
        """A first turn that leaves a background agent, then `/clear`. An agent still
        `running` at the reset is stopped by it."""
        card = [claude_child_approval("held", **DENIED)[0]] if background_card else []
        script_tail = list(script_tail)
        if running and init(NEW_ID) in script_tail:
            at = script_tail.index(reset()) + 1
            script_tail[at:at] = [stop_task("task-1"), confirmed("task-1")]
        script = claude_scenario(
            self.workspace, "manual", user("First", "default"), init(CLAUDE_ID), *started(),
            said("first", user_message_uuid=MINE), ended("first", 90, user_message_uuid=MINE), *card,
            *script_tail,
        )
        return self.opened(script)


class ClearTest(ClearCase):
    async def ends_as_today(self, *steps, code="unsupported_setting", **expected_result):
        async with self.opened(self.script(*steps)) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.accepted(session.send("/clear"))
            result = (await self.until(events, SessionFinished)).result
            self.assertEqual((result.status, result.error.code), ("failed", code))
            for name, value in expected_result.items():
                self.assertEqual(getattr(result, name), value, name)

    @needs_debug_core
    async def test_clear_goes_on_in_the_new_session(self):
        script = self.script(*clear(), *message("Next", NEW_ID, 2))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(seen), self.texts(seen), seen[-1].outcome), ([NEW_ID], [], "completed"))
            seen = await self.turn(session, events, "Next")
            self.assertEqual((self.texts(seen), seen[-1].outcome), (["next"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_clear_as_the_first_message(self):
        script = self.script(user("/clear", "default"), reset(), init(NEW_ID), cleared_result(NEW_ID),
                             *message("Next", NEW_ID, 2), first=None)
        async with self.opened(script) as (_, session):
            events = session.events()
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(seen)[-1], seen[-1].outcome), (NEW_ID, "completed"))
            seen = await self.turn(session, events, "Next")
            self.assertEqual(seen[-1].outcome, "completed")
            await self.close(session, events)

    @needs_debug_core
    async def test_two_resets_in_a_row_report_both_identities(self):
        script = self.script(*clear(), *clear(NEW_ID, THIRD_ID, number=2))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            first = await self.turn(session, events, "/clear")
            second = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(first), self.states(second)), ([NEW_ID], [THIRD_ID]))
            await self.close(session, events, THIRD_ID)

    @needs_debug_core
    async def test_the_old_session_is_free_and_the_new_one_is_claimed(self):
        script = self.script(*clear())
        async with self.opened(script) as (client, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            async with await self.open(client, "claude", resume_session_id=NEW_ID) as other:
                result = (await self.until(other.events(), SessionFinished)).result
                self.assertEqual(result.error.code, "session_busy")
            async with await self.open(client, "claude", resume_session_id=CLAUDE_ID) as other:
                reported = await self.until(other.events(), SessionState)
                self.assertEqual(reported.native_session_id, CLAUDE_ID)
                await self.accepted(other.close())
            await self.close(session, events)

    @needs_debug_core
    async def test_a_new_id_that_another_writer_holds_ends_the_chat(self):
        script = self.script(*clear())
        async with self.client("claude", script) as client:
            async with self.holding(client):
                install_fake(self.root, "claude", script)
                async with await self.open(client, "claude") as session:
                    events = session.events()
                    await self.turn(session, events, "First")
                    await self.accepted(session.send("/clear"))
                    result = (await self.until(events, SessionFinished)).result
                    self.assertEqual((result.status, result.error.code, result.native_session_id),
                                     ("failed", "session_busy", None))

    @needs_debug_core
    async def test_a_reset_after_too_many_calls_ends_the_chat_without_the_old_id(self):
        blocks = [{"type": "tool_use", "id": f"call-{number}", "name": "Agent"} for number in range(4097)]
        said_calls = {"send": {"type": "assistant", "session_id": CLAUDE_ID, "message": {"content": blocks}}}
        await self.ends_as_today(said_calls, user("/clear", CLAUDE_ID), reset(), init(NEW_ID),
                                 native_session_id=None)

    @needs_debug_core
    async def test_a_reset_for_a_foreign_prompt_ends_the_chat(self):
        foreign = "00000000-0000-4000-8000-00000000f00d"
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(prompt=foreign), init(NEW_ID))

    @needs_debug_core
    async def test_a_stale_reset_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(session=THIRD_ID), init(NEW_ID))

    @needs_debug_core
    async def test_a_changed_id_without_a_reset_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), init(NEW_ID))

    @needs_debug_core
    async def test_a_result_without_the_new_init_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(), cleared_result(NEW_ID), code="protocol_error")

    @needs_debug_core
    async def test_an_approval_between_reset_and_init_is_denied(self):
        request = claude_approval("late", "Write", WRITE, **DENIED)
        request[1] = expected(claude_response("late", DENIED))
        script = self.script(*clear(before=request))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear", answer="allow")
            self.assertEqual([event for event in seen if isinstance(event, ApprovalRequest)], [])
            await self.close(session, events)

    @needs_debug_core
    async def test_what_the_new_session_said_before_its_init_is_shown_after_the_claim(self):
        early = said("early", user_message_uuid=MINE, session_id=NEW_ID)
        async with self.opened(self.script(*clear(before=[early]))) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(seen), self.texts(seen)), ([NEW_ID], ["early"]))
            await self.close(session, events)

    async def answers_after_clear(self, *steps, first=("/clear",)):
        """A background agent, `/clear`, then `Next` with `steps` inside its turn."""
        script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), user("Next", NEW_ID),
                  init(NEW_ID), *steps, said("next", user_message_uuid=MINE, session_id=NEW_ID),
                  ended("next", 3, user_message_uuid=MINE, session_id=NEW_ID)]
        async with self.old_agent(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            seen = await self.turn(session, events, "Next", answer="allow")
            self.assertEqual([event for event in seen if isinstance(event, ApprovalRequest)], [])
            self.assertEqual((self.texts(seen), seen[-1].outcome), (["next"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_an_agent_without_a_start_in_the_new_session_gets_no_card(self):
        request = claude_child_approval("ghost", agent="task-9", **DENIED)
        request[1] = expected(claude_response("ghost", DENIED))
        await self.answers_after_clear(*request)

    @needs_debug_core
    async def test_a_reset_that_names_the_old_session_again_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(), init(CLAUDE_ID), cleared_result(CLAUDE_ID))

    @needs_debug_core
    async def test_a_reset_to_a_cleared_session_ends_the_chat(self):
        script = self.script(*clear(), user("/clear", NEW_ID), reset(NEW_ID), init(CLAUDE_ID),
                             cleared_result(CLAUDE_ID, number=2))
        async with self.opened(script) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            await self.accepted(session.send("/clear"))
            result = (await self.until(events, SessionFinished)).result
            self.assertEqual((result.status, result.error.code), ("failed", "unsupported_setting"))

    @needs_debug_core
    async def test_an_init_of_another_prompt_ends_the_chat(self):
        other = "00000000-0000-4000-8000-00000000f00d"
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(), init(NEW_ID, user_message_uuid=other),
                                 cleared_result(NEW_ID))

    @needs_debug_core
    async def test_another_reset_trigger_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(trigger="resume"), init(NEW_ID))

    @needs_debug_core
    async def test_a_second_reset_before_the_init_ends_the_chat(self):
        await self.ends_as_today(user("/clear", CLAUDE_ID), reset(), reset(), init(NEW_ID), code="protocol_error")

    @needs_debug_core
    async def test_the_new_session_shows_nothing_before_its_claim(self):
        leak = said("leak", user_message_uuid=MINE, session_id=NEW_ID)
        script = self.script(user("/clear", CLAUDE_ID), reset(), init(NEW_ID), leak, {"touch": "sent"},
                             cleared_result(NEW_ID))
        gate = self.root / "gate"
        gate.mkdir()
        (gate / "resume").touch()
        hooks = {sessions.HOOK_PREFIX + "EXIT_GATE": f"claude-store-attest:{gate}"}
        async with self.client("claude", script, **hooks) as client:
            async with await self.open(client, "claude") as session:
                events = session.events()
                await self.turn(session, events, "First")
                (gate / "resume").unlink()
                (gate / "exited").unlink(missing_ok=True)
                await self.accepted(session.send("/clear"))
                self.assertTrue(await wait_for_path(gate / "exited", sessions.BOUND))
                await self.written("sent")
                await asyncio.sleep(0.5)
                async with self.holding(client):
                    (gate / "resume").touch()
                    seen = []
                    async for event in events:
                        seen.append(event)
                        if isinstance(event, SessionFinished):
                            break
                    self.assertEqual((self.texts(seen), seen[-1].result.error.code), ([], "session_busy"))

    @needs_debug_core
    async def test_an_open_tool_call_of_the_old_session_ends_at_the_reset(self):
        async with self.old_agent([user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID)]) as (_, session):
            events = session.events()
            first = await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear")
            ends = [(event.call_id, event.status, event.turn_id) for event in seen if isinstance(event, ToolCall)]
            self.assertEqual(ends, [("toolu-1", "failed", first[-1].turn_id)])
            await self.close(session, events)

    @needs_debug_core
    async def test_the_cleared_session_reopens_after_closing(self):
        script = self.script(*clear())
        async with self.opened(script) as (client, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            await self.close(session, events)
            async with await self.open(client, "claude", resume_session_id=NEW_ID) as other:
                reported = await self.until(other.events(), SessionState)
                self.assertEqual(reported.native_session_id, NEW_ID)
                await self.accepted(other.close())

    @needs_debug_core
    async def test_a_shown_card_of_an_old_agent_ends_at_the_reset(self):
        denied = expected(claude_response("held", DENIED))
        async with self.old_agent([user("/clear"), reset(), denied, init(NEW_ID), cleared_result(NEW_ID)],
                                        background_card=True) as (_, session):
            events = session.events()
            # The card may come before or after the end of its turn.
            first = await self.turn(session, events, "First")
            if not any(isinstance(event, ApprovalRequest) for event in first):
                await self.until(events, ApprovalRequest)
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((self.states(seen), seen[-1].outcome), ([NEW_ID], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_a_late_request_of_an_old_agent_is_denied(self):
        request = claude_child_approval("late", **DENIED)
        request[1] = expected(claude_response("late", DENIED))
        stale = task("task_started", task_type="local_agent", tool_use_id="toolu-1")
        async with self.old_agent([user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID),
                                         user("Next", NEW_ID), init(NEW_ID), stale, *request,
                                         said("next", user_message_uuid=MINE, session_id=NEW_ID),
                                         ended("next", 3, user_message_uuid=MINE, session_id=NEW_ID)]) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            await self.turn(session, events, "/clear")
            seen = await self.turn(session, events, "Next", answer="allow")
            self.assertEqual([event for event in seen if isinstance(event, ApprovalRequest)], [])
            self.assertEqual((self.texts(seen), seen[-1].outcome), (["next"], "completed"))
            await self.close(session, events)

    @needs_debug_core
    async def test_nothing_held_of_the_old_session_shows_again(self):
        # An answer without the message's ID is held while background work runs.
        async with self.old_agent([user("/clear"), said("stale"), reset(), init(NEW_ID),
                                         cleared_result(NEW_ID), *message("Next", NEW_ID, 3)]) as (_, session):
            events = session.events()
            await self.turn(session, events, "First")
            seen = await self.turn(session, events, "/clear")
            seen += await self.turn(session, events, "Next")
            self.assertEqual(self.texts(seen), ["next"])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_result_of_a_left_run_completes_no_turn_of_the_cli(self):
        unnamed = {"origin": {"runId": "run-1"}}
        unknown = {"origin": {"kind": "other", "runId": "run-1"}}
        for name, left in (("background", origin()), ("no kind", unnamed), ("unknown kind", unknown)):
            with self.subTest(origin=name):
                script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), init(NEW_ID),
                          said("busy", session_id=NEW_ID), ended("late", 4, session_id=NEW_ID, **left)]
                async with self.old_agent(script) as (_, session):
                    events, seen = session.events(), []
                    await self.turn(session, events, "First")
                    await self.accepted(session.send("/clear"))
                    await self.read(events, seen, ends=2)
                    self.assertEqual(self.turns(seen),
                                     [(False, [], "completed"), (True, ["busy"], "interrupted")])
                    await self.close(session, events)

    @needs_debug_core
    async def test_a_result_of_a_left_run_neither_answers_nor_ends_a_turn_of_the_user(self):
        other = "00000000-0000-4000-8000-00000000f00d"
        unknown = {"origin": {"kind": "other", "runId": "run-1"}}
        for name, left, cli in (("named, CLI turn", {**origin(), "user_message_uuid": MINE}, True),
                                ("named", {**origin(), "user_message_uuid": MINE}, False),
                                ("unknown kind, other ID", {**unknown, "user_message_uuid": other}, True)):
            with self.subTest(result=name):
                busy = [init(NEW_ID), said("busy", session_id=NEW_ID)] if cli else []
                script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), *busy, user("Next", NEW_ID),
                          ended("stale", 4, session_id=NEW_ID, **left),
                          said("next", user_message_uuid=MINE, session_id=NEW_ID),
                          ended("next", 5, user_message_uuid=MINE, session_id=NEW_ID)]
                async with self.old_agent(script) as (_, session):
                    events, seen = session.events(), []
                    await self.turn(session, events, "First")
                    await self.accepted(session.send("/clear"))
                    await self.read(events, seen, ends=1, busy=cli)
                    await self.accepted(session.send("Next"))
                    await self.read(events, seen, ends=2 + cli)
                    own = [(False, [], "completed"), (False, ["next"], "completed")]
                    if cli:
                        own.insert(1, (True, ["busy"], "interrupted"))
                    self.assertEqual(self.turns(seen), own)
                    await self.close(session, events)

    @needs_debug_core
    async def test_a_result_of_a_left_run_changes_nothing_without_a_turn_of_the_cli(self):
        shell = {"task_id": "shell", "run_id": "run-2", "session_id": NEW_ID}
        script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), user("Next", NEW_ID), init(NEW_ID),
                  task("task_started", task_type="local_bash", **shell),
                  task("task_notification", status="completed", **shell),
                  ended("stale", 4, session_id=NEW_ID, **origin()), said("other", session_id=NEW_ID),
                  ended("other", 5, session_id=NEW_ID, **origin("run-2")),
                  said("next", user_message_uuid=MINE, session_id=NEW_ID),
                  ended("next", 6, user_message_uuid=MINE, session_id=NEW_ID)]
        async with self.old_agent(script) as (_, session):
            events, seen = session.events(), []
            await self.turn(session, events, "First")
            await self.accepted(session.send("/clear"))
            await self.read(events, seen, ends=1)
            await self.accepted(session.send("Next"))
            await self.read(events, seen, ends=3)
            self.assertEqual(self.turns(seen), [(False, [], "completed"), (False, ["next"], "completed"),
                                                (True, ["other"], "completed")])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_foreign_result_that_names_a_left_run_ends_nothing(self):
        foreign = ended("stale", 4, session_id=THIRD_ID, **origin())
        turns = []
        for number in (5, 6):
            turns += [init(NEW_ID), said(f"busy {number}", session_id=NEW_ID), foreign,
                      ended("done", number, session_id=NEW_ID, **origin("run-9"))]
        script = [user("/clear"), reset(), init(NEW_ID), cleared_result(NEW_ID), *turns]
        async with self.old_agent(script) as (_, session):
            events, seen = session.events(), []
            await self.turn(session, events, "First")
            await self.accepted(session.send("/clear"))
            await self.read(events, seen, ends=3)
            self.assertEqual(self.turns(seen), [(False, [], "completed"), (True, ["busy 5"], "completed"),
                                                (True, ["busy 6"], "completed")])
            await self.close(session, events)

    @needs_debug_core
    async def test_a_cli_turn_open_at_the_reset_ends_as_interrupted(self):
        script = [*notified(), init(CLAUDE_ID), said("busy"), user("/clear"), reset(), init(NEW_ID),
                  cleared_result(NEW_ID), *message("Next", NEW_ID, 3)]
        async with self.old_agent(script, running=False) as (_, session):
            events = session.events()
            first = await self.turn(session, events, "First")
            # The CLI's own turn may start before the end of the first turn is out.
            if "busy" not in self.texts(first):
                await self.until(events, AnswerSnapshot, text="busy")
            # The CLI's own turn ends at the reset, before the turn of the command.
            seen = await self.turn(session, events, "/clear")
            self.assertEqual((seen[-1].outcome, seen[-1].follows_turn_id), ("interrupted", None))
            end = await self.until(events, TurnFinished)
            self.assertEqual(end.outcome, "completed")
            seen = await self.turn(session, events, "Next")
            self.assertEqual(self.texts(seen), ["next"])
            await self.close(session, events)
