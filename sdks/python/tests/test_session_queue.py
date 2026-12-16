"""Unit tests for SDK-side interactive backpressure."""

import json
import unittest

from _repository import REPOSITORY

from agent_subprocess._session_queue import SessionQueue
from agent_subprocess._wire import WireError


def _event(kind, turn_id="t1", **data):
    return {"kind": kind, "turn_id": turn_id, "data": data}


class SessionQueueTest(unittest.TestCase):
    def test_runner_supplies_the_default_reserve_limits(self):
        runner = json.loads((REPOSITORY / "protocol/conformance/runner.json").read_text("utf-8"))
        queue = SessionQueue("s1", "codex")
        first = _event("answer_snapshot")
        for _ in range(runner["session_queue_frames"]):
            self.assertTrue(queue.offer(first, 1))
        self.assertFalse(queue.can_read())
        self.assertTrue(queue.offer(first, runner["control_reserve_bytes"], awaiting_result=True))
        with self.assertRaises(WireError) as error:
            queue.offer(first, 1, awaiting_result=True)
        self.assertEqual(error.exception.code, "consumer_stalled")

    def test_sticky_overflow_drops_only_schema_droppable_kinds(self):
        for dropped in (_event("answer_delta"), _event("tool_call", status="updated")):
            with self.subTest(kind=dropped["kind"]):
                queue = SessionQueue("s1", "codex", frames=2)
                completed = _event("tool_call", status="completed")
                last = _event("turn_finished")
                queue.offer(dropped, 1)
                queue.offer(completed, 1)
                queue.offer(last, 1)
                self.assertFalse(queue.can_read())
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

    def test_protected_only_queue_pauses_but_reserve_keeps_wire_order(self):
        queue = SessionQueue("s1", "codex", frames=2, reserve_bytes=10)
        ordinary = (_event("answer_snapshot"), _event("tool_call", status="started"))
        reserved = (_event("turn_finished"), _event("command_result", None, command_id="c1"))
        for event in ordinary:
            queue.offer(event, 1)
        self.assertFalse(queue.can_read())
        self.assertFalse(queue.offer(reserved[0], 1))
        for event in reserved:
            self.assertTrue(queue.offer(event, 1, awaiting_result=True))
        with self.assertRaises(WireError) as error:
            queue.offer(_event("answer_snapshot"), 1, awaiting_result=True)
        self.assertEqual(error.exception.code, "consumer_stalled")
        queue.finish()
        self.assertEqual([queue.pop() for _ in range(4)], list(ordinary + reserved))
        self.assertIsNone(queue.pop())

    def test_droppable_flood_cannot_accumulate_arbitrary_turn_ids(self):
        queue = SessionQueue("s1", "codex", frames=1)
        first = _event("answer_delta")
        queue.offer(first, 1)
        for turn_id in ("t2", "t3", "t4"):
            queue.offer(_event("answer_delta", turn_id), 1)
        with self.assertRaises(WireError) as error:
            queue.offer(_event("answer_delta", "t5"), 1)
        self.assertEqual(error.exception.code, "core_error")
        self.assertIs(queue.pop(), first)

    def test_reserve_bytes_are_released_when_frames_move_to_the_ordinary_queue(self):
        queue = SessionQueue("s1", "codex", frames=2, reserve_bytes=9)
        event = _event("answer_snapshot")
        for _ in range(2):
            queue.offer(event, 1)
        self.assertTrue(queue.offer(event, 9, awaiting_result=True))
        with self.assertRaises(WireError):
            queue.offer(event, 1, awaiting_result=True)
        queue.pop()
        self.assertTrue(queue.offer(event, 9, awaiting_result=True))

    def test_ordinary_overflow_can_evict_deltas_with_a_reserved_result(self):
        queue = SessionQueue("s1", "codex", frames=3, reserve_bytes=2)
        earlier_terminal = _event("turn_finished", "t0")
        queue.offer(_event("answer_delta", "t0"), 1)
        queue.offer(earlier_terminal, 1)
        queue.offer(_event("tool_call", status="updated"), 1)
        result = _event("command_result", None, command_id="c1")
        self.assertTrue(queue.offer(result, 2, settled_result=True))
        snapshot, terminal = _event("answer_snapshot"), _event("turn_finished")
        self.assertTrue(queue.can_read())
        self.assertFalse(queue.offer(snapshot, 3))  # Even promotion cannot free enough bytes.
        self.assertTrue(queue.offer(snapshot, 2))
        self.assertTrue(queue.can_read())
        self.assertTrue(queue.offer(terminal, 2))
        self.assertFalse(queue.can_read())
        self.assertIs(queue.pop(), earlier_terminal)
        self.assertEqual(queue.pop()["turn_id"], "t0")
        self.assertEqual([queue.pop() for _ in range(3)], [result, snapshot, terminal])
        self.assertEqual(queue.pop()["data"]["reason"], "stream_truncated")
        self.assertIsNone(queue.pop())

    def test_eviction_suppresses_later_updates_in_both_buffers(self):
        queue = SessionQueue("s1", "codex", frames=3, reserve_bytes=2)
        snapshot, terminal = _event("answer_snapshot"), _event("turn_finished")
        result = _event("command_result", None, command_id="c1")
        self.assertTrue(queue.offer(_event("answer_delta"), 1))
        self.assertTrue(queue.offer(snapshot, 1))
        self.assertTrue(queue.offer(_event("tool_call", status="updated"), 1))
        self.assertTrue(queue.offer(_event("answer_delta"), 1, awaiting_result=True))
        self.assertTrue(queue.offer(result, 1, settled_result=True))
        self.assertTrue(queue.offer(terminal, 1))
        self.assertEqual([queue.pop() for _ in range(3)], [snapshot, result, terminal])
        notice = queue.pop()
        self.assertEqual(notice["turn_id"], "t1")
        self.assertEqual(notice["data"], {"reason": "stream_truncated"})
        self.assertIsNone(queue.pop())

    def test_arriving_result_settles_before_saturated_queue_backpressure(self):
        def saturated():
            queue = SessionQueue("s1", "codex", frames=1, reserve_bytes=1)
            queue.offer(first, 1)
            queue.offer(second, 1, awaiting_result=True)
            self.assertTrue(queue.can_read(awaiting_result=True))
            return queue

        first, second = _event("answer_snapshot"), _event("turn_finished")
        result = _event("command_result", None, command_id="c1")
        queue = saturated()
        with self.assertRaises(WireError) as error:
            queue.offer(result, 1, settled_result=True)
        self.assertEqual(error.exception.code, "consumer_stalled")
        self.assertFalse(queue.can_read())
        self.assertIs(queue.pop(), first)
        self.assertTrue(queue.offer(result, 1, settled_result=True))
        self.assertIs(queue.pop(), second)
        self.assertIs(queue.pop(), result)

        for event in (_event("title"), _event("command_result", None, command_id="other")):
            with self.subTest(kind=event["kind"]), self.assertRaises(WireError) as error:
                saturated().offer(event, 1, awaiting_result=True)
            self.assertEqual(error.exception.code, "consumer_stalled")

    def test_close_keeps_an_overflowed_turn_sticky_until_its_terminal(self):
        queue = SessionQueue("s1", "codex", frames=2, reserve_bytes=2)
        delta = _event("answer_delta")
        first, second = _event("answer_snapshot"), _event("answer_snapshot")
        queue.offer(delta, 1)
        queue.offer(first, 1)
        queue.offer(second, 1)
        queue.begin_close("close1")
        self.assertTrue(queue.offer(delta, 1))
        terminal = _event("turn_finished")
        result = _event("command_result", None, command_id="close1")
        self.assertTrue(queue.offer(terminal, 1))
        self.assertTrue(queue.offer(result, 1))
        queue.finish()
        self.assertEqual([queue.pop() for _ in range(3)], [first, second, terminal])
        notice = queue.pop()
        self.assertEqual(notice["turn_id"], "t1")
        self.assertEqual(notice["data"], {"reason": "stream_truncated"})
        self.assertIs(queue.pop(), result)
        self.assertIsNone(queue.pop())

    def test_close_continues_reading_and_combines_core_and_sdk_discards(self):
        queue = SessionQueue("s1", "codex", frames=1, reserve_bytes=1)
        first = _event("answer_snapshot")
        second = _event("approval_resolved")
        queue.offer(first, 1)
        queue.begin_close("close1")
        self.assertTrue(queue.can_read())
        queue.offer(second, 1)
        queue.offer(_event("title"), 1)  # Can discard a non-protected frame before the close result.
        with self.assertRaises(WireError) as error:
            queue.offer(_event("command_result", None, command_id="another"), 1)
        self.assertEqual(error.exception.code, "consumer_stalled")
        close = _event("command_result", None, command_id="close1")
        queue.offer(close, 1)
        queue.offer(_event("turn_finished"), 1)
        queue.offer(_event("notice", None, reason="events_discarded", count=41), 1)
        queue.offer(_event("notice", None, reason="events_discarded", count=20), 1)
        self.assertIs(queue.pop(), first)
        self.assertIs(queue.pop(), second)
        self.assertIsNone(queue.pop())
        queue.finish()
        self.assertEqual(queue.pop()["data"], {
            "reason": "events_discarded", "count": 64, "core_count": 61, "sdk_count": 3,
        })
        self.assertIsNone(queue.pop())
        self.assertFalse(queue.can_read())

    def test_core_notice_before_close_is_delivered_as_read(self):
        queue = SessionQueue("s1", "codex")
        notice = _event("notice", "t1", reason="events_discarded", count=2)
        queue.offer(notice, 1)
        self.assertIs(queue.pop(), notice)
        queue.finish()
        self.assertIsNone(queue.pop())
