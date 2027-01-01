"""The operations and their request frame."""

import os
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from typing import Any
from pathlib import Path

from .._api_key import ApiKeyAuth
from .._auth import AuthEvent, AuthOperation
from .._codec.inbound import InboundFrames
from .._codec.outbound import _PROVIDERS
from .._codec.providers import encode_list_providers
from .._codec.results import Finished, OperationFacts
from .._codec.run_request import prepare_run
from .._codec.session import SessionFrames, prepare_open_session
from .._install import InstallOperation
from .._protocol_tables import INVENTORY_OPT_INS, RUN_OPT_INS
from .._models import ProviderInfo, RunError, RunEvent, RunRequest, RunResult, SessionRequest, SubAgents, _Inventory, _as_error, _status_of
from .._session_events import SessionFailure, SessionResult
from .._settings import Settings, read_chat, read_run
from .._trust import TrustOperation
from .._update import UpdateOperation


# The request is encoded once, before the core starts, with this stand-in for
# the deadline. Its JSON text is as wide as the longest positive float, and the
# remaining budget replaces it padded to the same width, so the frame size the
# 8 MiB check saw is the size written. Inside a JSON string every quote is
# escaped, so the key and number together occur only as the real member.
_DEADLINE_TOKEN = 1.2345678901234567e300
_DEADLINE_KEY = b'"deadline_seconds":'
_TOKEN_TEXT = _DEADLINE_KEY + repr(_DEADLINE_TOKEN).encode()
@dataclass(frozen=True, slots=True)
class RunOperation(OperationFacts):
    """One run: its frame, its inbound checks and its synthesized results."""

    opt_ins = RUN_OPT_INS
    #: Whether the frame asks to compact the chat instead of naming a prompt.
    compact = False

    run_id: str
    request: RunRequest
    executable: object = None
    #: The SDK's verdict on the tags. The core is asked before the request is
    #: written. `compact()`, whose frame names no prompt for a check to read, and
    #: the transport's own tests pass None, which asks nothing.
    tags_fit: bool | None = field(default=True, kw_only=True)
    #: The launcher, read once from `executable`.
    launcher: "_Launcher | None" = field(default=None, init=False)
    #: The request as read once; `request` then holds the same values.
    settings: Settings | None = field(default=None, init=False)

    @property
    def budget(self) -> object:
        return self.request.deadline_seconds

    @property
    def checks(self) -> bool:
        """Whether the core is asked before the request is written."""
        return self.tags_fit is not None

    @property
    def request_id(self) -> str:
        """The id that the check and its answer carry."""
        return self.run_id

    def check_frame(self, host_cwd: str | OSError | None = None) -> bytes:
        """The settings of the request as a `check` frame. They are read here,
        on the thread that prepares, because reading runs the application's code."""
        assert self.tags_fit is not None
        self._launcher().program(host_cwd)  # the program is converted first
        if self.settings is None:
            settings = read_run(self.request, self.tags_fit)
            object.__setattr__(self, "settings", settings)  # read once, then fixed
            object.__setattr__(self, "request", settings.request)
        return self.settings.frame(self.run_id, self._launcher().argv(host_cwd))

    def payload(self, host_cwd: str | OSError | None) -> "tuple[RequestFrame, InboundFrames]":
        """The request frame and the decoder of its answers, encoded after the core allowed it."""
        decoder: list[InboundFrames] = []
        # The decoder reads the report types, so it is made while no frame holds a key.
        frame = _request_frame(self, host_cwd, lambda: decoder.append(self.inbound()))
        return frame, decoder[0]

    def prepare(
        self, seconds: float, host_cwd: str | OSError | None = None,
        before_key: Callable[[], None] = lambda: None,
    ) -> bytes:
        request = replace(self.request, deadline_seconds=seconds)
        try:
            return prepare_run(self.run_id, request, self._launcher().argv(host_cwd), before_key,
                               compact=self.compact)
        finally:
            self.forget_key()  # from here on only the frame holds it

    def forget_key(self) -> None:
        if isinstance(self.request.auth, ApiKeyAuth):
            self.request.auth._forget()

    @property
    def keyed(self) -> bool:
        """A raw frame of a run with an API key could repeat it."""
        return isinstance(self.request.auth, ApiKeyAuth)

    def _launcher(self) -> "_Launcher":
        if self.launcher is None:
            object.__setattr__(self, "launcher", _Launcher(self.executable))
        return self.launcher

    def inbound(self) -> InboundFrames:
        return InboundFrames(self.run_id, self.request.provider, self.request.reports)

    def failure(self, error: RunError) -> Finished:
        status = _status_of(error.code)
        return Finished(RunResult(self.run_id, self.request.provider, status, error=error), synthesized=True)


