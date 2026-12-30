"""Host authentication types and a dedicated decoder for transient challenges."""

import asyncio
import json
import re
from collections import deque
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from datetime import datetime
from typing import TYPE_CHECKING, Literal
from uuid import uuid4

from . import _protocol_frames as frames
from . import _protocol_tables as tables
from ._models import Provider, RunError, _restore_slots, _status_of
from ._outcome import outcome_holds
from ._codec.errors import WireError, _bad_frame
from ._codec.frame_reader import _validate
from ._codec.inbound import InboundFrames
from ._codec.outbound import _encode
from ._codec.results import Finished, OperationFacts, _timestamp

if TYPE_CHECKING:
    from ._transport.locate import CoreLocation

AuthMethod = Literal["browser", "code", "device", "gui", "terminal"]
AuthAction = Literal["status", "sign_in", "sign_out"]
AuthState = Literal["signed_out", "signed_in_eligible", "signed_in_ineligible", "unknown"]
AuthOutcome = Literal["succeeded", "failed", "cancelled", "timed_out"]
AuthCancellation = Literal["accepted", "missing_attempt", "missing_acknowledgment"]

_PROBLEM = tables.INPUT_MESSAGES["auth_bad_frame"]


@dataclass(frozen=True, slots=True)
class AuthResult:
    """The terminal outcome and the last verified account snapshot."""

    auth_id: str
    provider: Provider
    action: AuthAction
    outcome: AuthOutcome
    status: AuthState
    plan: str | None = None
    error: RunError | None = None
    cancellation: AuthCancellation | None = None
    #: When the plan sign-in ends (aware UTC), as this status saw it; it can lie in the past.
    sign_in_ends_at: datetime | None = None
    #: The account address, only for a status asked with `include_identity`.
    account_email: str | None = field(default=None, repr=False)

    __setstate__ = _restore_slots


@dataclass(frozen=True, slots=True)
class AuthStarted:
    """The core prepared the selected authentication operation."""

    sequence: int


@dataclass(frozen=True, slots=True)
class AuthTerminalStarted:
    """The provider's terminal login started."""

    sequence: int


@dataclass(frozen=True, slots=True)
class AuthGuiStarted:
    """The Claude CLI started its native GUI sign-in."""

    sequence: int


class _Challenge:
    """A URL that only the caller may explicitly read."""

    __slots__ = ("sequence", "_url")

    def __init__(self, sequence: int, url: str):
        self.sequence = sequence
        self._url = url

    @property
    def url(self) -> str:
        """Read the URL for immediate presentation."""
        return self._url

    def __getstate__(self):
        raise TypeError("Authentication challenges cannot be serialized.")

    def __reduce_ex__(self, protocol):
        return self.__getstate__()


class AuthBrowserChallenge(_Challenge):
    """A transient sign-in URL for the caller to show or open."""

    __slots__ = ()


class AuthDeviceChallenge(_Challenge):
    """A transient verification URL and user code for immediate presentation."""

    __slots__ = ("_code",)

    def __init__(self, sequence: int, url: str, code: str):
        super().__init__(sequence, url)
        self._code = code

    @property
    def code(self) -> str:
        """Read the short-lived code for immediate presentation."""
        return self._code


class AuthCodeChallenge(_Challenge):
    """A transient sign-in link; pass the code its page shows to `AuthSession.submit_code`."""

    __slots__ = ()


@dataclass(frozen=True, slots=True)
class _CodeAnswer:
    """What the core did with one submitted code."""

    error: RunError | None


@dataclass(frozen=True, slots=True)
class AuthFinished:
    """The terminal result. The core retains ownership if cleanup is unverified."""

    result: AuthResult


AuthEvent = (AuthStarted | AuthBrowserChallenge | AuthCodeChallenge | AuthDeviceChallenge | AuthTerminalStarted
             | AuthGuiStarted | AuthFinished)


def _not_awaited() -> RunError:
    return RunError("invalid_request", tables.AUTH_CODE_NOT_AWAITED)


def _unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError()
        result[key] = value
    return result


def _decode(line: bytes | bytearray) -> dict | None:
    try:
        value = json.loads(line.decode("utf-8"), object_pairs_hook=_unique)
        return value if type(value) is dict else None
    except (ValueError, RecursionError):
        return None


def _browser_url(url: str) -> bool:
    rule = tables.AUTH_BROWSER_ADDRESS
    prefix, refused = rule["prefix"], rule["refused"]
    if len(url) > rule["max_length"] or not url.startswith(prefix) or set(url) & set(refused):
        return False
    key_class = f"[a-zA-Z0-9{re.escape(rule['key_punctuation'])}]+"
    value_class = f"(?:[a-zA-Z0-9{re.escape(rule['value_punctuation'])}]|%[0-9a-fA-F]{{2}})*"
    pairs = [part.partition("=") for part in url[len(prefix):].split("&")]
    if any(not sep or re.fullmatch(key_class, key) is None or re.fullmatch(value_class, value) is None
           or any(not 32 <= int(code, 16) < 127 or chr(int(code, 16)) in rule["refused_escaped"]
                  for code in re.findall(r"%([0-9a-fA-F]{2})", value))
           for key, sep, value in pairs):
        return False
    params = {key: value for key, _, value in pairs}
    # The two escapes of the callback may be written in either case.
    redirect = params.get("redirect_uri", "").replace("%3a", "%3A").replace("%2f", "%2F")
    return len(params) == len(pairs) and redirect in rule["redirect_uris"]


