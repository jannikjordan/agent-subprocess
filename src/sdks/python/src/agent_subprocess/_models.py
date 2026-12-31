from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field, fields
from datetime import datetime
from decimal import Decimal
from pathlib import Path
from types import MappingProxyType
from typing import TYPE_CHECKING, Literal

from ._api_key import ApiKeyAuth
from ._image_input import ImageInput, snapshot_images
from ._protocol_tables import INPUT_MESSAGES, MAX_PROMPT_BYTES, STATUS_OF_CODE

Provider = Literal["codex", "claude"]
AuthStatus = Literal["signed_in", "signed_out", "subscription_required", "unknown"]
AuthSource = Literal["subscription", "api_key"]
UsageStatus = Literal["not_requested", "available", "unavailable"]
RateLimitKind = Literal["session", "weekly"]
Permission = Literal["prompt_only", "workspace_read", "user_cli", "app_tools"]
SessionMode = Literal["ephemeral", "persistent"]
RunStatus = Literal["succeeded", "failed", "timed_out", "cancelled"]
EventKind = Literal[
    "started", "activity", "answer_delta", "answer_snapshot", "report", "usage", "tool_inventory", "app_tool", "finished"
]
ReportFieldType = Literal["string", "number", "integer", "boolean"]


def _text_for_images(content: str) -> bool:
    """Whether images can be sent with this text."""
    return bool(content.strip()) and "\0" not in content


def _status_of(code: str) -> RunStatus:
    """The status of a result that failed with `code`."""
    return STATUS_OF_CODE.get(code, "failed")


def _restore_slots(instance: object, state: list[object]) -> None:
    """Use current defaults for trailing slots missing from an older pickle."""
    for index, definition in enumerate(fields(instance)):
        value = state[index] if index < len(state) else definition.default
        object.__setattr__(instance, definition.name, value)


def _freeze_native_tools(request: "RunRequest | SessionRequest") -> None:
    if type(request.native_tools) is list:
        object.__setattr__(request, "native_tools", tuple(request.native_tools))


@dataclass(frozen=True, slots=True)
class Prompt:
    """Starting UTF-8 text and optional ordered image attachments."""

    content: str = field(repr=False)

    images: tuple[ImageInput, ...] = field(default=(), kw_only=True, repr=False)

    def __post_init__(self) -> None:
        images = snapshot_images(self.images)
        if images and not (isinstance(self.content, str) and _text_for_images(self.content)):
            raise ValueError(INPUT_MESSAGES["image_text"])
        object.__setattr__(self, "images", images)

    __setstate__ = _restore_slots

    @classmethod
    def text(cls, content: str, *, images: Sequence[ImageInput] = ()) -> "Prompt":
        """Use inline instructions as the starting prompt."""
        return cls(content, images=images)

    @classmethod
    def from_file(cls, path: str | Path, *, images: Sequence[ImageInput] = ()) -> "Prompt":
        """Load a trusted UTF-8 prompt file with the application's access."""
        path = Path(path)
        if not path.is_file():
            raise ValueError("A prompt file must be a regular file.")
        with path.open("rb") as source:
            content = source.read(MAX_PROMPT_BYTES + 1)
        if len(content) > MAX_PROMPT_BYTES:
            raise ValueError(INPUT_MESSAGES["prompt_file_size"])
        return cls(content.decode("utf-8"), images=images)


@dataclass(frozen=True, slots=True)
class ReportType:
    """One milestone the provider may report: its name and typed fields.

    The fields mapping is copied once, so the request cannot change after
    construction. The core checks names, counts and types.
    """

    name: str
    fields: Mapping[str, ReportFieldType]

    def __post_init__(self) -> None:
        _freeze_fields(self)

    def __reduce__(self):
        return _reduce_fields(self)

    def __hash__(self) -> int:
        return _hash_fields(self)


@dataclass(frozen=True, slots=True)
class ReportSpec:
    """The milestone types a run may report, 1 to 16 of them."""

    reports: tuple[ReportType, ...]

    def __post_init__(self) -> None:
        if isinstance(self.reports, Sequence) and not isinstance(self.reports, str):
            object.__setattr__(self, "reports", tuple(self.reports))