class _Launcher:
    """The caller's launcher, read once, so that what was checked is what runs:
    the program at once, its arguments at their first use."""

    def __init__(self, executable: object):
        items = () if executable is None else (
            tuple(executable)
            if isinstance(executable, Sequence) and not isinstance(executable, str)
            else (executable,)
        )
        self._none = executable is None
        self._argv = [_plain_path(item) for item in items[:1]]
        self._unread = items[1:]
        self._programs: dict = {}

    def program(self, host_cwd: str | OSError | None) -> str | None:
        """The program, resolved against the directory of this preparation."""
        if not self._argv:
            return None
        if host_cwd not in self._programs:
            self._programs[host_cwd] = _host_relative(self._argv[0], host_cwd)
        return self._programs[host_cwd]

    def argv(self, host_cwd: str | OSError | None) -> "tuple[str | None, ...] | None":
        """The launcher as plain strings, its program resolved for a run."""
        written = self.written()
        return (self.program(host_cwd), *written[1:]) if written else written

    def written(self) -> "tuple[str | None, ...] | None":
        """The launcher as the caller named it, in plain strings. What is no path
        is None, which the request frame refuses."""
        if self._none:
            return None
        self._argv.extend(map(_plain_path, self._unread))
        self._unread = ()
        return tuple(self._argv)


def _plain_path(item: object) -> str | None:
    try:
        path = os.fspath(item)  # type: ignore[call-overload]
    except Exception:  # __fspath__ is the caller's code, so anything can fail
        return None
    return str.__str__(path) if isinstance(path, str) else None


def _host_relative(program: str | None, host_cwd: str | OSError | None) -> str | None:
    """Resolve a relative program against the host's directory, as before the core.

    `Client` accepts only absolute programs; a session built directly may
    still name one relative to the host process, which the core, whose
    path checks are absolute-only, could not resolve. It is resolved when
    the operation is prepared, against the directory in effect then. The
    path is not required to exist: the core reports a missing one as
    `cli_missing`. A value that is not a path is left for the wire to reject.
    """
    if not program or "\0" in program:
        return program
    path = Path(program)
    if not path.is_absolute():
        if isinstance(host_cwd, OSError):
            raise host_cwd
        if host_cwd is not None:
            path = Path(host_cwd) / path
        try:
            program = str(path.resolve())
        except (OSError, RuntimeError):
            program = os.path.abspath(path)
    return program


@dataclass(frozen=True, slots=True)
class InventoryOperation(OperationFacts):
    """One provider inventory, always answered with the codex and claude entries."""

    include_usage: bool
    deadline_seconds: float
    executables: Mapping | None = None
    operation: str | None = None
    include_models: bool = False

    @property
    def opt_ins(self) -> tuple[str, ...]:
        return INVENTORY_OPT_INS.get(self.operation, ())

    @property
    def budget(self) -> object:
        return self.deadline_seconds

    def frame(self, seconds: float) -> bytes:
        return encode_list_providers(self.include_usage, seconds, self.executables, self.operation, self.include_models,
                                     status_answers=True)

    def inbound(self) -> InboundFrames:
        return InboundFrames()

    def failure(self, error: RunError) -> Finished:
        usage = "unavailable" if self.include_usage is True else "not_requested"
        entries = tuple(ProviderInfo(name, usage_status=usage, error=error,
                                     model_catalog_error=error if self.include_models else None)
                        for name in _PROVIDERS)
        for entry in entries:
            object.__setattr__(entry, "_inventory", _Inventory(failure=error))
        return Finished(entries)


