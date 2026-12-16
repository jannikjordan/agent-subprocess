"""Receipt dispatch without a public event iterator or a writable pipe."""

import asyncio
import unittest

from agent_subprocess._protocol_tables import CONTROL_RESERVE_BYTES, SESSION_QUEUE_FRAMES
from agent_subprocess._session_api import _ReceiptDispatcher
from agent_subprocess._session_events import CommandResult, SessionFailure
from agent_subprocess._wire import WireError


def receipt(command_id, *, rejected=False):
    return CommandResult(
        session_ref="s", provider="codex", sequence=1, turn_id=None,
        command_id=command_id, outcome="rejected" if rejected else "accepted",
        error=SessionFailure("invalid_request", "Synthetic rejection.") if rejected else None,
    )


class Transport:
    def __init__(self):
        self.writable = asyncio.Event()
        self.entered = asyncio.Event()
        self.writes = []
        self.failure = None
        self.on_write = lambda frame: None

    def flow_changed(self):
        pass

    async def session_writable(self):
        self.entered.set()
        await self.writable.wait()
        return True

    def write_frame(self, frame):
        self.writes.append(frame)
        self.on_write(frame)

    def session_failed(self, error):
        self.failure = error


class ReceiptDispatcherTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.transport = Transport()
        self.dispatcher = _ReceiptDispatcher(self.transport)
        self.addCleanup(self.dispatcher.finish, SessionFailure("session_closing", "Closed."))

    async def test_registration_precedes_writability_and_immediate_receipt(self):
        pending = self.dispatcher.register("c1", b"one")
        await self.transport.entered.wait()
        self.assertTrue(self.dispatcher)
        self.assertEqual(self.transport.writes, [])
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("c1"))
        self.transport.writable.set()
        self.assertEqual((await asyncio.wait_for(pending, 1)).outcome, "accepted")
        self.assertFalse(self.dispatcher)
        self.assertEqual(self.transport.writes, [b"one"])

    async def test_abandoned_waiter_does_not_cancel_submission_or_lose_rejected_receipt(self):
        pending = self.dispatcher.register("c1", b"one")
        async def wait():
            return await asyncio.shield(pending)
        waiter = asyncio.create_task(wait())
        await self.transport.entered.wait()
        waiter.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await waiter
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("c1", rejected=True))
        self.transport.writable.set()
        result = await asyncio.wait_for(pending, 1)
        self.assertEqual(result.outcome, "rejected")
        self.assertEqual(self.dispatcher._bytes, 0)
        self.assertFalse(self.dispatcher)

    async def test_loss_before_write_settles_all_waiters_and_cancels_writer(self):
        pending = [self.dispatcher.register(str(i), b"frame") for i in range(3)]
        await self.transport.entered.wait()
        writer = self.dispatcher._writer
        loss = SessionFailure("core_error", "Synthetic EOF.")
        self.dispatcher.finish(loss)
        await asyncio.gather(writer, return_exceptions=True)
        self.transport.writable.set()
        self.assertEqual(await asyncio.gather(*pending), [loss] * 3)
        self.assertEqual(self.transport.writes, [])
        self.assertFalse(self.dispatcher._queued)
        self.assertFalse(self.dispatcher._sent)
        self.assertIsNone(self.dispatcher._writer)
        self.assertIs((await self.dispatcher.register("late", b"late")), loss)

    async def test_count_and_byte_overflow_fail_every_waiter_without_further_writes(self):
        for frames in ([b"x"] * (SESSION_QUEUE_FRAMES + 1), [b"x" * CONTROL_RESERVE_BYTES, b"y"]):
            with self.subTest(sizes=[len(frame) for frame in frames]):
                transport = Transport()
                dispatcher = _ReceiptDispatcher(transport)
                pending = [dispatcher.register(str(i), frame) for i, frame in enumerate(frames)]
                outcomes = await asyncio.gather(*pending)
                self.assertTrue(all(result.code == "consumer_stalled" for result in outcomes))
                self.assertEqual(transport.failure.code, "consumer_stalled")
                self.assertTrue(dispatcher.stopped)
                transport.writable.set()
                await asyncio.sleep(0)
                self.assertEqual(transport.writes, [])
                self.assertFalse(dispatcher)
                self.assertFalse(dispatcher._queued)

    async def test_duplicate_and_unsent_receipts_are_protocol_errors(self):
        self.dispatcher.register("c1", b"one")
        with self.assertRaises(WireError):
            self.dispatcher.consume(receipt("c1"))
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("c1"))
        self.transport.writable.set()
        await self.dispatcher._writer
        with self.assertRaises(WireError):
            self.dispatcher.consume(receipt("c1"))

    async def test_write_failure_settles_receipts_and_stops_queued_submissions(self):
        def fail(frame):
            raise BrokenPipeError("synthetic private write diagnostic")
        self.transport.on_write = fail
        pending = [self.dispatcher.register(str(i), b"frame") for i in range(2)]
        self.transport.writable.set()
        outcomes = await asyncio.wait_for(asyncio.gather(*pending), 1)
        self.assertEqual([outcome.code for outcome in outcomes], ["core_error"] * 2)
        self.assertNotIn("private", outcomes[0].message)
        self.assertEqual(self.transport.writes, [b"frame"])
        self.assertFalse(self.dispatcher)
        self.assertFalse(self.dispatcher._queued)

    async def test_close_withdraws_queued_reply_while_preserving_the_close_write(self):
        pending = self.dispatcher.register("reply", b"positive decision")
        await self.transport.entered.wait()
        closing = SessionFailure("session_closing", "Closing.")
        self.dispatcher.discard_queued(closing)
        self.assertIs(await pending, closing)
        close = self.dispatcher.register("close", b"close")
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("close"))
        self.transport.writable.set()
        await asyncio.wait_for(close, 1)
        self.assertEqual(self.transport.writes, [b"close"])
        self.assertFalse(self.dispatcher)