@dataclass(frozen=True, slots=True)
class TaskReport:
    """A provisional milestone the model claimed in its answer.

    It is display data, not proof: a model can repeat, omit or invent one.
    Integral numbers are `int`, fractions `Decimal`.
    """

    name: str
    fields: Mapping[str, str | int | Decimal | bool] = field(repr=False)

    def __post_init__(self) -> None:
        _freeze_fields(self)

    def __reduce__(self):
        return _reduce_fields(self)

    def __hash__(self) -> int:
        return _hash_fields(self)


def _freeze_fields(item: "ReportType | TaskReport") -> None:
    """Copy a fields mapping once into a read-only view."""
    if isinstance(item.fields, Mapping):
        object.__setattr__(item, "fields", MappingProxyType(dict(item.fields)))


def _hash_fields(item: "ReportType | TaskReport") -> int:
    # Field values are hashable scalars, so equal reports can be deduplicated.
    return hash((type(item), item.name, frozenset(item.fields.items())))


def _reduce_fields(item: "ReportType | TaskReport"):
    # A mappingproxy cannot be pickled; rebuild from a plain copy instead.
    fields = dict(item.fields) if isinstance(item.fields, Mapping) else item.fields
    return type(item), (item.name, fields)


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
class AppToolsConfig:
    """One app-owned stdio server and its exact tool allowlists."""

    command: str | Path = field(repr=False)
    args: tuple[str, ...] | list[str] = field(default=(), repr=False)
    allowed_tools: tuple[str, ...] | list[str] = field(kw_only=True)
    native_tools: tuple[str, ...] | list[str] = field(default=(), kw_only=True)

    def __post_init__(self) -> None:
        for name in ("args", "allowed_tools", "native_tools"):
            value = getattr(self, name)
            if isinstance(value, Sequence) and not isinstance(value, (str, bytes, bytearray)):
                object.__setattr__(self, name, tuple(value))


@dataclass(frozen=True, slots=True)
class AppToolsServers:
    """Ordered mapping of app-owned stdio servers and a run-wide read allowlist."""

    servers: Mapping[str, AppToolsConfig] = field(repr=False)
    native_tools: tuple[str, ...] | list[str] = field(default=(), kw_only=True)

    def __post_init__(self) -> None:
        if isinstance(self.servers, Mapping):
            object.__setattr__(self, "servers", MappingProxyType(dict(self.servers)))
        if type(self.native_tools) is list:
            object.__setattr__(self, "native_tools", tuple(self.native_tools))

    def __getstate__(self):
        return [dict(self.servers), self.native_tools]

    def __setstate__(self, state):
        _restore_slots(self, state)
        self.__post_init__()