def _admitted(value: object, table) -> bool:
    """Whether a frame's object has the members of its generated table, each as the table says."""
    try:
        _validate(value, "authentication frame", table)
    except WireError:
        return False
    return True


@dataclass(frozen=True, slots=True)
class AuthOperation(OperationFacts):
    auth_id: str
    provider: Provider
    action: AuthAction
    method: AuthMethod | None
    deadline_seconds: float
    executable: tuple[str, ...] | None
    include_identity: bool = False

    kill_core_at_expiry = tables.AUTH_KILL_CORE_AT_EXPIRY
    trace_frames = tables.AUTH_TRACE_FRAMES

    @property
    def budget(self) -> float:
        return self.deadline_seconds

    @property
    def unverifiable_cleanup(self) -> bool:
        return tables.AUTH_UNVERIFIABLE_CLEANUP.get((self.provider, self.method), False)

    @property
    def gui_progress_sequence(self) -> int | None:
        return tables.AUTH_GUI_PROGRESS.get((self.provider, self.method))

    @property
    def needs_caller_terminal(self) -> bool:
        """Whether the auth route uses the caller's terminal."""
        return (self.provider, self.method) in tables.AUTH_TERMINAL_ROUTES

    def frame(self, seconds: float) -> bytes:
        frame = {"type": "auth", **self.identity(), "deadline_seconds": seconds}
        if self.executable is not None:
            frame["executable"] = self.executable
        if self.method is not None:
            frame["method"] = self.method
        # A status always says so: the core sends the sign-in details only to an SDK that does.
        if self.action == "status":
            frame["include_identity"] = self.include_identity
        return _encode(frame)

    def identity(self) -> dict:
        return {"auth_id": self.auth_id, "provider": self.provider, "action": self.action}

    def inbound(self) -> "AuthFrames":
        return AuthFrames(self)

    def ended(self, error: RunError, inbound: object) -> Finished:
        # No decoder: the failure came before the core started.
        return self.failure(error, gui_started=isinstance(inbound, AuthFrames) and inbound.gui_started)

    def failure(self, error: RunError, *, gui_started: bool = False) -> Finished:
        """The result of a failure the SDK found itself, with the hint a core would have added."""
        requires_progress = tables.AUTH_TIMEOUT_REQUIRES_GUI.get((self.provider, self.method), False)
        if error.code in tables.AUTH_TIMEOUT_CODES and (gui_started or not requires_progress):
            hint = tables.AUTH_TIMEOUT_HINTS.get((self.provider, self.method))
            if hint:
                error = RunError(error.code, f"{error.message} {hint}")
        outcome = _status_of(error.code)
        return Finished(AuthResult(**self.identity(), outcome=outcome, status="unknown", error=error))


class AuthFrames(InboundFrames):
    """Decode auth frames, whose sentences the core words."""

    def __init__(self, operation: AuthOperation):
        super().__init__()
        self.operation = operation
        self.sequence = 0

    @property
    def gui_started(self) -> bool:
        return self.sequence == self.operation.gui_progress_sequence

    def accept(self, line):
        if not self._greeted:
            hello = super().accept(line)
            return hello
        frame = _decode(line) if len(line) <= 64 * 1024 else None
        if not self._finished and frame == {"type": "auth_keepalive"}:
            return None
        if frame is not None and not self._finished:
            result = self._result(frame) if frame.get("type") == "finished" else self._event(frame)
            if result is not None:
                return result
        raise _bad_frame(_PROBLEM)

    def _matches(self, frame):
        return all(frame.get(key) == value for key, value in self.operation.identity().items())

    def _event(self, frame):
        members = {name: value for name, value in frame.items() if name != "type"}
        if (frame.get("type") != "auth_event" or not _admitted(members, frames.AUTH_EVENT)
                or not frames.AUTH_EVENT_RULE(members) or not self._matches(members)):
            return None
        kind, data, sequence = members["kind"], members["data"], members["sequence"]
        # The order over time and the challenge the requested method answers with.
        if (sequence != self.sequence + 1
                or kind not in tables.AUTH_EVENT_KINDS[self.operation.method]
                or not _admitted(data, frames.AUTH_DATA[kind])):
            return None
        if kind == "browser_challenge":
            if not _browser_url(data["url"]):
                return None
            event = AuthBrowserChallenge(sequence, data["url"])
        elif kind == "code_challenge":
            event = AuthCodeChallenge(sequence, data["url"])
        elif kind == "code_answer":
            code = data["error_code"]
            event = _CodeAnswer(None if code is None else RunError(code, data["message"]))
        elif kind == "device_challenge":
            event = AuthDeviceChallenge(sequence, data["url"], data["code"])
        else:
            plain = {"started": AuthStarted, "terminal_started": AuthTerminalStarted, "gui_started": AuthGuiStarted}
            event = plain[kind](sequence)
        self.sequence = sequence
        return event

    def _result(self, frame):
        members = {name: value for name, value in frame.items() if name != "type"}
        if (not _admitted(members, frames.AUTH_FINISHED) or not frames.AUTH_RESULT_RULE(members["auth"])
                or not self._matches(members["auth"])
                or "account_email" in members["auth"] and not self.operation.include_identity):
            return None
        result = members["auth"]
        success, error = result["outcome"] == "succeeded", result["error"]
        # A sign-in has shown its challenge or its terminal before it can succeed.
        reached = self.sequence >= (2 if self.operation.action == "sign_in" else 1)
        if not outcome_holds(success, error, reached):
            return None
        if error is not None:
            error = RunError(error["code"], error["message"])
        self._finished = True
        return Finished(AuthResult(**self.operation.identity(), outcome=result["outcome"], status=result["status"],
                                   plan=result["plan"], error=error, cancellation=result["cancellation"],
                                   sign_in_ends_at=_timestamp(result.get("sign_in_ends_at")),
                                   account_email=result.get("account_email")))


