"""Exercise the dialog lifecycle with fake events and no provider login."""

import asyncio
import unittest
from contextlib import asynccontextmanager

from agent_subprocess import AuthDeviceChallenge, AuthFinished, AuthResult, RunError

from device_sign_in import dismiss_sign_in, sign_in_codex


URL = "https://auth.openai.com/codex/device"
CODE = "FAKE-CODE"


class FakeSignIn:
    """Keep the fake attempt pending until the test supplies an outcome."""

    def __init__(self, *, has_challenge=True):
        self.pending = asyncio.get_running_loop().create_future()
        self.has_challenge = has_challenge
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

        task = asyncio.create_task(sign_in_codex(client, show, dialog.clear, deadline_seconds=300))
        return task, dialog, displayed

    async def test_terminal_results_clear_challenge(self):
        cases = (
            ("succeeded", "signed_in_eligible", None),
            ("failed", "signed_out", "auth_device_disabled"),
            ("timed_out", "signed_out", "timeout"),
        )
        for outcome, status, code in cases:
            with self.subTest(outcome=outcome, code=code):
                client = FakeSignIn(has_challenge=code != "auth_device_disabled")
                task, dialog, displayed = self.start_dialog(client)
                if client.has_challenge:
                    await asyncio.wait_for(displayed.wait(), 2)
                    self.assertEqual(dialog, {"url": URL, "code": CODE})
                    self.assertFalse(task.done())
                error = RunError(code, "Synthetic sign-in result.") if code else None
                result = AuthResult("demo-auth", "codex", "sign_in", outcome, status, error=error)
                client.pending.set_result(result)
                self.assertIs(await asyncio.wait_for(task, 2), result)
                self.assertEqual(dialog, {})
                self.assertEqual(displayed.is_set(), client.has_challenge)

    async def test_dismissal_clears_challenge_and_waits_for_cleanup(self):
        client = FakeSignIn()
        task, dialog, displayed = self.start_dialog(client)
        await asyncio.wait_for(displayed.wait(), 2)
        cancel = asyncio.create_task(dismiss_sign_in(task))
        try:
            await asyncio.wait_for(client.cleaning_up.wait(), 2)
            close = asyncio.create_task(dismiss_sign_in(task))
            await asyncio.sleep(0)
            self.assertFalse(cancel.done())
            self.assertFalse(close.done())
            self.assertEqual(task.cancelling(), 1)
            self.assertEqual(dialog, {})
        finally:
            client.cleaned_up.set()
            await asyncio.wait_for(cancel, 2)
        await asyncio.wait_for(close, 2)
        self.assertTrue(task.cancelled())
        self.assertEqual(client.dismissals, 1)