@dataclass(frozen=True, slots=True)
class RunRequest(_ModelSelection, _RunInput):
    """Instructions and launch settings for one provider run.

    Use `model_literal=True` to send a bare Codex model ID without family selection. `session="persistent"` lets the CLI
    keep the session; the result's `native_session_id` names it. `resume_session_id` continues such a session and needs
    `persistent`. Resume only an ID your application stored for the same provider, account and workspace. Pass
    `output_schema` to request a final object validated against a supported JSON Schema, or `reports` to receive typed
    milestone events. Use `answer_deltas=True` to require verified native live text. Pass `max_turns` to require native
    turn enforcement on a qualified route. Use `max_used_percent` to request thresholds for the session or weekly
    subscription windows. Unavailable readings refuse by default. Choose `on_unavailable="allow"` to permit
    independently verified inference with missing readings. Configured ordinary text uses `permissions="user_cli"` with
    keyword-only `workspace_trusted=True`, acknowledging the workspace and native CLI setup. Only qualified ephemeral
    routes can launch. Optional approval policies and native deltas require their own qualification; request deltas
    explicitly with answer_deltas=True. Use events and reply for manual cards. The app_tools profile takes an
    AppToolsConfig or an AppToolsServers mapping. It also accepts `system_prompt`, up to 16 KiB of text that replaces
    Claude's default system prompt. `auth` takes an ApiKeyAuth. An excluded schema, report, delta or turn limit raises
    `RunSettingError` when the operation starts, before a handle or event exists. Catch around `client.run`,
    `client.start` entry or `Session(...)`.
    """

    permissions: Permission = "prompt_only"
    deadline_seconds: float = 120
    session: SessionMode = "ephemeral"
    resume_session_id: str | None = field(default=None, repr=False)
    output_schema: Mapping[str, object] | None = field(default=None, repr=False)
    reports: ReportSpec | None = field(default=None, repr=False)
    answer_deltas: bool = False
    approval_policy: Literal["auto_approve", "auto_deny"] | None = field(default=None, kw_only=True)
    approval_timeout_seconds: float | None = field(default=None, kw_only=True)

    workspace_trusted: bool = field(default=False, kw_only=True)
    native_tools: tuple[str, ...] | list[str] = field(default=(), kw_only=True)
    artifact_dir: str | Path | None = field(default=None, repr=False, kw_only=True)
    tags: Mapping[str, str] | None = field(default=None, repr=False, kw_only=True)
    max_turns: int | None = field(default=None, kw_only=True)

    app_tools: AppToolsConfig | AppToolsServers | None = field(default=None, repr=False, kw_only=True)

    max_used_percent: Mapping[RateLimitKind, float] | None = field(default=None, kw_only=True)
    on_unavailable: Literal["refuse", "allow"] = field(default="refuse", kw_only=True)
    model_literal: bool = field(default=False, kw_only=True)
    system_prompt: str | None = field(default=None, repr=False, kw_only=True)
    auth: Literal["subscription"] | ApiKeyAuth = field(default="subscription", kw_only=True)

    def __post_init__(self) -> None:
        _freeze_native_tools(self)

    def __setstate__(self, state: list[object]) -> None:
        """Restore a pickle, also one with the removed `host_policy_attested` slot."""
        # The slot held a bool where `max_used_percent` holds a mapping or None.
        removed = [definition.name for definition in fields(self)].index("max_used_percent")
        if len(state) > removed and type(state[removed]) is bool:
            if state[removed]:
                raise RunSettingError("unsupported_setting", INPUT_MESSAGES["attested_removed"])
            state = [*state[:removed], *state[removed + 1:]]
        _restore_slots(self, state)


@dataclass(frozen=True, slots=True, kw_only=True)
class SubAgents:
    """Show a chat's sub-agents, within these limits. None takes the core's default.

    `ProviderInfo.feature_status(operation="interactive", selected=("sub_agents",))`
    says whether a chat can have this view.
    """

    max_active: int | None = None
    max_starts: int | None = None
    max_depth: int | None = None
    __setstate__ = _restore_slots


@dataclass(frozen=True, slots=True, kw_only=True)
class SessionRequest(_ModelSelection, _ProviderTarget):
    """Settings for opening or resuming an interactive session.

    The default user_cli profile requires workspace_trusted=True. A fresh ephemeral Claude session can use app_tools
    with AppToolsConfig or AppToolsServers. That profile also accepts `system_prompt`, up to 16 KiB of text that
    replaces Claude's default system prompt for the whole session.
    """

    workspace_trusted: bool = False
    permissions: Literal["user_cli", "app_tools"] = "user_cli"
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
    approval_policy: Literal["auto_approve", "auto_deny"] | None = None
    native_tools: tuple[str, ...] | list[str] = ()
    app_tools: AppToolsConfig | AppToolsServers | None = field(default=None, repr=False)
    system_prompt: str | None = field(default=None, repr=False)
    sub_agents: SubAgents | Literal[False] | None = None
    """None leaves sub-agents to the CLI, False switches them off, SubAgents shows them."""
    model_literal: bool = False
    context_window: int | None = None
    """The context window, in tokens, the CLI works with. None leaves it to the CLI."""

    def __post_init__(self) -> None:
        _freeze_native_tools(self)

    def __setstate__(self, state: list[object]) -> None:
        # Releases up to 0.18.0 sent a bare Codex ID as written.
        _restore_slots(self, state)
        if len(state) <= [member.name for member in fields(self)].index("model_literal"):
            object.__setattr__(self, "model_literal", True)


