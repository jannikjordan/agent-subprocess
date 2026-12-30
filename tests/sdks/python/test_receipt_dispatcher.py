"""Receipt dispatch without a public event iterator or a writable pipe."""

import asyncio
import unittest

from agent_subprocess._protocol_tables import CONTROL_RESERVE_BYTES, SESSION_QUEUE_FRAMES
from agent_subprocess._session_api import _ReceiptDispatcher
from agent_subprocess._session_events import CommandResult, SessionFailure
from agent_subprocess._codec.errors import WireError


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
        pending = await self.dispatcher.register("c1", b"one")
        await self.transport.entered.wait()
        self.assertTrue(self.dispatcher._pending)
        self.assertEqual(self.transport.writes, [])
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("c1"))
        self.transport.writable.set()
        self.assertEqual((await asyncio.wait_for(pending, 1)).outcome, "accepted")
        self.assertFalse(self.dispatcher._pending)
        self.assertEqual(self.transport.writes, [b"one"])

    async def test_abandoned_waiter_does_not_cancel_submission_or_lose_rejected_receipt(self):
        pending = await self.dispatcher.register("c1", b"one")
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
        self.assertFalse(self.dispatcher._pending)

    async def test_loss_before_write_settles_all_waiters_and_cancels_writer(self):
        pending = [await self.dispatcher.register(str(i), b"frame") for i in range(3)]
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
        self.assertIs((await (await self.dispatcher.register("late", b"late"))), loss)

    async def test_count_and_byte_admission_waits_and_wakes_on_receipt(self):
        for frames in ([b"x"] * SESSION_QUEUE_FRAMES, [b"x" * CONTROL_RESERVE_BYTES]):
            with self.subTest(count=len(frames)):
                transport = Transport()
                dispatcher = _ReceiptDispatcher(transport)
                pending = [await dispatcher.register(str(i), frame) for i, frame in enumerate(frames)]
                admission = asyncio.create_task(dispatcher.register("next", b"y"))
                await transport.entered.wait()
                await asyncio.sleep(0)
                self.assertFalse(admission.done())
                transport.writable.set()
                await dispatcher._writer
                dispatcher.consume(receipt("0"))
                next_receipt = await asyncio.wait_for(admission, 1)
                if dispatcher._writer is not None:
                    await dispatcher._writer
                dispatcher.consume(receipt("next"))
                self.assertEqual((await next_receipt).outcome, "accepted")
                dispatcher.finish(SessionFailure("session_closing", "Closed."))
                await asyncio.gather(*pending)
                self.assertIsNone(transport.failure)

    async def test_waiting_admission_is_cancelled_or_settled_on_close_and_loss(self):
        for stop in ("cancel", "close", "loss"):
            with self.subTest(stop=stop):
                dispatcher = _ReceiptDispatcher(Transport())
                pending = await dispatcher.register("full", b"x" * CONTROL_RESERVE_BYTES)
                admission = asyncio.create_task(dispatcher.register("waiting", b"y"))
                await asyncio.sleep(0)
                self.assertFalse(admission.done())
                if stop == "cancel":
                    admission.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await admission
                else:
                    failure = SessionFailure("session_closing" if stop == "close" else "core_error", "Stopped.")
                    if stop == "close":
                        dispatcher.discard_queued(failure)
                    else:
                        dispatcher.finish(failure)
                    self.assertEqual((await (await admission)).code, failure.code)
                dispatcher.finish(SessionFailure("session_closing", "Closed."))
                await pending
                await asyncio.sleep(0)
                self.assertNotIn("waiting", dispatcher._pending)

    async def test_duplicate_and_unsent_receipts_are_protocol_errors(self):
        await self.dispatcher.register("c1", b"one")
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
        pending = [await self.dispatcher.register(str(i), b"frame") for i in range(2)]
        self.transport.writable.set()
        outcomes = await asyncio.wait_for(asyncio.gather(*pending), 1)
        self.assertEqual([outcome.code for outcome in outcomes], ["core_error"] * 2)
        self.assertNotIn("private", outcomes[0].message)
        self.assertEqual(self.transport.writes, [b"frame"])
        self.assertFalse(self.dispatcher._pending)
        self.assertFalse(self.dispatcher._queued)

    async def test_close_withdraws_queued_reply_while_preserving_the_close_write(self):
        pending = await self.dispatcher.register("reply", b"positive decision")
        await self.transport.entered.wait()
        closing = SessionFailure("session_closing", "Closing.")
        self.dispatcher.discard_queued(closing)
        self.assertIs(await pending, closing)
        close = await self.dispatcher.register("close", b"close", closing=True)
        self.transport.on_write = lambda frame: self.dispatcher.consume(receipt("close"))
        self.transport.writable.set()
        await asyncio.wait_for(close, 1)
        self.assertEqual(self.transport.writes, [b"close"])
        self.assertFalse(self.dispatcher._pending)

    async def test_pipelined_limit_bounds_tracking_and_settles_unadmitted_suffix(self):
        from agent_subprocess._codec.session import SessionFrames
        from agent_subprocess._protocol_tables import RECEIPT_FRAMES
        decoder = SessionFrames("s", "codex")
        self.transport.session_command_sent = decoder.command_sent
        self.transport.writable.set()
        suffix_written = asyncio.Event()
        total = RECEIPT_FRAMES + 10
        failures = []
        loop = asyncio.get_running_loop()
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda loop, context: failures.append(context))
        self.addCleanup(loop.set_exception_handler, previous)
        def written(frame):
            number = int(frame)
            if number < RECEIPT_FRAMES:
                self.dispatcher.consume(receipt(str(number), rejected=number == RECEIPT_FRAMES - 1))
            if number == total - 1:
                suffix_written.set()
        self.transport.on_write = written
        async with asyncio.timeout(15):
            pending = [await self.dispatcher.register(str(i), str(i).encode()) for i in range(total)]
            await suffix_written.wait()
            self.assertEqual(len(decoder._ordinary), RECEIPT_FRAMES)
            self.assertEqual(decoder._ordinary[-1], str(RECEIPT_FRAMES - 1))
            self.assertLessEqual(len(self.dispatcher._pending), SESSION_QUEUE_FRAMES)
            self.dispatcher.commands_done(SessionFailure("command_limit", "Limit reached."))
            outcomes = await asyncio.gather(*pending)
            self.assertEqual(sum(isinstance(x, CommandResult) for x in outcomes), RECEIPT_FRAMES)
            self.assertEqual([x.code for x in outcomes[RECEIPT_FRAMES:]], ["command_limit"] * 10)
            self.assertFalse(failures)
            self.assertFalse(self.dispatcher._pending)

    async def test_credit_and_commands_progress_during_admission_pressure(self):
        import json
        entered = asyncio.Event()
        admission_wait = asyncio.Event()
        original_wait = self.dispatcher._capacity.wait
        async def wait():
            admission_wait.set()
            await original_wait()
        self.dispatcher._capacity.wait = wait
        pending = [await self.dispatcher.register(str(i), b"ordinary") for i in range(SESSION_QUEUE_FRAMES)]
        admission = asyncio.create_task(self.dispatcher.register("suffix", b"suffix"))
        await admission_wait.wait()
        self.dispatcher.acknowledge("s", 1)
        self.dispatcher.acknowledge("s", 2)
        self.transport.on_write = lambda frame: entered.set()
        writer = self.dispatcher._writer
        self.transport.writable.set()
        await entered.wait()
        await writer
        self.assertEqual(json.loads(self.transport.writes[0])["through"], 2)
        self.assertEqual(self.transport.writes[1:], [b"ordinary"] * SESSION_QUEUE_FRAMES)
        self.assertFalse(admission.done())
        self.dispatcher.consume(receipt("0"))
        suffix = await asyncio.wait_for(admission, 1)
        if self.dispatcher._writer is not None:
            await self.dispatcher._writer
        self.assertEqual(self.transport.writes[-1], b"suffix")
        self.dispatcher.commands_done(SessionFailure("session_closing", "Closed."))
        await asyncio.gather(*pending, suffix)
        self.assertFalse(self.dispatcher._pending)

    async def test_writer_validation_failure_settles_every_waiter(self):
        def reject(*args):
            raise WireError("core_error", "Synthetic validation failure.")
        self.transport.session_command_sent = reject
        pending = [await self.dispatcher.register(str(i), b"frame") for i in range(3)]
        self.transport.writable.set()
        writer = self.dispatcher._writer
        await writer
        self.assertEqual([x.code for x in await asyncio.gather(*pending)], ["core_error"] * 3)
        self.assertEqual(self.transport.writes, [])
        self.assertIsNotNone(self.transport.failure)
