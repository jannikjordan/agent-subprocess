"""Unit tests for SDK-side interactive backpressure."""

import json
import unittest

from _repository import REPOSITORY

from agent_subprocess._session_queue import SessionQueue
from agent_subprocess._codec.errors import WireError
from agent_subprocess._protocol_tables import MAX_COMPACTION_PLACES


def _event(kind, turn_id="t1", **data):
    return {"kind": kind, "turn_id": turn_id, "data": data, "sequence": 1}


class SessionQueueTest(unittest.TestCase):
    def test_identity_reports_survive_a_saturated_close_drain(self):
        identity = {**_event("session", None, native_session_id="s"), "sequence": 1}
        queue = SessionQueue("s1", "claude", frames=2, window_bytes=2)
        for _ in range(2):
            queue.offer({**_event("answer_snapshot"), "sequence": 1}, 1)
        queue.begin_close("c1")
        queue.offer({**_event("answer_snapshot"), "sequence": 1}, 1)
        self.assertTrue(queue.offer(identity, 1))
        queue.offer({**_event("command_result", None, command_id="c1"), "sequence": 9}, 1)
        self.assertTrue(queue.offer(identity, 1))
        queue.finish()
        kinds = []
        while (event := queue.pop()) is not None:
            kinds.append(event["kind"])
        self.assertEqual(kinds.count("session"), 2)

    def test_an_identity_report_that_does_not_fit_fails_the_delivery(self):
        identity = {**_event("session", None, native_session_id="s"), "sequence": 1}
        queue = SessionQueue("s1", "claude", frames=2, window_bytes=2)
        for _ in range(2):
            queue.offer(identity, 1)
        queue.begin_close("c1")
        queue.offer({**_event("command_result", None, command_id="c1"), "sequence": 9}, 1)
        accepted = 2
        with self.assertRaises(WireError) as error:
            for _ in range(3):
                queue.offer(identity, 1)
                accepted += 1
        self.assertEqual(error.exception.code, "consumer_stalled")
        queue.finish()
        delivered = 0
        while (event := queue.pop()) is not None:
            delivered += event["kind"] == "session"
        self.assertEqual(delivered, accepted)

    @staticmethod
    def queue():
        return SessionQueue("s1", "claude", frames=2, window_bytes=8)

    @staticmethod
    def compaction(sequence, turn_id, status="started"):
        return {**_event("compaction", turn_id, status=status), "sequence": sequence}

    @staticmethod
    def drain(queue):
        queue.finish()
        delivered = []
        while (event := queue.pop()) is not None:
            delivered.append(event)
        return delivered

    def full(self, queue):
        """Two protected frames fill the window."""
        frames = [{**_event("turn_finished", f"t{number}"), "sequence": number} for number in (1, 2)]
        for frame in frames:
            self.assertTrue(queue.offer(frame, 4))
        return frames

    def test_overlapping_compactions_do_not_stop_a_drain_of_a_full_queue(self):
        overlapping = [self.compaction(3, "t3"), self.compaction(4, "t4"),
                       self.compaction(5, "t3", "completed"), self.compaction(6, "t4", "interrupted")]
        for drain in ("begin_close", "commands_done"):
            with self.subTest(drain=drain):
                queue = self.queue()
                frames = self.full(queue)
                queue.begin_close("c1") if drain == "begin_close" else queue.commands_done()
                for frame in overlapping:
                    self.assertTrue(queue.offer(frame, 4))
                self.assertEqual(self.drain(queue), frames + overlapping)

    def test_the_lane_of_a_drain_holds_as_many_frames_as_the_core_has_places(self):
        queue = self.queue()
        queue.begin_close("c1")
        for number in range(MAX_COMPACTION_PLACES):
            self.assertTrue(queue.offer(self.compaction(number, "t1"), 4))
        with self.assertRaises(WireError) as error:
            queue.offer(self.compaction(MAX_COMPACTION_PLACES, "t1"), 4)
        self.assertEqual(error.exception.code, "consumer_stalled")

    def test_the_window_holds_for_the_end_of_a_compaction_before_a_drain(self):
        queue = self.queue()
        queue.offer(self.compaction(1, "t1"), 4)
        queue.offer({**_event("turn_finished", "t0"), "sequence": 2}, 4)
        with self.assertRaises(WireError) as error:
            queue.offer(self.compaction(3, "t1", "completed"), 4)
        self.assertEqual(error.exception.code, "core_error")

    def test_a_context_reading_is_dropped_by_a_full_draining_queue(self):
        reading = {**_event("context", None), "sequence": 3}
        queue = self.queue()
        self.full(queue)
        queue.commands_done()
        self.assertTrue(queue.offer(reading, 4))
        self.assertNotIn(reading, self.drain(queue))

    def test_a_queued_context_reading_makes_way_for_a_protected_frame_in_a_drain(self):
        queue = self.queue()
        queue.offer({**_event("context", None), "sequence": 1}, 4)
        frames = [{**_event("turn_finished", f"t{number}"), "sequence": number} for number in (2, 3)]
        queue.offer(frames[0], 4)
        queue.commands_done()
        self.assertTrue(queue.offer(frames[1], 4))
        self.assertEqual(self.drain(queue)[:2], frames)

    def test_a_waiting_context_reading_makes_way_for_every_required_frame_in_a_drain(self):
        reading, finished, snapshot = (
            {**_event(kind, turn), "sequence": number} for number, (kind, turn) in
            enumerate((("context", None), ("turn_finished", "t0"), ("answer_snapshot", "t1")), 1))
        # Full by frames, then by bytes.
        for frames, window_bytes, size in ((2, 100, 1), (4, 8, 4)):
            queue = SessionQueue("s1", "claude", frames=frames, window_bytes=window_bytes)
            with self.subTest(frames=frames):
                queue.offer(reading, size)
                queue.offer(finished, size)
                queue.commands_done()
                self.assertTrue(queue.offer(snapshot, size))
                self.assertEqual(self.drain(queue)[:2], [finished, snapshot])

    def test_runner_supplies_the_default_window_limits(self):
        runner = json.loads((REPOSITORY / "tests/conformance/runner.json").read_text("utf-8"))
        first = _event("answer_snapshot")
        frames = runner["event_window_frames"]
        for count, size in ((frames, 1), (1, runner["event_window_bytes"])):
            with self.subTest(count=count):
                queue = SessionQueue("s1", "codex")
                for _ in range(count):
                    self.assertTrue(queue.offer(first, size))
                with self.assertRaises(WireError) as error:
                    queue.offer(first, 1)
                self.assertEqual(error.exception.code, "core_error")

    def test_sticky_overflow_drops_only_schema_droppable_kinds(self):
        for dropped in (_event("answer_delta"), _event("tool_call", status="updated")):
            with self.subTest(kind=dropped["kind"]):
                queue = SessionQueue("s1", "codex", frames=2)
                completed = _event("tool_call", status="completed")
                last = _event("turn_finished")
                queue.offer(dropped, 1)
                queue.offer(completed, 1)
                queue.offer(last, 1)
                self.assertIs(queue.pop(), completed)
                self.assertTrue(queue.offer(dropped, 1))  # There is room, but the turn overflowed.
                self.assertIs(queue.pop(), last)
                notice = queue.pop()
                self.assertEqual(notice["turn_id"], "t1")
                self.assertEqual(notice["data"], {"reason": "stream_truncated"})
                self.assertIsNone(queue.pop())
                following = _event("answer_delta", "t2")
                self.assertTrue(queue.offer(following, 1))
                self.assertIs(queue.pop(), following)

    def test_droppable_flood_cannot_accumulate_arbitrary_turn_ids(self):
        queue = SessionQueue("s1", "codex", frames=1)
        first = _event("answer_delta")
        queue.offer(first, 1)
        for turn_id in ("t2", "t3"):
            queue.offer(_event("answer_delta", turn_id), 1)
        with self.assertRaises(WireError) as error:
            queue.offer(_event("answer_delta", "t4"), 1)
        self.assertEqual(error.exception.code, "core_error")
        self.assertIs(queue.pop(), first)

    def test_truncation_stops_one_execution_and_leaves_the_answer_alone(self):
        queue = SessionQueue("s1", "claude", frames=2)

        def child(kind, execution, state=None):
            event = _event(kind)
            event["data"] = {"agent_id": "a", "execution": execution, **({"state": state} if state else {})}
            return event

        answer, ended = _event("answer_delta"), child("agent_update", 1, "completed")
        offers = [child("answer_delta", 1), child("answer_delta", 1), child("answer_delta", 1), ended, answer]
        for event in offers:
            self.assertTrue(queue.offer(event, 1))
        popped = []
        while (event := queue.pop()) is not None:
            popped.append(event)
        notices = [event for event in popped if event["kind"] == "notice"]
        self.assertEqual([event["data"] for event in notices],
                         [{"reason": "stream_truncated", "agent_id": "a", "execution": 1}])
        self.assertIn(answer, popped)
        self.assertLess(popped.index(ended), popped.index(notices[0]))

    def test_close_keeps_an_overflowed_turn_sticky_until_its_terminal(self):
        queue = SessionQueue("s1", "codex", frames=3)
        delta = _event("answer_delta")
        first = {**_event("answer_snapshot"), "sequence": 2}
        second = {**_event("answer_snapshot"), "sequence": 3}
        queue.offer(delta, 1)
        queue.offer(first, 1)
        queue.offer(second, 1)
        queue.begin_close("close1")
        terminal = {**_event("turn_finished"), "sequence": 4}
        result = {**_event("command_result", None, command_id="close1"), "sequence": 5}
        self.assertTrue(queue.offer(terminal, 1))
        self.assertTrue(queue.offer(delta, 1))
        self.assertTrue(queue.offer(result, 1))
        queue.finish()
        self.assertEqual([queue.pop() for _ in range(3)], [first, second, terminal])
        notice = queue.pop()
        self.assertEqual(notice["turn_id"], "t1")
        self.assertEqual(notice["data"], {"reason": "stream_truncated"})
        self.assertIs(queue.pop(), result)
        self.assertIsNone(queue.pop())

    def test_close_continues_reading_and_combines_core_and_sdk_discards(self):
        queue = SessionQueue("s1", "codex", frames=2)
        first = _event("answer_snapshot")
        queue.offer(first, 1)
        queue.offer({**_event("approval_resolved"), "sequence": 2}, 1)
        queue.begin_close("close1")
        queue.offer({**_event("title"), "sequence": 3}, 1)  # Can discard a non-protected frame before the close result.
        close = {**_event("command_result", None, command_id="close1"), "sequence": 4}
        queue.offer(close, 1)
        terminal = {**_event("turn_finished"), "sequence": 5}
        queue.offer(terminal, 1)  # A protected frame makes its own room.
        queue.offer(_event("notice", None, reason="events_discarded", count=41), 1)
        queue.offer(_event("notice", None, reason="events_discarded", count=20), 1)
        self.assertEqual([queue.pop() for _ in range(3)], [first, close, terminal])
        self.assertIsNone(queue.pop())
        queue.finish()
        self.assertEqual(queue.pop()["data"], {
            "reason": "events_discarded", "count": 63, "core_count": 61, "sdk_count": 2,
        })
        self.assertIsNone(queue.pop())

    def test_core_notice_before_close_is_delivered_as_read(self):
        queue = SessionQueue("s1", "codex")
        notice = _event("notice", "t1", reason="events_discarded", count=2)
        queue.offer(notice, 1)
        self.assertIs(queue.pop(), notice)
        queue.finish()
        self.assertIsNone(queue.pop())


