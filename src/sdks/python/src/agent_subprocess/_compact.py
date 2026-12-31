"""`Client.compact()`: one run that shortens a persistent chat instead of answering a prompt."""

from __future__ import annotations

import asyncio
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from ._codec.inbound import InboundFrames
from ._codec.results import Finished
from ._models import Prompt, Provider, RunError, RunRequest, RunStatus
from ._operations.requests import RunOperation
from ._transport.core_transport import CoreTransport


@dataclass(frozen=True, slots=True)
class CompactResult:
    """The outcome of one `compact()`.

    `message` is the CLI's own sentence for a compaction that failed. It can
    quote content of the chat, so keep it out of logs.
    """

    provider: Provider
    status: RunStatus
    error: RunError | None = None
    message: str | None = field(default=None, repr=False)


class _CompactFrames(InboundFrames):
    """Also keeps the sentence that only the result of a compaction carries."""

    def __init__(self, run_id: str, provider: Provider):
        super().__init__(run_id, provider)
        self.message: str | None = None

    def _finish(self, frame: dict[str, Any]) -> Finished:
        finished = super()._finish(frame)
        self.message = frame["result"].get("compact_message")
        return finished


@dataclass(frozen=True, slots=True)
class CompactOperation(RunOperation):
    """A run whose frame asks for a compaction and names no prompt."""

    compact = True
    #: A compaction has no events and no usage to report.
    opt_ins = ()

    decoders: list[_CompactFrames] = field(default_factory=list, init=False)

    def inbound(self) -> InboundFrames:
        self.decoders.append(_CompactFrames(self.run_id, self.request.provider))
        return self.decoders[-1]

    @property
    def message(self) -> str | None:
        return self.decoders[-1].message if self.decoders else None


def compact_request(provider: Provider, session_id: str, cwd: str | Path, model: str | None,
                    deadline_seconds: float) -> RunRequest:
    """The request of a compaction: the settings of a restricted chat and no prompt."""
    return RunRequest(
        provider, cwd, Prompt(""), model, permissions="prompt_only", session="persistent",
        resume_session_id=session_id, deadline_seconds=deadline_seconds,
    )


async def settle_compact(transport: CoreTransport, operation: CompactOperation) -> CompactResult:
    """Wait for the result. A caller that leaves stops the core and lets it end first."""
    try:
        finished = await transport.result()
    except asyncio.CancelledError:
        transport.cancel()
        await transport.result()
        raise
    result = finished.result
    return CompactResult(operation.request.provider, result.status, result.error, operation.message)
