"""Host authentication types and a dedicated decoder for transient challenges."""

import asyncio
import json
import re
from collections.abc import AsyncIterator
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal
from uuid import uuid4

from . import _protocol_tables as tables
from ._install import _text
from ._models import Provider, RunError
from ._outcome import outcome_holds
from ._wire import Finished, InboundFrames, _bad_frame, _encode

if TYPE_CHECKING:
    from ._core import CoreLocation

AuthMethod = Literal["browser", "device", "gui", "terminal"]
AuthAction = Literal["status", "sign_in", "sign_out"]
AuthState = Literal["signed_out", "signed_in_eligible", "signed_in_ineligible", "unknown"]
AuthOutcome = Literal["succeeded", "failed", "cancelled", "timed_out"]
AuthCancellation = Literal["accepted", "missing_attempt", "missing_acknowledgment"]

_PROBLEM = "The core sent an invalid authentication frame."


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


@dataclass(frozen=True, slots=True)
class AuthFinished:
    """The terminal result. The core retains ownership if cleanup is unverified."""

    result: AuthResult


AuthEvent = AuthStarted | AuthBrowserChallenge | AuthDeviceChallenge | AuthTerminalStarted | AuthGuiStarted | AuthFinished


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


def _device_code(code: str) -> bool:
    rule = tables.AUTH_DEVICE_ADDRESS
    allowed = f"[a-zA-Z0-9{re.escape(rule['code_punctuation'])}]+"
    return rule["code_min"] <= len(code) <= rule["code_max"] and re.fullmatch(allowed, code) is not None


@dataclass(frozen=True, slots=True)
class AuthOperation:
    auth_id: str
    provider: Provider
    action: AuthAction
    method: AuthMethod | None
    deadline_seconds: float
    executable: tuple[str, ...] | None

    @property
    def budget(self) -> float:
        return self.deadline_seconds

    @property
    def is_gui(self) -> bool:
        return self.provider == "claude" and self.method == "gui"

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
        return _encode(frame)

    def identity(self) -> dict:
        return {"auth_id": self.auth_id, "provider": self.provider, "action": self.action}

    def inbound(self) -> "AuthFrames":
        return AuthFrames(self)

    def failure(self, error: RunError, *, gui_started: bool = False) -> Finished:
        """The result of a failure the SDK found itself, with the hint a core would have added."""
        if error.code == "timeout" and (gui_started or not self.is_gui):
            hint = tables.AUTH_TIMEOUT_HINTS.get((self.provider, self.method))
            if hint:
                error = RunError(error.code, f"{error.message} {hint}")
        outcome = {"cancelled": "cancelled", "timeout": "timed_out"}.get(error.code, "failed")
        return Finished(AuthResult(**self.identity(), outcome=outcome, status="unknown", error=error))


class AuthFrames(InboundFrames):
    """Decode auth frames, whose sentences the core words."""

    def __init__(self, operation: AuthOperation):
        super().__init__()
        self.operation = operation
        self.sequence = 0

    @property
    def gui_started(self) -> bool:
        return self.operation.is_gui and self.sequence == 2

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
        if (set(frame) != {"type", "auth_id", "provider", "action", "sequence", "kind", "data"}
                or frame["type"] != "auth_event" or not self._matches(frame)
                or type(frame["sequence"]) is not int or frame["sequence"] != self.sequence + 1):
            return None
        kind, data, sequence = frame["kind"], frame["data"], frame["sequence"]
        if type(data) is not dict:
            return None
        event = None
        if sequence == 1 and kind == "started" and not data:
            event = AuthStarted(sequence)
        if sequence == 2 and self.operation.action == "sign_in" and kind == _SIGN_IN_EVENT_KIND.get(self.operation.method):
            url = data.get("url")
            if kind == "browser_challenge" and set(data) == {"url"} and type(url) is str and _browser_url(url):
                event = AuthBrowserChallenge(sequence, url)
            if kind == "device_challenge" and set(data) == {"url", "code"} and url == tables.AUTH_DEVICE_ADDRESS["url"]:
                code = data["code"]
                if type(code) is str and _device_code(code):
                    event = AuthDeviceChallenge(sequence, url, code)
            if kind == "terminal_started" and not data:
                event = AuthTerminalStarted(sequence)
            if kind == "gui_started" and self.operation.provider == "claude" and not data:
                event = AuthGuiStarted(sequence)
        if event is not None:
            self.sequence = sequence
        return event

    def _result(self, frame):
        if set(frame) != {"type", "auth"} or type(frame["auth"]) is not dict:
            return None
        result = frame["auth"]
        if (set(result) != {"auth_id", "provider", "action", "outcome", "status", "plan", "error", "cancellation"}
                or not self._matches(result)):
            return None
        outcome, status, plan, error, cancellation = (
            result[key] for key in ("outcome", "status", "plan", "error", "cancellation")
        )
        if (type(outcome) is not str or outcome not in tables.AUTH_OUTCOMES
                or type(status) is not str or status not in tables.AUTH_STATES
                or (plan is not None and (type(plan) is not str or plan not in tables.AUTH_PLANS))
                or (cancellation is not None and (type(cancellation) is not str or cancellation not in tables.AUTH_CANCELLATIONS))):
            return None
        if error is not None:
            if (type(error) is not dict or set(error) != {"code", "message"} or not _text(error["message"])
                    or type(error["code"]) is not str or error["code"] not in tables.AUTH_ERROR_CODES):
                return None
            error = RunError(error["code"], error["message"])
        action = self.operation.action
        expected = {"sign_in": "signed_in_eligible", "sign_out": "signed_out"}
        # A sign-in has shown its challenge or its terminal before it can succeed.
        promised = self.sequence >= (2 if action == "sign_in" else 1) and status == expected.get(action, status)
        if not outcome_holds(outcome == "succeeded", error, promised):
            return None
        self._finished = True
        return Finished(AuthResult(**self.operation.identity(), outcome=outcome, status=status,
                                   plan=plan, error=error, cancellation=cancellation))


_SIGN_IN_EVENT_KIND = {"browser": "browser_challenge", "device": "device_challenge", "terminal": "terminal_started", "gui": "gui_started"}


class AuthSession:
    """Manage a pending sign-in and consume its single progress stream."""

    def __init__(self, core: "CoreLocation", provider: Provider, action: AuthAction,
                 method: AuthMethod | None, seconds: float, executable: tuple[str, ...] | None):
        from ._core import CoreTransport

        self._deadline = asyncio.get_running_loop().time() + seconds
        self._events: asyncio.Queue[AuthEvent] = asyncio.Queue(maxsize=3)
        self._accept_challenges = True
        self._transport = CoreTransport(
            core, AuthOperation(uuid4().hex, provider, action, method, seconds, executable),
            self._receive, on_settled=self._finished,
        )
        self._consumer = False

    def _finished(self, terminal: Finished) -> None:
        assert isinstance(terminal.result, AuthResult)
        if terminal.result.outcome == "timed_out":
            self._discard_challenges()
        self._receive(AuthFinished(terminal.result))

    def _receive(self, event: AuthEvent | Finished) -> None:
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