@dataclass(frozen=True, slots=True)
class RunError:
    """A stable error code and a summary free of raw provider diagnostics."""

    code: str
    message: str
    reason: str | None = None
    tool: str | None = None
    remedy: str | None = None
    #: When the image limit resets, in UTC, if the provider reported it.
    resets_at: datetime | None = None

    __setstate__ = _restore_slots


def _as_error(kind, error):
    """Another error type with the five fields that every one of them shares."""
    return kind(error.code, error.message, error.reason, error.tool, error.remedy)


class RunSettingError(ValueError):
    """A requested run setting is unavailable."""

    def __init__(
        self, code: str, message: str, reason: str | None = None,
        tool: str | None = None, remedy: str | None = None,
    ):
        """Store the stable code and safe explanation for the selection."""
        super().__init__(message)
        self._code = code
        self.reason = reason
        self.tool = tool
        self.remedy = remedy

    def __reduce__(self):
        return type(self), (self.code, self.message, self.reason, self.tool, self.remedy)

    @property
    def code(self) -> str:
        """Return the stable run error code."""
        return self._code

    @property
    def message(self) -> str:
        """Return the safe explanation for the request selection."""
        return str(self)


@dataclass(frozen=True, slots=True)
class RateLimitWindow:
    """A provider-reported percentage and next reset for one quota window."""

    kind: RateLimitKind
    used_percent: float
    resets_at: datetime | None
    window_minutes: int


@dataclass(frozen=True, slots=True)
class FeatureStatus:
    """Eligibility for one feature, with remaining launch checks listed separately."""

    name: str
    available: bool
    code: str | None = None
    message: str | None = None
    minimum_version: str | None = None
    deferred_checks: tuple[str, ...] = ()
    reason: str | None = None
    remedy: str | None = None
    live_verified: bool | None = None
    eligible_native_tools: tuple[str, ...] = ()

    __setstate__ = _restore_slots


if TYPE_CHECKING:
    from ._install import InstallerAvailability


@dataclass(frozen=True, slots=True)
class ModelInfo:
    """A model of a CLI's catalog. Launch with `id`, or with `family` for the latest one."""

    id: str
    display_name: str
    effort_levels: tuple[str, ...] = ()
    context_window: int | None = None
    family: str | None = None
    is_latest: bool = False
    is_default: bool = False

    def __setstate__(self, state: list[object]) -> None:
        # Releases up to 0.18.0 had `model` after `id` and `aliases` at the end.
        if len(state) == 6:
            state = [state[0], *state[2:5]]
        _restore_slots(self, state)


@dataclass(frozen=True, slots=True)
class _Origin:
    """The core that listed an inventory, and the system it ran on."""

    #: Text: a pickled path of one system does not load on another.
    path: str = field(repr=False)
    core_version: str
    features: tuple[str, ...]
    system: str
    wishes: tuple[str, ...] = ()  # the client's "local only" members
    __setstate__ = _restore_slots