class AuthSession:
    """Manage a pending sign-in and consume its single progress stream."""

    def __init__(self, core: "CoreLocation", provider: Provider, action: AuthAction,
                 method: AuthMethod | None, seconds: float, executable: tuple[str, ...] | None,
                 include_identity: bool = False, wishes: tuple[str, ...] = ()):
        from ._transport.core_transport import CoreTransport

        self._deadline = asyncio.get_running_loop().time() + seconds
        self._events: asyncio.Queue[AuthEvent] = asyncio.Queue(maxsize=3)
        self._accept_challenges = True
        self._transport = CoreTransport(
            core, AuthOperation(uuid4().hex, provider, action, method, seconds, executable, include_identity),
            self._receive, on_settled=self._finished, wishes=wishes,
        )
        self._consumer = False
        # One per written code, in the order the core answers them.
        self._answers: deque[asyncio.Future[RunError | None]] = deque()

    def _finished(self, terminal: Finished) -> None:
        assert isinstance(terminal.result, AuthResult)
        self._discard_challenges()
        # A code still unanswered may have reached the CLI.
        while self._answers:
            self._answered(RunError("auth_flow_failed", tables.AUTH_CODE_UNCONFIRMED))
        self._receive(AuthFinished(terminal.result))

    def _answered(self, error: RunError | None) -> None:
        if self._answers:
            answer = self._answers.popleft()
            if not answer.done():
                answer.set_result(error)

    def _receive(self, event: AuthEvent | _CodeAnswer | Finished) -> None:
        if isinstance(event, _CodeAnswer):
            self._answered(event.error)
            return
        if isinstance(event, Finished) or (isinstance(event, _Challenge) and not self._challenge_live()):
            return
        self._events.put_nowait(event)

    async def events(self) -> AsyncIterator[AuthEvent]:
        """Yield progress and one terminal event."""
        if self._consumer:
            raise RuntimeError("Only one consumer can read authentication events.")
        self._consumer = True
        while True:
            event = await self._events.get()
            if isinstance(event, _Challenge) and not self._challenge_live():
                continue
            yield event
            if isinstance(event, AuthFinished):
                return

    async def wait(self) -> AuthResult:
        """Wait for the result without consuming progress."""
        result = (await self._transport.result()).result
        assert isinstance(result, AuthResult)
        return result

    async def submit_code(self, code: str) -> RunError | None:
        """Hand a `method="code"` sign-in the code the person got for its link.

        None means the CLI has the code: `wait` says whether it accepted it.
        `invalid_request` says why nothing was written, and the sign-in goes on.
        `auth_flow_failed` means the sign-in ended first: `wait` has its outcome.
        """
        if not isinstance(code, str):
            raise TypeError("code must be a string.")
        try:
            frame = _encode({"type": "auth_code", "code": code})
        except WireError as error:
            return error.run_error()
        answer = asyncio.get_running_loop().create_future()
        self._answers.append(answer)
        if not self._transport.send_input(frame):
            self._answers.pop()
            return _not_awaited()
        return await asyncio.shield(answer)

    def _challenge_live(self) -> bool:
        return self._accept_challenges and asyncio.get_running_loop().time() < self._deadline

    def _discard_challenges(self) -> None:
        self._accept_challenges = False
        for _ in range(self._events.qsize()):
            event = self._events.get_nowait()
            if not isinstance(event, _Challenge):
                self._events.put_nowait(event)

    async def cancel(self) -> AuthResult:
        """Cancel an unfinished operation and wait for its result.

        An `auth_cleanup_unsafe` result can arrive while the core still owns cleanup.
        """
        self._discard_challenges()
        self._transport.cancel()
        return await self.wait()
