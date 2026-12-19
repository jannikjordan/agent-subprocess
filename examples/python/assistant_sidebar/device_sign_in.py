"""Adapt Codex device sign-in to an asyncio-driven dialog."""

import asyncio

from agent_subprocess import AuthDeviceChallenge


async def sign_in_codex(client, show_challenge, clear_challenge, *, deadline_seconds):
    """Run one attempt and send challenges only to its dialog callbacks."""
    async with client.start_sign_in(
        "codex", method="device", deadline_seconds=deadline_seconds,
    ) as session:
        async def drain_events():
            try:
                async for event in session.events():
                    if isinstance(event, AuthDeviceChallenge):
                        show_challenge(event.url, event.code)
            finally:
                clear_challenge()

        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(drain_events())
            result = await session.wait()
    return result


async def dismiss_sign_in(task):
    """Request cancellation once and wait for sign-in cleanup."""
    if not task.done() and not task.cancelling():
        task.cancel()
    await asyncio.wait({task})
