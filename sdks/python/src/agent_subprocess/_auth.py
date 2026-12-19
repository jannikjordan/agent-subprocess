"""Host authentication types and a dedicated decoder for transient challenges."""

import asyncio
import json
import re
from collections.abc import AsyncIterator
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal
from uuid import uuid4

from . import _protocol_tables as tables
from ._models import Provider, RunError
from ._wire import Finished, InboundFrames, MissingCoreFeature, _bad_frame, _encode

if TYPE_CHECKING:
    from ._core import CoreLocation

AuthMethod = Literal["browser", "device", "gui", "terminal"]
AuthAction = Literal["status", "sign_in", "sign_out"]
AuthState = Literal["signed_out", "signed_in_eligible", "signed_in_ineligible", "unknown"]
AuthOutcome = Literal["succeeded", "failed", "cancelled", "timed_out"]
AuthCancellation = Literal["accepted", "missing_attempt", "missing_acknowledgment"]

_BROWSER = "Codex's loopback callback on ports 1455 and 1457 can cancel another login on the same host."
_TERMINAL_REMEDY = "Run `claude auth login` once in a terminal on this host, then try again."
_PROBLEM = "The core sent an invalid authentication frame."
_DEVICE_TIMEOUT = (
    "If the verification page reported an error, check that device code authorization is enabled "
    "in ChatGPT Settings > Security."
)
_MESSAGES = {
    "auth_check_failed": "Verify Claude Code's authentication status and try again.",
    "auth_cleanup_unsafe": "A Claude Code descendant may still be running. Verification is unsafe and the account state is unknown.",
    "auth_terminal_required": _TERMINAL_REMEDY,
    "cli_too_old": "Upgrade Claude Code or select a compatible executable.",
    "subscription_required": "Sign in with an eligible Claude subscription.",
    "unqualified_platform": _TERMINAL_REMEDY,
    "auth_busy": "Another operation is changing this provider's credentials.",
    "auth_device_disabled": "Enable device code authorization for Codex in ChatGPT Settings > Security.",
    "auth_flow_failed": "The authentication operation could not be verified. Check the CLI and try again.",
    "auth_port_conflict": "Codex's browser callback port is in use.",
    "auth_superseded": "The Codex account changed before sign-in completed.",
    "cancelled": "The authentication operation was cancelled.",
    "cli_missing": "Install the requested official provider CLI.",
    "core_error": "The core could not complete authentication.",
    "invalid_request": "The authentication request is invalid.",
    "provider_error": "The host could not run the provider CLI.",
    "timeout": "The authentication operation exceeded its deadline.",
    "unsupported_setting": "This authentication route, CLI or credential store is unsupported.",
}
_CODEX_LOGOUT_MESSAGES = frozenset({
    "Codex logout failed because the App Server host owns the configured authentication.",
    "The Codex App Server rejected the logout request (JSON-RPC error -32600).",
    "Codex logout failed to delete auth from the keyring.",
    "Codex logout failed to delete auth from encrypted storage.",
    "Codex logout failed to load auth from the keyring.",
    "Codex logout failed to load auth from encrypted storage.",
    "Codex logout failed to parse stored authentication.",
    "Codex logout was denied access to the authentication store.",
    "The Codex App Server could not complete logout (JSON-RPC error -32603).",
})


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
    prefix = "https://auth.openai.com/oauth/authorize?"
    if len(url) > 4096 or not url.startswith(prefix):
        return False
    pairs = [part.partition("=") for part in url[len(prefix):].split("&")]
    if any(not sep or re.fullmatch(r"[a-zA-Z0-9_]+", key) is None
           or re.fullmatch(r"(?:[a-zA-Z0-9._~+\-]|%[0-9a-fA-F]{2})*", value) is None
           or any(not 32 <= int(code, 16) < 127 or int(code, 16) in (35, 37, 92)
                  for code in re.findall(r"%([0-9a-fA-F]{2})", value))
           for key, sep, value in pairs):
        return False
    params = {key: value for key, _, value in pairs}
    return len(params) == len(pairs) and re.fullmatch(
        r"http%3[aA]%2[fF]%2[fF]127\.0\.0\.1%3[aA]145[57]%2[fF]auth%2[fF]callback",
        params.get("redirect_uri", ""),
    ) is not None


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
        return self.provider == "claude" and self.method == "terminal"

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

    def _timeout_hint(
        self, error: RunError, *, gui_started: bool = False, status: AuthState = "unknown",
    ) -> RunError:
        if error.code == "timeout" and self.provider == "codex" and self.method == "device":
            return RunError("timeout", f"{error.message} {_DEVICE_TIMEOUT}")
        if error.code == "timeout" and gui_started:
            if status in ("signed_out", "unknown"):
                return RunError("timeout", f"{error.message} {_TERMINAL_REMEDY}")
            if status == "signed_in_ineligible":
                return RunError("timeout", f"{error.message} {_MESSAGES['subscription_required']}")
        return error

    def failure(self, error: RunError, *, gui_started: bool = False) -> Finished:
        error = self._timeout_hint(error, gui_started=gui_started)
        outcome = {"cancelled": "cancelled", "timeout": "timed_out"}.get(error.code, "failed")
        return Finished(AuthResult(**self.identity(), outcome=outcome, status="unknown", error=error))