@dataclass(frozen=True, slots=True)
class SessionOperation(OperationFacts):
    """The session handshake and its distinct terminal result."""

    session_ref: str
    request: SessionRequest
    executable: object = None
    #: The launcher, read once from `executable`.
    launcher: "_Launcher | None" = field(default=None, init=False)
    #: The request as read once; `request` then holds the same values.
    settings: Settings | None = field(default=None, init=False)

    @property
    def request_id(self) -> str:
        """The id that the check and its answer carry."""
        return self.session_ref

    def check_frame(self, host_cwd: str | OSError | None = None) -> bytes:
        """The settings of the request as a `check` frame."""
        if self.settings is None:
            settings = read_chat(self.request)
            object.__setattr__(self, "settings", settings)  # read once, then fixed
            object.__setattr__(self, "request", settings.request)
        return self.settings.frame(self.session_ref, self._launcher().written())

    def payload(self, host_cwd: str | OSError | None) -> "tuple[bytes, SessionFrames]":
        """The request frames and the decoder of their answers."""
        return self.frame(), self.inbound()

    def frame(self) -> bytes:
        return prepare_open_session(self.session_ref, self.request, self._launcher().written())

    def _launcher(self) -> "_Launcher":
        if self.launcher is None:
            object.__setattr__(self, "launcher", _Launcher(self.executable))
        return self.launcher

    def inbound(self) -> SessionFrames:
        shown = isinstance(self.request.sub_agents, SubAgents)
        return SessionFrames(self.session_ref, self.request.provider, sub_agents=shown)

    def failure(self, error: RunError) -> Finished:
        status = _status_of(error.code)
        return Finished(SessionResult(
            self.session_ref, self.request.provider, status,
            _as_error(SessionFailure, error), None,
        ))

    @staticmethod
    def finished(frame: dict[str, Any]) -> Finished:
        record = frame["session"]
        error = record["error"]
        return Finished(SessionResult(
            record["session_ref"], record["provider"], record["status"],
            None if error is None else SessionFailure(**error), record["native_session_id"],
            auth_source=record.get("auth_source"),
        ))


Operation = RunOperation | InventoryOperation | SessionOperation | AuthOperation | TrustOperation | InstallOperation | UpdateOperation
Sink = Callable[[RunEvent | AuthEvent | Finished], None]
SessionSink = Callable[[dict[str, Any], int], Awaitable[None]]


def asks(operation: object) -> bool:
    """Whether the core is asked before the operation's request is written."""
    return isinstance(operation, SessionOperation) or isinstance(operation, RunOperation) and operation.checks


class RequestFrame:
    """The encoded request, with a fixed-width slot for the deadline.

    All encoding and copying happens here, before the core starts; stamping
    the remaining budget only overwrites the slot in place, so nothing slow
    runs between the last clock check and the write.
    """

    __slots__ = ("data", "_slot")

    def __init__(self, frame: bytes):
        if frame.count(_TOKEN_TEXT) != 1:  # the encoder's own layout, never the caller's data
            raise AssertionError("The request frame does not hold one deadline.")
        start = frame.index(_TOKEN_TEXT) + len(_DEADLINE_KEY)
        self.data = bytearray(frame)
        self._slot = slice(start, start + len(_TOKEN_TEXT) - len(_DEADLINE_KEY))

    def __len__(self) -> int:
        return len(self.data)

    def stamp(self, seconds: float) -> bytearray:
        """The frame with `seconds` in the slot, padded to the same size."""
        self.data[self._slot] = repr(seconds).encode().ljust(self._slot.stop - self._slot.start)
        return self.data


def first_request(
    operation: Operation, host_cwd: str | OSError | None,
) -> "tuple[RequestFrame | bytes, InboundFrames | SessionFrames]":
    """What is written to a new core, and the decoder of its first answers."""
    if asks(operation):
        # This decoder reads only the hello, and nothing of the unchecked
        # settings; the check brings its own.
        return operation.check_frame(host_cwd), InboundFrames()
    if isinstance(operation, RunOperation):
        return operation.payload(host_cwd)
    request = (operation.frame() if isinstance(operation, SessionOperation)
               else _request_frame(operation, host_cwd))
    return request, operation.inbound()


def _request_frame(
    operation: RunOperation | InventoryOperation | AuthOperation | TrustOperation | InstallOperation | UpdateOperation, host_cwd: str | OSError | None = None,
    before_key: Callable[[], None] = lambda: None,
) -> RequestFrame:
    if isinstance(operation, RunOperation):
        return RequestFrame(operation.prepare(_DEADLINE_TOKEN, host_cwd, before_key))
    return RequestFrame(operation.frame(_DEADLINE_TOKEN))
