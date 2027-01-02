"""`Client.delete_chat()` and `Client.archive_chat()`: one core operation on one saved chat."""

from dataclasses import dataclass, field, fields
from pathlib import Path
from uuid import uuid4

from . import _protocol_frames as frames
from ._install import accept_operation
from ._models import Provider, RunError
from ._codec.outbound import _argv, _encode, _provider
from ._codec.results import Finished, OperationFacts, _run_error


@dataclass(frozen=True, slots=True)
class ChatError(RunError):
    """Why a chat was not changed. `remaining` names the chats of the call, the
    chat and its sub-agents, not proven deleted or not archived, where known.
    """

    remaining: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class DeleteChatResult:
    """`outcome` is `deleted`, `not_found` or `error`, and `error` says why."""

    provider: Provider
    outcome: str
    error: ChatError | None = None


@dataclass(frozen=True, slots=True)
class ArchiveChatResult:
    """`outcome` is `archived`, `already_archived` or `error`, and `error` says why."""

    provider: Provider
    outcome: str
    error: ChatError | None = None


_RESULTS = {"delete": DeleteChatResult, "archive": ArchiveChatResult}
_FRAMES = {"hello": frames.HELLO, "finished": frames.CHAT_CHANGE_FINISHED}


@dataclass(slots=True)
class ChatOperation(OperationFacts):
    provider: Provider
    action: str
    session_id: str
    cwd: str | Path
    budget: float
    executable: object = None
    operation_id: str = field(default_factory=lambda: uuid4().hex)
    greeted: bool = False
    terminal: bool = False

    def frame(self, seconds: float) -> bytes:
        _provider(self.provider, launch=True)
        frame = dict(type="chat_change", operation_id=self.operation_id, provider=self.provider,
                     action=self.action, session_id=self.session_id, cwd=str(self.cwd),
                     deadline_seconds=seconds)
        if self.executable is not None:
            frame["executable"] = _argv(self.executable)
        return _encode(frame)

    def inbound(self):
        return self

    def accept(self, line):
        hello, data = accept_operation(self, line, "chat_change", _FRAMES, label="chat change")
        if hello is not None:
            return hello
        error = data.get("error")
        if error is not None:
            told = _run_error(error)
            error = ChatError(**{member.name: getattr(told, member.name) for member in fields(told)},
                              remaining=tuple(error.get("remaining", ())))
        self.terminal = True
        return Finished(_RESULTS[self.action](self.provider, data["outcome"], error))

    def failure(self, error: RunError) -> Finished:
        failed = ChatError(error.code, error.message)
        return Finished(_RESULTS[self.action](self.provider, "error", failed))


# Methods of `Client`, kept here and bound in its class body: a base class would
# change the recorded bases of `Client`.
async def delete_chat(
    self, provider: Provider, session_id: str, *, cwd: str | Path, deadline_seconds: float = 60,
) -> DeleteChatResult:
    """Delete one saved chat and its sub-agents. This cannot be undone."""
    return await self._maintain(ChatOperation(
        provider, "delete", session_id, cwd, deadline_seconds, self._executables.get(provider),
    ))


async def archive_chat(
    self, provider: Provider, session_id: str, *, cwd: str | Path, deadline_seconds: float = 60,
) -> ArchiveChatResult:
    """Move one saved chat and its sub-agents to the archive of the CLI."""
    return await self._maintain(ChatOperation(
        provider, "archive", session_id, cwd, deadline_seconds, self._executables.get(provider),
    ))