class AuthFrames(InboundFrames):
    """Decode auth frames without forwarding arbitrary provider text."""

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
            if "auth" not in hello.features:
                raise MissingCoreFeature("unsupported_setting", "The bundled core does not support authentication.")
            if self.operation.method == "gui" and "claude_gui_auth" not in hello.features:
                raise MissingCoreFeature("unsupported_setting", _TERMINAL_REMEDY)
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
            if kind == "device_challenge" and set(data) == {"url", "code"} and url == "https://auth.openai.com/codex/device":
                code = data["code"]
                if type(code) is str and re.fullmatch(r"[a-zA-Z0-9-]{4,32}", code):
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
                or (cancellation is not None and (type(cancellation) is not str or cancellation not in tables.AUTH_CANCELLATIONS))
                or (cancellation is not None and self.operation.action != "sign_in")
                or (plan is not None and status not in ("signed_in_eligible", "signed_in_ineligible"))):
            return None
        gui = self.operation.is_gui
        if gui and cancellation is not None:
            return None
        if outcome == "succeeded":
            expected = {"sign_in": "signed_in_eligible", "sign_out": "signed_out"}
            if (error is not None or cancellation is not None or self.sequence == 0
                    or self.operation.action == "sign_in" and self.sequence != 2
                    or expected.get(self.operation.action, status) != status):
                return None
        else:
            if type(error) is not dict or set(error) != {"code", "message"} or type(error["message"]) is not str:
                return None
            code = error["code"]
            if type(code) is not str or code not in tables.AUTH_ERROR_CODES:
                return None
            if outcome != {"timeout": "timed_out", "cancelled": "cancelled"}.get(code, "failed"):
                return None
            if not self._valid_route_error(code, status, gui):
                return None
            terminal_failures = (
                "The caller's terminal settings could not be restored.",
                "A Claude Code descendant may still be running. Verification is unsafe and the account state is unknown.",
            )
            if code == "auth_flow_failed" and self.operation.method == "terminal" and error["message"] in terminal_failures:
                message = error["message"]
            elif (code == "auth_flow_failed" and self.operation.provider == "codex"
                  and self.operation.action == "sign_out" and error["message"] in _CODEX_LOGOUT_MESSAGES):
                message = error["message"]
            elif code == "unsupported_setting" and self.operation.method == "browser":
                message = _BROWSER
            elif gui and code == "protocol_error":
                message = _PROBLEM
            elif gui and code == "permission_denied":
                message = "The host denied access to the CLI."
            else:
                message = _MESSAGES.get(code, _MESSAGES["core_error"])
            error = self.operation._timeout_hint(
                RunError(code, message), gui_started=self.gui_started, status=status,
            )
        self._finished = True
        return Finished(AuthResult(**self.operation.identity(), outcome=outcome, status=status,
                                   plan=plan, error=error, cancellation=cancellation))


    def _valid_route_error(self, code, status, gui):
        gui_only = {
            "auth_cleanup_unsafe", "auth_terminal_required", "auth_check_failed",
            "cli_too_old", "subscription_required", "unqualified_platform",
        }
        if not gui:
            return code not in gui_only
        if code in {"cancelled", "timeout", "invalid_request", "protocol_error"}:
            # Exec may have become possible before a launch event was confirmed.
            return True
        if code == "auth_cleanup_unsafe":
            return self.sequence >= 1 and status == "unknown"
        if code == "auth_check_failed":
            return status == "unknown"
        if code == "subscription_required":
            return self.sequence >= 1 and status == "signed_in_ineligible"
        if code == "auth_terminal_required":
            return status == "signed_out" if self.gui_started else self.sequence == 0 and status != "unknown"
        if code == "auth_flow_failed":
            return status == "signed_in_eligible" if self.gui_started else self.sequence == 1 or status == "unknown"
        return self.sequence == 0 and status == "unknown" and code in {
            "auth_busy", "cli_missing", "cli_too_old", "core_error", "permission_denied",
            "provider_error", "unqualified_platform", "unsupported_setting",
        }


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
