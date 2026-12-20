"""Adapt Codex device sign-in to an asyncio-driven dialog."""

import asyncio

from agent_subprocess import AuthDeviceChallenge


class DeviceSignIn:
    """Run one attempt on the UI loop and keep its challenge in the dialog."""

    def __init__(self, client, show_challenge, clear_challenge, *, deadline_seconds):
        self._show_challenge = show_challenge
        self._clear_dialog = clear_challenge
        self._url = None
        self._dismissed = False
        self.task = asyncio.create_task(self._run(client, deadline_seconds))

    async def _run(self, client, deadline_seconds):
        async with client.start_sign_in(
            "codex", method="device", deadline_seconds=deadline_seconds,
        ) as session:
            async with asyncio.TaskGroup() as tasks:
                tasks.create_task(self._drain_events(session))
                result = await session.wait()
        return result

    async def _drain_events(self, session):
        try:
            async for event in session.events():
                if isinstance(event, AuthDeviceChallenge) and not self._dismissed:
                    self._url = event.url
                    self._show_challenge(event.url, event.code)
        finally:
            self._clear_challenge()

    def _clear_challenge(self):
        if self._url is not None:
            self._url = None
            self._clear_dialog()

    def open_verification_page(self, open_url):
        """Open the SDK-validated URL from the dialog's Open handler."""
        if not self._dismissed and self._url is not None:
            open_url(self._url)

    def dismiss(self):
        """Clear the dialog immediately and request cancellation once."""
        if self._dismissed:
            return
        self._dismissed = True
        if not self.task.done() and not self.task.cancelling():
            self.task.cancel()
        self._clear_challenge()
