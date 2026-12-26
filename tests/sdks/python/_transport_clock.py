"""Control transport time while subprocess I/O and test bounds use the real loop."""

import asyncio


class TransportClock:
    """Let the test advance time while the transport's timer callbacks stay queued."""

    def __init__(self, transport):
        self._loop = transport._loop
        self.now = transport._started

    def time(self) -> float:
        return self.now

    def call_at(self, when, callback) -> asyncio.TimerHandle:
        # A descheduled timer cannot run before the input the test delivers first.
        return asyncio.TimerHandle(when, callback, (), self._loop)

    def __getattr__(self, name):
        return getattr(self._loop, name)