class SessionWindowTest(unittest.TestCase):
    def queue(self, *, frames=2, window_bytes=10):
        return SessionQueue("s1", "codex", frames=frames, window_bytes=window_bytes)

    def frame(self, sequence, kind="answer_snapshot", turn_id="t1", **data):
        return {**_event(kind, turn_id, **data), "sequence":sequence}

    def test_receipts_have_independent_capacity_and_public_wire_order(self):
        queue = self.queue(frames=1)
        event = self.frame(1)
        receipt = self.frame(2, "command_result", None, command_id="c1")
        queue.offer(event, 10)
        queue.offer(receipt, 2048)
        self.assertIs(queue.pop(), event)
        self.assertEqual(queue.consumed, 1)
        queue.consumed = None
        self.assertIs(queue.pop(), receipt)
        self.assertIsNone(queue.consumed)

    def test_byte_and_frame_overruns_are_independent(self):
        for frames, first_size, second_size in [(1, 1, 1), (10, 1, 10)]:
            with self.subTest(frames=frames):
                queue = self.queue(frames=frames)
                queue.offer(self.frame(1), first_size)
                with self.assertRaises(WireError) as error:
                    queue.offer(self.frame(2), second_size)
                self.assertEqual(error.exception.code, "core_error")

    def test_terminal_backpressure_resumes_without_credit(self):
        queue = self.queue(frames=1)
        first, second = self.frame(1), self.frame(2, "turn_finished")
        queue.offer(first, 1)
        queue.commands_done()
        with self.assertRaises(WireError) as error:
            queue.offer(second, 1)
        self.assertEqual(error.exception.code, "consumer_stalled")
        self.assertIs(queue.pop(), first)
        self.assertIsNone(queue.consumed)
        self.assertTrue(queue.offer(second, 1))
        self.assertIs(queue.pop(), second)

    def test_close_during_terminal_backpressure_counts_exact_discards(self):
        queue = self.queue(frames=1)
        queue.offer(self.frame(1), 1)
        queue.commands_done()
        queue.begin_cancel()
        self.assertTrue(queue.offer(self.frame(2), 1))
        queue.finish()
        self.assertEqual(queue.pop()["sequence"], 1)
        notice = queue.pop()
        self.assertEqual(notice["data"], {"reason":"events_discarded", "count":1, "core_count":0, "sdk_count":1})
        self.assertIsNone(queue.pop())

    def test_evicts_multiple_droppable_updates_and_keeps_sticky_notice_order(self):
        queue = self.queue(frames=3)
        queue.offer(self.frame(1, "answer_delta", text="first"), 4)
        queue.offer(self.frame(2, "answer_delta", text="second"), 4)
        snapshot = self.frame(3)
        queue.offer(snapshot, 9)
        self.assertEqual(queue._used, 9)
        queue.offer(self.frame(4, "answer_delta", text="suppressed"), 1)
        self.assertIs(queue.pop(), snapshot)
        terminal = self.frame(5, "turn_finished")
        queue.offer(terminal, 1)
        self.assertIs(queue.pop(), terminal)
        notice = queue.pop()
        self.assertEqual(notice["data"], {"reason":"stream_truncated"})
        self.assertIsNone(notice["sequence"])
        self.assertIsNone(queue.pop())

    def test_oversized_receipt_is_rejected_before_public_storage(self):
        queue = self.queue()
        with self.assertRaises(WireError):
            queue.offer(self.frame(1, "command_result", None, command_id="c1"), 2049)
        self.assertFalse(queue._receipts)