@dataclass(frozen=True, slots=True)
class _Inventory:
    """What `feature_status` needs of one listed entry: the facts as the core
    sent them and its default answers. The origin is added once they are read.
    A listing that failed has its error only, and no core is asked for it."""

    facts: dict = field(default_factory=dict, repr=False)
    answers: dict = field(default_factory=dict, repr=False)
    origin: _Origin | None = field(default=None, repr=False)
    requested: str | None = None
    failure: "RunError | None" = field(default=None, repr=False)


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

    _inventory: "_Inventory | None" = field(default=None, repr=False, compare=False, init=False)
    installer: "InstallerAvailability | None" = field(default=None, compare=False, init=False)
    models: tuple[ModelInfo, ...] | None = None
    model_catalog_error: RunError | None = None
    auth_source: AuthSource | None = None

    def __setstate__(self, state: list[object]) -> None:
        # Releases 0.7.0 to 0.18.0 kept their facts in members of their own, so
        # their pickles have these lengths. They load as never probed.
        if len(state) in (13, 16, 18, 19):
            state = [*state[:10], None, *state[14:15], *state[16:19]]
        _restore_slots(self, state)

    def feature_status(
        self, *, permissions: Permission | Literal["user_cli"] = "prompt_only", session: SessionMode | None = None,
        resume: bool = False, selected: tuple[str, ...] = (),
        operation: Literal["run", "interactive", "auth"] | None = None, approval_mode: str = "ask",
        native_tools: tuple[str, ...] | list[str] = (),
    ) -> tuple[FeatureStatus, ...]:
        """Check feature eligibility without starting a provider CLI.

        Omit operation for the legacy static schema, report and delta rules.
        Explicit run or interactive queries use this inventory's worker and
        candidate facts. Interactive defaults to user_cli, persistent and ask. Each feature
        is checked together with selected. Availability means eligible to
        request, with deferred_checks still required at launch. Workspace trust
        is a launch prerequisite and is never authorized by discovery.

        A question without selected features or native tools is answered from
        the inventory. Every other one, and any about a `ProviderInfo` built by
        hand or changed with dataclasses.replace, blocks for one start of the core.
        """
        from ._status import feature_status

        return feature_status(self, permissions=permissions, session=session, resume=resume, selected=selected,
                              operation=operation, approval_mode=approval_mode, native_tools=native_tools)


@dataclass(frozen=True, slots=True)
class RunArtifact:
    """A published image file owned by the caller."""

    path: Path = field(repr=False)
    media_type: str
    byte_count: int


@dataclass(frozen=True, slots=True)
class RunUsage:
    """Provider-reported counts attributable to one run."""

    input_tokens: int | None = None
    cached_input_tokens: int | None = None
    cache_write_input_tokens: int | None = None
    output_tokens: int | None = None
    reasoning_tokens: int | None = None
    turns: int | None = None
    tool_calls: int | None = None


@dataclass(frozen=True, slots=True)
class McpServer:
    """One reported MCP server. Unknown tools or provenance are None."""

    name: str
    status: str
    source: str | None
    tools: tuple[str, ...] | None


@dataclass(frozen=True, slots=True)
class ToolInventory:
    """Provider-reported tool inventory. Native tools may be unknown before init."""

    native_tools: tuple[str, ...] | None
    mcp_servers: tuple[McpServer, ...]


@dataclass(frozen=True, slots=True)
class AppToolEvent:
    """Status of one app tool call, without arguments or results."""

    name: str
    call_id: str
    phase: Literal["call", "result", "denied"]
    is_error: bool | None = None
    server: str | None = None


@dataclass(frozen=True, slots=True)
class RunResult:
    """The terminal outcome and any opt-in quota readings or image cleanup error."""

    run_id: str
    provider: Provider
    status: RunStatus
    text: str | None = field(default=None, repr=False)
    error: RunError | None = None
    native_session_id: str | None = field(default=None, repr=False)
    actual_model: str | None = None
    usage: dict[str, int] | None = None
    structured_output: dict[str, object] | None = field(default=None, repr=False)
    artifacts: tuple[RunArtifact, ...] = ()
    usage_summary: RunUsage | None = None
    tags: Mapping[str, str] | None = field(default=None, repr=False)
    limits_hit: tuple[Literal["max_turns"], ...] = ()
    partial_text: str | None = field(default=None, repr=False)

    tool_inventory: ToolInventory | None = None
    usage_readings: tuple[RateLimitWindow, ...] = ()
    image_cleanup_error: RunError | None = None
    resolved_model: str | None = None
    auth_source: AuthSource | None = None

    __setstate__ = _restore_slots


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
    report: TaskReport | None = field(default=None, repr=False)
    usage_summary: RunUsage | None = None
    tags: Mapping[str, str] | None = field(default=None, repr=False)

    tool_inventory: ToolInventory | None = None
    app_tool: AppToolEvent | None = None

    __setstate__ = _restore_slots
