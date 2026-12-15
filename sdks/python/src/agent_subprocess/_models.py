from collections.abc import Mapping
from dataclasses import dataclass, field, fields
from datetime import datetime
from pathlib import Path
from typing import Literal

MAX_PROMPT_BYTES = 1_048_576

Provider = Literal["codex", "claude"]
AuthStatus = Literal["signed_in", "signed_out", "subscription_required", "unknown"]
UsageStatus = Literal["not_requested", "available", "unavailable"]
RateLimitKind = Literal["session", "weekly"]
Permission = Literal["prompt_only", "workspace_read"]
SessionMode = Literal["ephemeral", "persistent"]
RunStatus = Literal["succeeded", "failed", "timed_out", "cancelled"]
EventKind = Literal[
    "started", "activity", "answer_delta", "answer_snapshot", "finished"
]


def _restore_run_fields(instance: object, state: list[object]) -> None:
    """Supply the trailing field default when unpickling a pre-schema run."""
    for index, definition in enumerate(fields(instance)):
        value = state[index] if index < len(state) else definition.default
        object.__setattr__(instance, definition.name, value)


@dataclass(frozen=True, slots=True)
class Prompt:
    """A starting prompt to send as UTF-8 text on stdin."""

    content: str = field(repr=False)

    @classmethod
    def text(cls, content: str) -> "Prompt":
        """Use inline instructions as the starting prompt."""
        return cls(content)

    @classmethod
    def from_file(cls, path: str | Path) -> "Prompt":
        """Load a trusted UTF-8 prompt file with the application's access."""
        path = Path(path)
        if not path.is_file():
            raise ValueError("A prompt file must be a regular file.")
        with path.open("rb") as source:
            content = source.read(MAX_PROMPT_BYTES + 1)
        if len(content) > MAX_PROMPT_BYTES:
            raise ValueError("The prompt exceeds the 1 MiB limit.")
        return cls(content.decode("utf-8"))


@dataclass(frozen=True, slots=True)
class _ProviderTarget:
    provider: Provider
    cwd: str | Path = field(repr=False)


@dataclass(frozen=True)
class _ModelSelection:
    # Concrete requests allocate these slots in their own field order.
    __slots__ = ()

    model: str | None = None
    effort: str | None = None


@dataclass(frozen=True, slots=True)
class _RunInput(_ProviderTarget):
    prompt: Prompt


@dataclass(frozen=True, slots=True)
class RunRequest(_ModelSelection, _RunInput):
    """Instructions and launch settings for one provider run.

    `session="persistent"` lets the CLI keep the session; the result's
    `native_session_id` names it. `resume_session_id` continues such a
    session and needs `persistent`. Resume only an ID your application
    stored for the same provider, account and workspace.
    Pass `output_schema` to request a final object validated against a
    supported JSON Schema.
    """

    permissions: Permission = "prompt_only"
    deadline_seconds: float = 120
    session: SessionMode = "ephemeral"
    resume_session_id: str | None = field(default=None, repr=False)
    output_schema: Mapping[str, object] | None = field(default=None, repr=False)

    __setstate__ = _restore_run_fields


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionRequest(_ModelSelection, _ProviderTarget):
    """Settings for opening or resuming an interactive session."""

    workspace_trusted: bool
    permissions: Literal["user_cli"] = "user_cli"
    approval_mode: str = "ask"
    resume_session_id: str | None = field(default=None, repr=False)
    title: str | None = field(default=None, repr=False)
    startup_timeout_seconds: float | None = None
    turn_deadline_seconds: float | None = None
    approval_timeout_seconds: float | None = None
    idle_close_seconds: float | None = None
    env_passthrough: tuple[str, ...] | None = None
    trust_workspace: bool | None = None
    acknowledge_unrestricted: bool = False
    session: SessionMode = "persistent"

    def __setstate__(self, state: list[object]) -> None:
        """Restore the persistent retention used by requests pickled in 0.5.0."""
        for request_field, value in zip(fields(self), state):
            object.__setattr__(self, request_field.name, value)
        if not hasattr(self, "session"):
            object.__setattr__(self, "session", "persistent")


@dataclass(frozen=True, slots=True)
class RunError:
    """A stable error code and a summary free of raw provider diagnostics."""

    code: str
    message: str


class RunSettingError(ValueError):
    """A requested run setting is unavailable."""

    def __init__(self, code: str, message: str):
        """Store the code and safe explanation supplied by the core."""
        super().__init__(message)
        self._code = code

    @property
    def code(self) -> str:
        """Return the stable run error code."""
        return self._code

    @property
    def message(self) -> str:
        """Return the same explanation used by the run error."""
        return str(self)


@dataclass(frozen=True, slots=True)
class RateLimitWindow:
    """A provider-reported percentage and next reset for one quota window."""

    kind: RateLimitKind
    used_percent: float
    resets_at: datetime | None
    window_minutes: int


@dataclass(frozen=True, slots=True)
class ProviderInfo:
    """The installed CLI and a privacy-safe snapshot of its account status."""

    provider: Provider
    executable: Path | None = field(default=None, repr=False)
    version: str | None = None
    compatible: bool = False
    auth_status: AuthStatus = "unknown"
    plan: str | None = None
    limits: tuple[RateLimitWindow, ...] = ()
    usage_status: UsageStatus = "not_requested"
    error: RunError | None = None
    features: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class RunResult:
    """The terminal outcome, with a structured object after opted-in success."""

    run_id: str
    provider: Provider
    status: RunStatus
    text: str | None = field(default=None, repr=False)
    error: RunError | None = None
    native_session_id: str | None = field(default=None, repr=False)
    actual_model: str | None = None
    usage: dict[str, int] | None = None
    structured_output: dict[str, object] | None = field(default=None, repr=False)

    __setstate__ = _restore_run_fields


@dataclass(frozen=True, slots=True)
class RunEvent:
    """A normalized event from one run, ordered by its sequence number."""

    run_id: str
    provider: Provider
    sequence: int
    kind: EventKind
    text: str | None = field(default=None, repr=False)
    activity: str | None = None
    result: RunResult | None = None
