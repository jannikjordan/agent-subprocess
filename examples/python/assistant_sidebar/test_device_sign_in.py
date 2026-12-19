"""Exercise the dialog lifecycle with fake events and no provider login."""

import asyncio
import unittest
from contextlib import asynccontextmanager

from agent_subprocess import AuthDeviceChallenge, AuthFinished, AuthResult, RunError

from device_sign_in import DeviceSignIn


URL = "https://auth.openai.com/codex/device"
CODE = "FAKE-CODE"


class FakeSignIn:
    """Keep the fake attempt pending until the test supplies an outcome."""

    def __init__(self, *, has_challenge=True, hold_challenge=False):
        self.pending = asyncio.get_running_loop().create_future()
        self.has_challenge = has_challenge
        self.reader_waiting = asyncio.Event()
        self.deliver_challenge = asyncio.Event()
        if not hold_challenge:
            self.deliver_challenge.set()
        self.delivered = False
        self.cleaning_up = asyncio.Event()
        self.cleaned_up = asyncio.Event()
        self.dismissals = 0

    @asynccontextmanager
    async def start_sign_in(self, provider, *, method, deadline_seconds):
        """Check the device route and hold context exit during cancellation."""
        assert (provider, method, deadline_seconds) == ("codex", "device", 300)
        try:
            yield self
        except asyncio.CancelledError:
            self.dismissals += 1
            self.cleaning_up.set()
            await self.cleaned_up.wait()
            raise

    async def events(self):
        """Deliver the challenge while the waiter is still pending."""
        if self.has_challenge:
            self.reader_waiting.set()
            await self.deliver_challenge.wait()
            self.delivered = True
            yield AuthDeviceChallenge(2, URL, CODE)
        yield AuthFinished(await self.wait())

    async def wait(self):
        """Return the same result to the stream and the independent waiter."""
        return await asyncio.shield(self.pending)


class DeviceSignInTest(unittest.IsolatedAsyncioTestCase):
    def start_dialog(self, client):
        dialog = {}
        displayed = asyncio.Event()

        def show(url, code):
            dialog.update(url=url, code=code)
            displayed.set()

        attempt = DeviceSignIn(client, show, dialog.clear, deadline_seconds=300)
        return attempt, dialog, displayed

    async def test_terminal_results_clear_challenge(self):
        cases = (
            ("succeeded", "signed_in_eligible", None),
            ("failed", "signed_out", "auth_device_disabled"),
            ("timed_out", "signed_out", "timeout"),
        )
        for outcome, status, code in cases:
            with self.subTest(outcome=outcome, code=code):
                client = FakeSignIn(has_challenge=code != "auth_device_disabled")
                attempt, dialog, displayed = self.start_dialog(client)
                if client.has_challenge:
                    await asyncio.wait_for(displayed.wait(), 2)
                    self.assertEqual(dialog, {"url": URL, "code": CODE})
                    self.assertFalse(attempt.task.done())
                error = RunError(code, "Synthetic sign-in result.") if code else None
                result = AuthResult("demo-auth", "codex", "sign_in", outcome, status, error=error)
                client.pending.set_result(result)
                self.assertIs(await asyncio.wait_for(attempt.task, 2), result)
                self.assertEqual(dialog, {})
                self.assertEqual(displayed.is_set(), client.has_challenge)
                attempt.open_verification_page(self.fail)

    async def test_dismissal_clears_challenge_and_waits_for_cleanup(self):
        client = FakeSignIn()
        attempt, dialog, displayed = self.start_dialog(client)
        await asyncio.wait_for(displayed.wait(), 2)
        opened = []
        attempt.open_verification_page(opened.append)
        self.assertEqual(opened, [URL])
        attempt.dismiss()
        try:
            self.assertEqual(dialog, {})
            attempt.open_verification_page(self.fail)
            await asyncio.wait_for(client.cleaning_up.wait(), 2)
            attempt.dismiss()
            self.assertFalse(attempt.task.done())
            self.assertEqual(attempt.task.cancelling(), 1)
        finally:
            client.cleaned_up.set()
            await asyncio.wait_for(asyncio.wait({attempt.task}), 2)
        self.assertTrue(attempt.task.cancelled())
        self.assertEqual(client.dismissals, 1)

    async def test_queued_challenge_cannot_reopen_dismissed_dialog(self):
        client = FakeSignIn(hold_challenge=True)
        attempt, dialog, displayed = self.start_dialog(client)
        await asyncio.wait_for(client.reader_waiting.wait(), 2)
        # Schedule the reader before cancelling its parent task.
        client.deliver_challenge.set()
        attempt.dismiss()
        try:
            await asyncio.wait_for(client.cleaning_up.wait(), 2)
            self.assertTrue(client.delivered)
            self.assertFalse(displayed.is_set())
            self.assertEqual(dialog, {})
            attempt.open_verification_page(self.fail)
        finally:
            client.cleaned_up.set()
            await asyncio.wait_for(asyncio.wait({attempt.task}), 2)

    async def test_page_expiry_clears_challenge_and_delays_retry(self):
        client = FakeSignIn()
        attempt, dialog, displayed = self.start_dialog(client)
        await asyncio.wait_for(displayed.wait(), 2)
        self.assertFalse(client.pending.done())

        # The user reports expiry from the provider page before the SDK deadline.
        attempt.dismiss()
        try:
            self.assertEqual(dialog, {})
            attempt.open_verification_page(self.fail)
            await asyncio.wait_for(client.cleaning_up.wait(), 2)
            self.assertFalse(attempt.task.done(), "Retry must wait for cleanup")
        finally:
            client.cleaned_up.set()
            await asyncio.wait_for(asyncio.wait({attempt.task}), 2)
        self.assertTrue(attempt.task.cancelled())
        self.assertEqual(dialog, {})
