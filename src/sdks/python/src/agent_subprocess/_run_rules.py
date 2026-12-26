"""Static run-mode rules: which run features a selection excludes, and why.

One ordered table (`x-run-mode-rules` in src/protocol/schema/run.schema.json) is
generated into `_protocol_tables` and into the core, so the SDK and the core
refuse a request with the same code and words before any CLI starts.
Evaluation reads only the selection and packaged evidence: no probe, flag,
path or login.
"""

from collections.abc import Callable, Mapping
from dataclasses import dataclass, replace
import math
from types import MappingProxyType
from pathlib import Path
import re
import sys

from . import _protocol_tables as _tables

FEATURES = tuple(feature["name"] for feature in _tables.RUN_FEATURES)
_FEATURES = {feature["name"]: feature for feature in _tables.RUN_FEATURES}
_ROUTE_KEYS = ("provider", "os", "permissions", "retention")


@dataclass(frozen=True, slots=True)
class RunMode:
    """A run's static selection in request spelling.

    `retention` is `ephemeral`, `persistent` or `resume`; `features` may list
    the requested run features in any order.
    """

    provider: str
    os: str
    permissions: str
    retention: str
    features: tuple[str, ...]

    def requested(self) -> tuple[str, ...]:
        """The requested features in table order."""
        return tuple(name for name in FEATURES if name in self.features)


# Whether a feature has evidence on the route of a mode.
Eligible = Callable[[str, RunMode], bool]


def verified(feature: str, mode: RunMode) -> bool:
    """Whether the packaged evidence has a passing receipt for this route."""
    route = tuple(getattr(mode, key) for key in _ROUTE_KEYS)
    return (feature, *route) in _tables.RUN_EVIDENCE and (
        mode.permissions != "user_cli" or ("run_user_cli", *route) in _tables.RUN_EVIDENCE
    )


def refusal(mode: RunMode, eligible: Eligible = verified) -> tuple[str, str] | None:
    """The (code, message) refusing an excluded selection, else None.

    The message joins every matching reason in table order, then one
    alternative per requested feature.
    """
    found = _reasons(mode, eligible)
    if not found:
        return None
    alternatives = [_alternative(feature, mode, eligible) for feature in mode.requested()]
    return found[0][0], " ".join([*(text for _, text in found), *alternatives])


def _reasons(mode: RunMode, eligible: Eligible) -> list[tuple[str, str]]:
    found = []
    requested = mode.requested()
    for rule in _tables.RUN_RULES:
        if rule["fallback"]:
            # A route without evidence matters only for an otherwise legal shape.
            if found:
                break
            usage = tuple(name for name in _tables.RUN_USAGE_FEATURES if name in mode.features)
            found.extend(
                (rule["code"], _render(rule["reason"], mode, (feature,)))
                for feature in (*requested, *usage) if not eligible(feature, mode)
            )
            break
        elif len(requested) >= rule["min_features"] and all(
            not rule[key] or getattr(mode, key) in rule[key] for key in _ROUTE_KEYS
        ):
            named = tuple(feature for feature in requested if not rule["features"] or feature in rule["features"])
        else:
            continue
        if named:
            found.append((rule["code"], _render(rule["reason"], mode, named)))
    return found


def _alternative(feature: str, mode: RunMode, eligible: Eligible) -> str:
    """One fresh ephemeral selection for `feature` alone: the current profile if
    it qualifies, else the fallback profile. Without evidence for either, the
    text names the build it needs instead of a local switch."""
    if future := _FEATURES[feature]["future"].get(mode.provider):
        target = replace(mode, permissions="user_cli", retention="ephemeral", features=(feature,))
        if not _reasons(target, eligible):
            return future.split(". ", 1)[1]
        return future
    remedy = _tables.RUN_REMEDY
    target = replace(mode, retention=remedy["retention"], features=(feature,))
    if _reasons(target, eligible):
        target = replace(target, permissions=remedy["fallback_permissions"])
    settings = [
        *(clause.format(permissions=target.permissions).replace("workspace_trusted=False", "workspace_trusted=True" if target.permissions == "user_cli" else "workspace_trusted=False") for clause in remedy["settings"]),
        *(_FEATURES[name]["keep" if name == feature else "omit"] for name in FEATURES),
    ]
    text = remedy["alternative"].format(feature=_FEATURES[feature]["label"], settings=", ".join(settings))
    if not _reasons(target, eligible):
        return text
    build = remedy["missing_build"].format(
        provider=_label("provider", mode.provider), capability=feature,
        permissions=target.permissions, retention=_label("retention", target.retention),
    )
    return f"{build} {text}"


def _render(template: str, mode: RunMode, features: tuple[str, ...]) -> str:
    return template.format(
        features=", ".join(_FEATURES[name]["label"] if name in _FEATURES else name for name in features),
        subject=", ".join(_FEATURES[name]["subject"] if name in _FEATURES else name for name in features),
        os=_tables.RUN_LABELS["os"].get(mode.os, "this host"),
        **{key: _label(key, getattr(mode, key)) for key in _ROUTE_KEYS if key != "os"},
    )


def _label(key: str, value: str) -> str:
    # Callers pass only table values, so a missing label is a programming error.
    return _tables.RUN_LABELS[key][value]


def invalid_selector(parameter: str) -> tuple[str, str]:
    """A selector error that never repeats a supplied value."""
    return "invalid_request", _tables.RUN_VALIDATION_MESSAGES["selector"].format(
        parameter=parameter, domain=_tables.RUN_SELECTOR_DOMAINS[parameter],
    )


def selection(permissions: object, session: object, resume: object, answer_deltas: object = False) -> tuple[str, str] | None:
    """Validate selectors in protocol order without looking at the payload."""
    if type(permissions) is not str or permissions not in _tables.RUN_LABELS["permissions"]:
        return invalid_selector("permissions")
    if type(session) is not str or session not in {"ephemeral", "persistent"}:
        return invalid_selector("session")
    if resume is not None and (type(resume) is not str or not re.fullmatch(
        r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", resume
    )):
        return invalid_selector("resume_session_id")
    if type(answer_deltas) is not bool:
        return invalid_selector("answer_deltas")
    if resume is not None and session != "persistent":
        return "invalid_request", _tables.RUN_VALIDATION_MESSAGES["retention_pair"]
    return None


def host_os() -> str:
    """The closed host label used by the packaged rules."""
    return "linux" if sys.platform.startswith("linux") else sys.platform


_NATIVE_RULES = _tables.NATIVE_TOOL_RULES
_NATIVE_MESSAGES = _NATIVE_RULES["messages"]


def native_tool_selection(value: object) -> tuple[str, ...]:
    """Check the closed vocabulary before using selection values in diagnostics."""
    if type(value) not in (tuple, list) or any(
        type(name) is not str or name not in _tables.NATIVE_TOOL_NAMES for name in value
    ) or len(set(value)) != len(value):
        from ._models import RunSettingError

        raise RunSettingError("invalid_request", _NATIVE_MESSAGES["invalid"],
                              "invalid", "native_tools", _NATIVE_MESSAGES["invalid_remedy"])
    return tuple(value)


def native_artifact_dir(value: object, tools: tuple[str, ...]) -> str | None:
    """Check the destination spelling without accessing the filesystem."""
    from ._models import RunSettingError
    from ._wire import WireError, _path_text

    image = "image_generation" in tools
    if value is None and not image:
        return None
    if image:
        try:
            path = _path_text(value, "artifact directory")
        except WireError:
            pass
        else:
            if path and "\0" not in path:
                return path
    raise RunSettingError("invalid_request", _NATIVE_MESSAGES["artifact_dir"],
                          "invalid", "image_generation", _NATIVE_MESSAGES["artifact_remedy"])


def native_tool_route(tool: str, provider: str, permissions: str, retention: str):
    """The (minimum version, live verified) facts of a route on this host."""
    key = (tool, provider, host_os(), "run", permissions, retention)
    return next((row[6:] for row in _tables.NATIVE_TOOL_CANDIDATES if row[:6] == key), None)


def _version_numbers(version: str | None) -> tuple[int, ...] | None:
    match = re.fullmatch(r"(?:codex-cli )?([0-9]+)\.([0-9]+)\.([0-9]+)(?: \(Claude Code\))?", version or "")
    if not match or any(number != "0" and number.startswith("0") for number in match.groups()):
        return None
    return tuple(map(int, match.groups()))


def native_tool_failure(
    provider: str, tool: str, *, configured: bool, resume: bool,
    permissions: str = "prompt_only", retention: str = "ephemeral", composed: bool = False,
) -> tuple[str, ...] | None:
    """Give requests and discovery the same native tool policy."""
    if not (configured or resume or composed) and native_tool_route(tool, provider, permissions, retention):
        return None
    candidates = _NATIVE_RULES["tools"][tool]
    remedy = _NATIVE_MESSAGES["remedy"]
    if configured:
        reason, remedy = "configured", _NATIVE_MESSAGES["configured_remedy"]
    elif resume:
        reason, remedy = "resume", _NATIVE_MESSAGES["resume_remedy"]
    elif not candidates:
        reason = "deferred"
    elif provider not in candidates:
        reason = "unmapped"
    else:
        reason = "unverified"
    message_key = reason
    if reason == "unverified" and provider == "codex" and tool == "web_search" and retention == "ephemeral":
        message_key = "codex_search_unavailable"
    return "unsupported_setting", f"{_NATIVE_MESSAGES[message_key]} {remedy}", reason, tool, remedy


TURN_LIMIT_REMEDY = (
    'Omit max_turns or use a worker and Claude CLI with verified native turn limits '
    'for fresh ephemeral workspace_read runs on macOS.'
)
TURN_LIMIT_UPGRADE = "Upgrade the SDK and bundled core together or omit max_turns."


def validate_max_turns(value: object) -> None:
    """Validate the positive integer range shared with the core."""
    from ._models import RunSettingError

    if type(value) is not int or not 1 <= value <= _tables.MAX_TURNS:
        raise RunSettingError("invalid_request", f"max_turns must be an integer from 1 to {_tables.MAX_TURNS}.")


def _refuse_app_settings(request):
    """Refuse settings of the app profile under any other one."""
    from ._models import RunSettingError

    if request.app_tools is not None:
        raise RunSettingError("unsupported_setting", 'App tools settings require permissions="app_tools".')
    if request.system_prompt is not None:
        raise RunSettingError("unsupported_setting", 'system_prompt requires permissions="app_tools".')


def _check_system_prompt(text):
    """Check the app's replacement for Claude's default prompt without repeating it."""
    from ._models import RunSettingError

    try:
        valid = text is None or (
            type(text) is str and bool(text.strip()) and "\0" not in text
            and len(text.encode()) <= MAX_SYSTEM_PROMPT_BYTES
        )
    except UnicodeEncodeError:
        valid = False
    if not valid:
        raise RunSettingError(
            "invalid_request",
            "Supply a nonempty system_prompt of at most 16 KiB of UTF-8 text without NUL characters.",
        )


def app_tools_config(request):
    """Validate the app profile before preparing its wire fields."""
    from ._models import RunSettingError

    if request.permissions != "app_tools":
        _refuse_app_settings(request)
        return None
    if request.max_turns is not None:
        validate_max_turns(request.max_turns)
        raise RunSettingError(
            "limit_unsupported", "Claude app_tools cannot be combined with max_turns.",
            remedy=TURN_LIMIT_REMEDY,
        )
    if request.provider != "claude":
        raise RunSettingError("unsupported_setting", "The app_tools permission profile is available only with Claude.")
    if (request.session != "ephemeral" or request.resume_session_id is not None
            or request.native_tools != () or request.artifact_dir is not None
            or request.workspace_trusted is not False or request.approval_policy is not None
            or request.approval_timeout_seconds is not None or request.output_schema is not None
            or request.reports is not None or request.answer_deltas is not False):
        raise RunSettingError("unsupported_setting", "Claude app_tools requires a fresh ephemeral run and its own tool allowlists.")
    config = _app_tools_server_config(request.app_tools)
    _check_system_prompt(request.system_prompt)
    return config


def session_launch_config(request):
    """Check session consent and return the validated app server config, if selected."""
    from ._models import RunSettingError

    if request.permissions != "app_tools":
        _refuse_app_settings(request)
        if request.permissions == "user_cli" and request.workspace_trusted is not True:
            raise RunSettingError(
                "invalid_request",
                'Set workspace_trusted=True to acknowledge the workspace for a user_cli session.',
            )
        return None
    if request.provider != "claude":
        raise RunSettingError("unsupported_setting", "The app_tools permission profile is available only with Claude.")
    if (request.session != "ephemeral" or request.resume_session_id is not None
            or request.title is not None or request.env_passthrough is not None
            or request.workspace_trusted is not False or request.trust_workspace is not None
            or request.approval_mode != "ask" or request.acknowledge_unrestricted is not False
            or request.approval_policy is not None or request.approval_timeout_seconds is not None
            or request.native_tools != ()):
        raise RunSettingError(
            "unsupported_setting",
            "A Claude app_tools session has to be fresh and ephemeral, without trust, approval, environment or native tool settings.",
        )
    fields = _app_tools_server_config(request.app_tools)
    if fields.pop("native_tools"):
        raise RunSettingError("unsupported_setting", "A Claude app_tools session offers only app tools. Omit native_tools.")
    _check_system_prompt(request.system_prompt)
    return fields


APP_TOOLS_MULTI_SERVER = "app_tools_multi_server"
APP_TOOLS_SYSTEM_PROMPT = "app_tools_system_prompt"
MAX_SYSTEM_PROMPT_BYTES = 16 * 1024
# Parts of the app profile with live evidence of their own.
_APP_TOOLS_PARTS = {
    APP_TOOLS_MULTI_SERVER: 'Named app servers require permissions="app_tools".',
    APP_TOOLS_SYSTEM_PROMPT: 'A system prompt requires permissions="app_tools".',
}


def app_server_name(name):
    """Match the server names used by the app tools wire contract."""
    return (type(name) is str and 1 <= len(name) <= 32
            and name not in _tables.APP_SERVER_RESERVED_NAMES
            and re.fullmatch(r"[a-z0-9]+(?:[-_][a-z0-9]+)*", name) is not None)


def _app_tools_server_config(config):
    from ._models import AppToolsConfig, AppToolsServers, RunSettingError

    if not isinstance(config, AppToolsServers):
        return _one_app_server(config)[0]
    bad = ("invalid_request", "Supply 1 to 8 distinct named app servers with native tools set only on the wrapper.")
    if not isinstance(config.servers, Mapping) or not 1 <= len(config.servers) <= 8:
        raise RunSettingError(*bad)
    servers, launch_bytes = [], 0
    for name, server in config.servers.items():
        if not app_server_name(name) or not isinstance(server, AppToolsConfig) or server.native_tools:
            raise RunSettingError(*bad)
        fields, size = _one_app_server(server)
        del fields["native_tools"]
        launch_bytes += size + len(name) * (1 + len(fields["allowed_tools"]))
        servers.append((name, fields))
    if launch_bytes > 8192:
        raise RunSettingError(*bad)
    return dict(servers=servers, native_tools=_app_native_tools(config.native_tools))


def _one_app_server(config):
    from ._models import AppToolsConfig, RunSettingError
    from ._wire import WireError, _path_text

    bad = ("invalid_request", "Supply a valid app_tools config with an absolute command and distinct app tool names.")
    if not isinstance(config, AppToolsConfig):
        raise RunSettingError(*bad)
    try:
        command = _path_text(config.command, "app tools command")
    except WireError:
        raise RunSettingError(*bad) from None
    args, allowed, native = config.args, config.allowed_tools, config.native_tools
    if (not Path(command).is_absolute() or type(args) is not tuple or len(args) > 64
            or any(type(arg) is not str or "\0" in arg or "${" in arg for arg in (command, *args))
            or type(allowed) is not tuple or not 1 <= len(allowed) <= 32
            or any(type(name) is not str or not re.fullmatch(r"[a-z][a-z0-9_]{0,63}", name) for name in allowed)
            or len(set(allowed)) != len(allowed)):
        raise RunSettingError(*bad)
    try:
        launch_bytes = sum(len(text.encode()) for text in (command, *args, *allowed))
    except UnicodeEncodeError:
        raise RunSettingError(*bad) from None
    if launch_bytes > 8192:
        raise RunSettingError(*bad)
    return dict(command=command, args=args, allowed_tools=allowed, native_tools=_app_native_tools(native)), launch_bytes


def _app_native_tools(native):
    from ._models import RunSettingError

    if (type(native) is not tuple
            or any(type(name) is not str or name not in _tables.APP_TOOLS_NATIVE for name in native)
            or len(set(native)) != len(native)):
        raise RunSettingError("unsupported_setting", "Claude app_tools native tools must be distinct names from Read, Grep and Glob.")
    return native


GUARD_REMEDY = "Use a fresh restricted prompt_only run without other opt-ins, or omit max_used_percent."
IMAGE_REFUSAL = "Image input has no live-qualified route for this request."


def snapshot_usage_guard(request):
    """Validate and freeze thresholds at run entry."""
    from ._models import RunSettingError

    if type(request.on_unavailable) is not str or request.on_unavailable not in ("refuse", "allow"):
        raise RunSettingError("invalid_request", "Choose refuse or allow for on_unavailable.")
    thresholds = request.max_used_percent
    if thresholds is None:
        return request
    error = RunSettingError("invalid_request", "Set each session or weekly usage threshold once, from 0 to 100.")
    if not isinstance(thresholds, Mapping):
        raise error
    copied = {}
    try:
        for index, key in enumerate(thresholds):
            if index >= 2 or type(key) is not str or key not in ("session", "weekly") or key in copied:
                raise ValueError()
            value = thresholds[key]
            if type(value) not in (int, float) or not 0 <= value <= 100 or not math.isfinite(value):
                raise ValueError()
            copied[key] = float(value)
    except Exception:
        raise error from None
    return replace(request, max_used_percent=MappingProxyType(copied) if copied else None)


def admission_preflight(request) -> None:
    """Check independent guard and image route selectors before provider work."""
    from ._models import MAX_PROMPT_BYTES, Prompt, RunSettingError

    images = request.prompt.images if isinstance(request.prompt, Prompt) else ()
    if images:
        prompt = request.prompt.content
        try:
            valid = isinstance(prompt, str) and prompt.strip() and "\0" not in prompt and len(prompt.encode()) <= MAX_PROMPT_BYTES
        except UnicodeError:
            valid = False
        if not valid:
            raise RunSettingError("invalid_request", "Supply nonempty UTF-8 prompt text within 1 MiB.")
    if request.max_used_percent and not images and (
        request.provider not in ("claude", "codex") or request.permissions != "prompt_only"
        or request.session != "ephemeral" or request.resume_session_id is not None
        or request.app_tools is not None or request.native_tools or request.max_turns is not None
        or request.output_schema is not None or request.reports is not None or request.answer_deltas
    ):
        raise RunSettingError("limit_unsupported", "The usage guard is unavailable for this run.", remedy=GUARD_REMEDY)


def preflight(request, *, eligible: Eligible = verified, os: str | None = None) -> None:
    """Refuse excluded S/T/D requests before allocating an operation or reading specs."""
    from ._models import RunSettingError
    from ._wire import WireError, _deadline, _provider, _working_directory

    admission_preflight(request)
    from ._models import Prompt
    if isinstance(request.prompt, Prompt) and request.prompt.images:
        # The core checks the complete envelope before refusing a route.
        return
    if app_tools_config(request) is not None:
        return

    features = tuple(name for name in FEATURES if (
        request.answer_deltas is True if name == "answer_deltas" else getattr(request, name) is not None
    ))
    tools = native_tool_selection(request.native_tools)
    if request.max_turns is not None:
        validate_max_turns(request.max_turns)
        if request.permissions == "user_cli" and (failed := _configured_inputs_failure(request)):
            raise RunSettingError(*failed)
        if failed := selection(request.permissions, request.session, request.resume_session_id, request.answer_deltas):
            raise RunSettingError(*failed)
        if type(request.workspace_trusted) is not bool:
            raise RunSettingError("invalid_request", "Invalid workspace_trusted. Expected a boolean.")
        native_artifact_dir(request.artifact_dir, tools)
        try:
            _deadline(request.deadline_seconds)
            if request.approval_timeout_seconds is not None:
                _deadline(request.approval_timeout_seconds)
        except WireError as error:
            raise RunSettingError(error.code, error.message) from None
        if request.approval_policy is not None and (
            type(request.approval_policy) is not str
            or request.approval_policy not in _tables.APPROVAL_POLICY["values"]
        ):
            raise RunSettingError("invalid_request", _tables.APPROVAL_POLICY["invalid"])
        mode = RunMode(request.provider, host_os() if os is None else os, request.permissions,
                       "resume" if request.resume_session_id is not None else request.session, features)
        if ((mode.provider, mode.os, mode.permissions, mode.retention)
                != ("claude", "darwin", "workspace_read", "ephemeral")
                or features or tools or request.artifact_dir is not None
                or request.workspace_trusted or request.answer_deltas is not False
                or request.approval_policy is not None or request.approval_timeout_seconds is not None
                or not eligible("max_turns", mode)):
            raise RunSettingError(
                "limit_unsupported", "Native turn limits (max_turns) are unverified for this run.",
                remedy=TURN_LIMIT_REMEDY,
            )
    if tools or request.artifact_dir is not None:
        try:
            _provider(request.provider)
            _working_directory(request.cwd)
            _deadline(request.deadline_seconds)
        except WireError as error:
            raise RunSettingError(error.code, error.message) from None
        if type(request.permissions) is not str or request.permissions not in _tables.RUN_LABELS["permissions"]:
            raise RunSettingError(*invalid_selector("permissions"))
        configured = request.permissions == "user_cli"
        resume = request.resume_session_id is not None
        if not (tools and (configured or resume)):
            native_artifact_dir(request.artifact_dir, tools)
        for tool in tools:
            failed = native_tool_failure(
                request.provider, tool, configured=configured, resume=resume,
                permissions=request.permissions, retention=request.session, composed=bool(features),
            )
            if failed:
                raise RunSettingError(*failed)
    if request.permissions == "user_cli":
        failed = configured_failure(request)
        if failed:
            raise RunSettingError(*failed)
        return
    if not features and request.answer_deltas is False and request.approval_policy is None and request.approval_timeout_seconds is None:
        return
    try:
        _provider(request.provider)
        _working_directory(request.cwd)
        _deadline(request.deadline_seconds)
    except WireError as error:
        raise RunSettingError(error.code, error.message) from None
    failed = selection(request.permissions, request.session, request.resume_session_id, request.answer_deltas)
    if failed:
        raise RunSettingError(*failed)
    if request.approval_policy is not None or request.approval_timeout_seconds is not None:
        from ._approval_policy import check
        if request.approval_timeout_seconds is not None:
            try:
                _deadline(request.approval_timeout_seconds)
            except WireError:
                raise RunSettingError("invalid_request", "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero.") from None
        failed = check(request.approval_policy, operation="run", provider=request.provider,
                       mode="ask", retention="resume" if request.resume_session_id else request.session)
        if failed:
            raise RunSettingError(*failed)
        if request.approval_policy is not None:
            raise RunSettingError("unsupported_setting", _tables.CONFIGURED_RUN["policy_route"])
        raise RunSettingError("unsupported_setting", "Run approval bounds require a configured manual route. Omit approval_timeout_seconds.")
    if failed is None:
        mode = RunMode(request.provider, host_os() if os is None else os, request.permissions,
                       "resume" if request.resume_session_id is not None else request.session, features)
        failed = refusal(mode, eligible)
    if failed:
        raise RunSettingError(*failed)


def freeze_facts(raw: dict) -> tuple:
    """Decode only known inventory facts into immutable key/value tuples."""
    if "feature_checks" not in raw:
        return ()
    checks = raw["feature_checks"]
    if type(checks) is not dict:
        raise ValueError()
    result = []
    if "auth" in checks:
        routes = checks["auth"]
        if (type(routes) is not dict or not routes.keys() <= _tables.AUTH_FEATURES
                or any(value is not None and type(value) is not str for value in routes.values())):
            raise ValueError()
        result.append(("auth", tuple(routes.items())))
    for operation in ("run", "interactive"):
        if operation not in checks:
            continue
        facts = checks[operation]
        if type(facts) is not dict:
            raise ValueError()
        required = ("source", "version", "compatible", "problem", "evidence", "deferred")
        if any(key not in facts for key in required):
            raise ValueError()
        if facts["source"] not in ("base", "fallback") or type(facts["compatible"]) is not bool:
            raise ValueError()
        for key in ("version", "problem", "minimum_version"):
            if facts.get(key) is not None and type(facts[key]) is not str:
                raise ValueError()
        for key in ("evidence", "deferred"):
            if type(facts[key]) is not list:
                raise ValueError()
        if any(type(x) is not str for x in facts["deferred"]):
            raise ValueError()
        parsed = {key: facts[key] for key in required if key not in ("evidence", "deferred")}
        parsed["deferred"] = tuple(facts["deferred"])
        if operation == "run":
            if facts["source"] != "base" or facts["version"] != raw["version"] or facts["compatible"] != raw["compatible"]:
                raise ValueError()
            rows = facts["evidence"]
            if any(type(row) is not list or len(row) != 3 or any(type(x) is not str for x in row) for row in rows):
                raise ValueError()
            caps = facts.get("capabilities")
            if type(caps) is not dict or type(facts.get("session")) is not bool:
                raise ValueError()
            if any(value is not None and type(value) is not str for key, value in caps.items() if key in (*FEATURES, "persistent", "resume")):
                raise ValueError()
            parsed.update(evidence=tuple(map(tuple, rows)), session=facts["session"],
                          capabilities=tuple((key, value) for key, value in caps.items() if key in (*FEATURES, "persistent", "resume")))
        else:
            if any(key not in facts for key in ("minimum_version", "ephemeral_error")):
                raise ValueError()
            if type(facts["minimum_version"]) is not str or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", facts["minimum_version"]):
                raise ValueError()
            if any(type(x) is not str for x in facts["evidence"]):
                raise ValueError()
            if facts["source"] == "base" and facts["version"] != raw["version"]:
                raise ValueError()
            error = facts.get("ephemeral_error")
            if error is not None and (type(error) is not dict or error.get("code") != "unsupported_setting" or type(error.get("message")) is not str):
                raise ValueError()
            parsed.update(evidence=tuple(facts["evidence"]), minimum_version=facts.get("minimum_version"),
                          ephemeral_error=None if error is None else (error["code"], error["message"]))
        for feature in ("app_tools", *_APP_TOOLS_PARTS):
            app = facts.get(feature)
            if app is None:
                continue
            if (type(app) is not dict or set(app) != {"problem", "minimum_version"}
                    or app["problem"] is not None and type(app["problem"]) is not str
                    or app["minimum_version"] is not None and (
                        type(app["minimum_version"]) is not str
                        or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", app["minimum_version"])
                    ) or app["minimum_version"] is None and app["problem"] is None):
                raise ValueError()
            parsed[feature] = (app["problem"], app["minimum_version"])
        routes = facts.get("route_checks", {})
        if type(routes) is not dict or any(type(key) is not str or (value is not None and type(value) is not str) for key, value in routes.items()):
            raise ValueError()
        parsed["route_checks"] = tuple(routes.items())
        error = facts.get("probe_error")
        if error is not None:
            if type(error) is not dict or error.get("code") not in _tables.ERROR_CODES or type(error.get("message")) is not str:
                raise ValueError()
            parsed["probe_error"] = (error["code"], error["message"])
        result.append((operation, tuple(parsed.items())))
    return tuple(result)


AUTH_DETECTION_REASONS = {
    "cli_missing": "Install the requested official provider CLI.",
    "cli_too_old": "Upgrade the CLI or select a compatible executable.",
    "auth_check_failed": "Verify the CLI installation and its authentication status.",
    "unsupported_setting": "Select an installation that supports the requested auth operation.",
}


def operation_status(info, operation, permissions, session, resume, selected, approval_mode, native_tools=()):
    """Project one inventory's facts, without probing or authorizing a launch."""
    from ._models import FeatureStatus

    if operation == "auth":
        facts = dict(dict(getattr(info, "_feature_checks", ())).get("auth", ()))
        detection = getattr(info, "_auth_detection", None)
        reason, minimum = detection or (None, "2.1.351" if info.provider == "claude" else "0.178.0")
        if not facts:
            facts = dict.fromkeys(_tables.AUTH_FEATURES, "Request an auth inventory for this candidate.")
        dependent = {"auth_status", "sign_out", "device_sign_in" if info.provider == "codex" else "terminal_sign_in"}
        statuses = []
        for name, problem in sorted(facts.items()):
            # A route can independently refuse the caller, even with a failed CLI probe.
            route_reason = reason if name in dependent and problem in (None, facts.get("auth_status")) else None
            if route_reason and problem is None and info.error is not None:
                problem = info.error.message
            statuses.append(FeatureStatus(
                name, problem is None, (route_reason or "unsupported_setting") if problem else None,
                problem, minimum_version=minimum, reason=route_reason,
                remedy=AUTH_DETECTION_REASONS.get(route_reason),
            ))
        gui = getattr(info, "_gui_auth", None)
        if gui is None:
            from ._auth import _TERMINAL_REMEDY

            reason = "core_unavailable" if info.provider == "claude" else "unsupported_provider"
            gui = FeatureStatus("gui_sign_in", False, "unsupported_setting",
                                "GUI sign-in is unavailable.", reason=reason,
                                remedy=_TERMINAL_REMEDY if info.provider == "claude" else None)
        return (*statuses, gui)
    registry = _tables.DISCOVERY_FEATURES
    if operation not in ("run", "interactive"):
        raise ValueError("operation must be run or interactive.")
    session = ("persistent" if operation == "interactive" else "ephemeral") if session is None else session
    if type(resume) is not bool or session not in ("ephemeral", "persistent") or (resume and session != "persistent"):
        raise ValueError("Invalid session or resume selector.")
    if permissions not in ("prompt_only", "workspace_read", "user_cli", "app_tools"):
        raise ValueError("Invalid permissions selector.")
    if approval_mode not in _tables.APPROVAL_MODES:
        raise ValueError("Invalid approval_mode selector.")
    if type(selected) is not tuple or any(type(x) is not str or x not in registry for x in selected):
        raise ValueError("selected must be a tuple of registered feature names.")
    # The legacy default argument is translated to chat's own default only here.
    if operation == "interactive" and permissions == "prompt_only":
        permissions = "user_cli"
    facts = dict(dict(getattr(info, "_feature_checks", ())).get(operation, ()))
    hello = getattr(info, "_hello_features", ())
    label = _label("provider", info.provider)
    admission_names = ("usage_headroom", "image_input")
    retention = "resume" if resume else session

    def turn_usage_verified(profile, keep, mode):
        return f"turn_usage/{profile}/{keep}/{mode}" in facts.get("evidence", ())

    if permissions == "app_tools":
        interactive = operation == "interactive"
        base_bit = "interactive_app_tools" if interactive else "app_tools"
        required = ("interactive", "interactive_ephemeral", base_bit) if interactive else (base_bit,)
        route = "session" if interactive else "run"
        # Applications unpack the profile's single entry, so a part appears on request.
        parts = (*_APP_TOOLS_PARTS, "turn_usage") if interactive else tuple(_APP_TOOLS_PARTS)
        foreign = set(selected) - set(parts)

        def app_status(name):
            bit = base_bit if name == "app_tools" else name
            source = "app_tools" if name == "turn_usage" else name
            problem, minimum = facts.get(source, (None, None))
            reason = "unqualified_platform"
            if name == "turn_usage" and problem is None and not turn_usage_verified(permissions, retention, approval_mode):
                problem, minimum = "Turn usage has no live evidence for this route.", None
            if info.provider != "claude":
                problem, reason = f"The app_tools profile requires a Claude {route}.", "unsupported_route"
            elif retention != "ephemeral" or foreign or native_tools or approval_mode != "ask":
                problem, reason = f"Choose a fresh ephemeral Claude app_tools {route} with its own tool allowlists.", "unsupported_combination"
            elif not all(item in hello for item in (*required, bit)):
                problem, reason = f"Upgrade the SDK and bundled core together for {bit} support.", "worker"
            elif source not in facts:
                problem, reason = f'Request a provider inventory with operation="{operation}".', "missing_inventory"
            elif minimum is not None:
                reason = "candidate"
            return FeatureStatus(
                name, problem is None, "unsupported_setting" if problem else None, problem,
                minimum_version=minimum, reason=reason if problem else None,
                deferred_checks=("account", "mcp_status", "system_init") if not problem else (),
                live_verified=minimum is not None,
                eligible_native_tools=_tables.APP_TOOLS_NATIVE if minimum and not interactive else (),
            )

        return tuple(app_status(name) for name in ("app_tools", *(part for part in parts if part in selected)))

    def templated(name):
        """Template images for Codex image generation."""
        return (operation == "run" and info.provider == "codex" and tools == ("image_generation",)
                and name in ("image_input", "image_generation") and (name == "image_input" or "image_input" in selected))

    def templated_status(name):
        """Both parts have to be open. A live receipt of the combination adds its floor."""
        generation = native_status("image_generation", tuple(x for x in selected if x != "image_input"), tools)
        images = admission_status("image_input", generating=True)
        for part in (generation, images):
            if not part.available:
                return replace(part, name=name)
        floor = next((row[6] for row in _tables.ADMISSION_ROUTES
                      if row[:3] == ("image_generation_with_images", info.provider, host_os())), None)
        minimum = max(filter(None, (floor, _version_numbers(generation.minimum_version),
                                    _version_numbers(images.minimum_version))), default=None)
        text = ".".join(map(str, minimum)) if minimum else None
        if floor and _version_numbers(facts.get("version")) < floor:
            return replace(
                images, name=name, available=False, code="unsupported_input", live_verified=False,
                minimum_version=text, message=f"Template images require {label} CLI {text} or newer.",
            )
        live = floor is not None and generation.live_verified and images.live_verified
        return replace(
            generation, name=name, live_verified=bool(live), minimum_version=text,
            message=None if live else "Requestable. Templates with image generation have no live test.",
            deferred_checks=tuple(dict.fromkeys((*generation.deferred_checks, *images.deferred_checks))),
        )

    def admission_status(name, generating=False):
        combination = set(selected) | {name}
        combined = set(admission_names) <= combination
        code = "unsupported_input" if name == "image_input" else "limit_unsupported"
        pending = FeatureStatus(name, False, code, IMAGE_REFUSAL if name == "image_input" else
                                "The usage guard is unavailable for this run.", live_verified=False)
        if (operation != "run" or permissions != "prompt_only" or retention != "ephemeral"
                or native_tools and not generating or combination.difference(("text", *admission_names))):
            return pending
        if combined and host_os() == "win32":
            return replace(pending, message="Windows trigger delivery has no verified quota deadline bound.")
        if name not in hello:
            return replace(pending, message=f"Upgrade the SDK and bundled core together for {name}.")
        evidence_names = ("usage_headroom_with_images", *admission_names) if combined else (name,)
        minimums = [
            minimum for feature, provider, os, profile, keep, _, minimum in _tables.ADMISSION_ROUTES
            if feature in evidence_names and (provider, os, profile, keep) == (info.provider, host_os(), permissions, retention)
            and minimum is not None
        ]
        route_key = f"prompt_only/ephemeral/{name}"
        route_checks = dict(facts.get("route_checks", ()))
        if not facts or route_key not in route_checks:
            return replace(pending, message='Request provider inventory with operation="run".')
        if route_checks[route_key] is not None:
            return replace(pending, message=route_checks[route_key])
        version = _version_numbers(facts.get("version"))
        # One verified window opens the guard. The core treats the other as unavailable.
        guard_only = name == "usage_headroom" and not combined
        complete = bool(minimums) if guard_only else len(minimums) == (4 if combined else 1)
        verified = bool(complete and version and version >= max(minimums))
        minimum = ".".join(map(str, max(minimums))) if minimums else None
        if name == "usage_headroom" and not verified:
            return replace(
                pending, minimum_version=minimum,
                message=f"The usage guard requires {label} CLI {minimum} or newer." if minimum else
                "The usage guard has no live verification for this provider and system.",
            )
        if (name == "image_input" or combined) and not verified:
            if combined or minimum is None:
                return pending
            return replace(pending, minimum_version=minimum,
                           message=f"Image input requires {label} CLI {minimum} or newer.")
        deferred = (
            (*(("account",) if info.provider == "codex" else ()), "model", "image_validation", "held_acceptance", "cleanup") if name == "image_input"
            else ("account", "clock", "quota_probe", "thresholds")
        )
        windows = [row[5] for row in _tables.ADMISSION_ROUTES
                   if row[:3] == (name, info.provider, host_os()) and row[6] is not None]
        partial = guard_only and len(windows) < 2
        return FeatureStatus(
            name, True, message=f"Only the {windows[0]} window is live-verified." if partial else None,
            minimum_version=minimum, deferred_checks=deferred, live_verified=True,
        )

    usage_combination = "Run usage evidence covers default options for the selected profile and retention."

    def evaluate(names):
        profile = "user_cli" if permissions == "user_cli" or "user_cli" in names else "workspace_read" if "workspace_read" in names else permissions
        keep = "resume" if "resume" in names else "persistent" if "persistent" in names else retention
        opts = tuple(x for x in FEATURES if x in names)
        usage = tuple(x for x in _tables.RUN_USAGE_FEATURES if x in names)
        limit = "max_turns" in names
        if limit:
            if (operation != "run" or info.provider != "claude" or host_os() != "darwin"
                    or profile != "workspace_read" or keep != "ephemeral" or opts or tools
                    or "native_tools" in names or any(x in names for x in ("auto_approve", "auto_deny"))
                    or not verified("max_turns", RunMode(info.provider, host_os(), profile, keep, opts))
                    or ("max_turns", profile, keep) not in facts.get("evidence", ())):
                return "limit_unsupported", TURN_LIMIT_REMEDY
            if "max_turns" not in hello:
                return "limit_unsupported", TURN_LIMIT_UPGRADE
        if "codex_model_aliases" in names and (
            operation != "run" or info.provider != "codex" or profile != "user_cli" or keep != "ephemeral"
            or "codex_model_aliases" not in hello or "codex_model_aliases" not in info.features
        ):
            return "model_catalog_unavailable", "Codex family selectors require a compatible configured ephemeral run."
        if operation == "run":
            if usage and (opts or limit or tools or "native_tools" in names or approval_mode != "ask"
                          or any(x in names for x in ("auto_approve", "auto_deny"))):
                return "unsupported_setting", usage_combination
            for policy in (x for x in names if x in ("auto_approve", "auto_deny")):
                from ._approval_policy import check
                failed = selection(profile, "persistent" if keep == "resume" else keep, None)
                if failed is None:
                    failed = check(policy, operation="run", provider=info.provider, mode="ask", retention=keep)
                if failed:
                    return failed
                if profile != "user_cli":
                    return "unsupported_setting", _tables.CONFIGURED_RUN["policy_route"]
            mode = RunMode(info.provider, host_os(), profile, keep, opts)
            if opts and (failed := refusal(mode)):
                return failed
            if profile == "user_cli":
                if keep != "ephemeral" or any(x in names for x in ("workspace_read", "interactive", "ask", "accept_edits", "plan", "auto_review", "full_access", "interrupt", "set_mode", "set_title", "usage")):
                    return "unsupported_setting", _tables.CONFIGURED_RUN["shape"]
                if ("run_user_cli", info.provider, host_os(), "user_cli", "ephemeral") not in _tables.RUN_EVIDENCE:
                    return "unsupported_setting", CONFIGURED_UNAVAILABLE
            if profile == "workspace_read" and host_os() != "darwin":
                return "unsupported_setting", 'workspace_read requires a verified macOS worker. Use permissions="prompt_only".'
            if profile != "user_cli" and any(x in names for x in ("approval_forwarding", "auto_approve", "auto_deny", "interactive", "ask", "accept_edits", "plan", "auto_review", "full_access", "interrupt", "set_mode", "set_title", "usage")):
                return "unsupported_setting", "This feature is unavailable for run. Use operation=\"interactive\" for chat features."
        else:
            if profile != "user_cli":
                return "unsupported_setting", 'Interactive sessions require permissions="user_cli" and workspace_trusted=True.'
            if keep == "ephemeral" and any(name in _tables.PERSISTENT_SESSION_COMMANDS for name in names):
                return "unsupported_setting", 'This control requires session="persistent". Use session="persistent" to change the mode or title.'
            if opts or usage or "workspace_read" in names:
                return "unsupported_setting", "Run-only features are unavailable for interactive sessions. Use operation=\"run\"."
            if any(x in names for x in ("auto_approve", "auto_deny")):
                from ._approval_policy import check
                for policy in (x for x in names if x in ("auto_approve", "auto_deny")):
                    failed = check(policy, operation=operation, provider=info.provider, mode=approval_mode, retention=keep)
                    if failed:
                        return failed
                if "approval_policy" not in hello:
                    return "core_error", "The core does not support approval_policy. Upgrade the SDK and bundled core together."
        if "turn_usage" in names:
            if "turn_usage" not in hello:
                return "core_error", "Upgrade the SDK and bundled core together for turn usage."
            if (operation != "interactive" or tools or set(names) & {"auto_approve", "auto_deny"}
                    or not turn_usage_verified(profile, keep, approval_mode)):
                return "unsupported_setting", "Turn usage has no live evidence for this route."
        if operation == "run" and any(x in names for x in ("auto_approve", "auto_deny")) and "approval_policy" not in hello:
            return "core_error", "The core does not support approval_policy. Upgrade the SDK and bundled core together."
        bits = [*(opts if operation == "run" else ("interactive",))]
        if usage:
            bits.append("run_usage")
        if operation == "run" and profile == "user_cli":
            bits.append("run_user_cli")
        if keep != "ephemeral":
            bits.append("session" if operation == "run" else "interactive")
        if operation == "interactive" and keep == "ephemeral":
            bits.append("interactive_ephemeral")
        modes = tuple(x for x in ("auto_review", "full_access") if x in names or approval_mode == x)
        if modes and operation == "interactive":
            bits.append("interactive_permission_modes")
        for bit in bits:
            if bit not in hello:
                return "core_error", f"{label} {names[-1]} needs a worker advertising {bit}. Upgrade the SDK and bundled core together."
        if not facts:
            if getattr(info, "_requested_operation", None) == operation:
                return "core_error", f"{label} {operation} needs a worker advertising feature_checks. Upgrade the SDK and bundled core together."
            return "unsupported_setting", f'{label} {operation} surface was not probed. Call list_providers(operation="{operation}") and query the returned inventory.' 
        if facts.get("probe_error"):
            return facts["probe_error"]
        if operation == "run":
            if profile == "user_cli" and ("run_user_cli", "user_cli", "ephemeral") not in facts["evidence"]:
                return "unsupported_setting", CONFIGURED_UNAVAILABLE
            missing = tuple(opt for opt in (*opts, *usage) if (opt, profile, keep) not in facts["evidence"])
            if missing:
                features = " and ".join(missing)
                return "unsupported_setting", f"Use a worker with verified {features} for {label} {profile} and {keep}."
            if keep != "ephemeral" and not facts["session"]:
                return "unsupported_setting", "Use a worker with verified session support."
        elif "interactive" not in facts["evidence"] or any(f"interactive_{mode}" not in facts["evidence"] for mode in modes):
            return "unsupported_setting", "Use a worker with verified interactive mode support."
        if info.executable is None:
            return "cli_missing", f"Install {label} CLI or select it with Client(executables=...)."
        if operation == "interactive" and not facts["compatible"]:
            return "unsupported_setting", facts["problem"] or f"Select a compatible {label} CLI with Client(executables=...)."
        routes = dict(facts.get("route_checks", ()))
        key = f"{profile}/{keep}"
        if key not in routes:
            return "core_error", f"{label} {names[-1]} needs a worker advertising feature_checks. Upgrade the SDK and bundled core together."
        if routes[key] is not None:
            return "unsupported_setting", routes[key]
        if operation == "run":
            for opt in (*opts, *(("max_turns",) if limit else ())):
                opt_key = f"{key}/{opt}"
                if opt_key not in routes:
                    return "core_error", f"{label} {names[-1]} needs a worker advertising feature_checks. Upgrade the SDK and bundled core together."
                if routes[opt_key] is not None:
                    return "limit_unsupported" if opt == "max_turns" else "unsupported_setting", routes[opt_key]
        elif keep == "ephemeral" and facts.get("ephemeral_error"):
            return facts["ephemeral_error"]
        return None

    tools = native_tool_selection(native_tools)

    def native_status(name, names, selection):
        if "max_turns" in names:
            return FeatureStatus(
                name, False, "limit_unsupported", "Native tools have no verified max_turns route.",
                remedy=TURN_LIMIT_REMEDY, live_verified=False,
            )
        if any(feature in _tables.RUN_USAGE_FEATURES for feature in names):
            return FeatureStatus(name, False, "unsupported_setting", usage_combination, live_verified=False)
        profile = "user_cli" if "user_cli" in names or operation == "interactive" else (
            "workspace_read" if "workspace_read" in names else permissions
        )
        keep = "resume" if "resume" in names else "persistent" if "persistent" in names else retention
        for tool in selection:
            failed = native_tool_failure(
                info.provider, tool, configured=profile == "user_cli", resume=keep == "resume",
                permissions=profile, retention=keep, composed=bool(set(names) & set(FEATURES)),
            )
            if failed:
                code, message, reason, _, remedy = failed
                return FeatureStatus(name, False, code, message, reason=reason, remedy=remedy, live_verified=False)
        if "native_tools" not in hello or "image_generation" in selection and "image_generation" not in hello:
            message = _NATIVE_MESSAGES["worker"]
            return FeatureStatus(name, False, "core_error", message, reason="worker", remedy=message, live_verified=False)
        if failed := evaluate(names or ("text",)):
            return FeatureStatus(name, False, *failed, live_verified=False)
        routes = dict(facts["route_checks"])
        for tool in selection:
            key = f"{profile}/{keep}/{tool}"
            if key not in routes:
                return FeatureStatus(name, False, "core_error", "The worker did not report this native tool route.", live_verified=False)
            if routes[key] is not None:
                return FeatureStatus(name, False, "unsupported_setting", routes[key], live_verified=False)
        rows = [native_tool_route(tool, info.provider, profile, keep) for tool in selection]
        minimum = max((floor for floor, _ in rows if floor), default=None)
        version = _version_numbers(facts.get("version"))
        text = ".".join(map(str, minimum)) if minimum else None
        if minimum and (version is None or version < minimum):
            return FeatureStatus(
                name, False, "unsupported_setting",
                f"This native tool requires {_label('provider', info.provider)} CLI {text} or newer.",
                minimum_version=text, reason="capability_missing",
                remedy=_NATIVE_MESSAGES["remedy"], live_verified=False,
            )
        live = all(verified for _, verified in rows)
        image = ("account", "effective_settings", "model_catalog", "image_quota") if "image_generation" in selection else ()
        return FeatureStatus(
            name, True, message=None if live else "Requestable. Live verification is pending.",
            minimum_version=text,
            deferred_checks=tuple(dict.fromkeys(
                (*facts["deferred"], "effective_tools", "permissions", "mcp", *image))),
            live_verified=live,
        )

    def model_status(name):
        reason = None
        message = None
        if name not in hello:
            reason, message = "worker", "Upgrade the SDK and bundled core together."
        elif name == "model_catalog":
            if info.models is None:
                reason = "model_catalog_unavailable" if info.model_catalog_error else "missing_inventory"
                message = (info.model_catalog_error.message if info.model_catalog_error else
                           "Request run inventory with include_models=True.")
        elif info.provider != "codex" or permissions != "user_cli" or retention != "ephemeral":
            reason, message = "unsupported_route", "Codex family selectors require a configured ephemeral run."
        elif name not in info.features:
            problem = dict(facts.get("route_checks", ())).get("user_cli/ephemeral")
            if problem is None:
                reason, message = "missing_inventory", "Request run inventory for a compatible configured Codex CLI."
            else:
                reason, message = "unsupported_route", problem
        return FeatureStatus(
            name, reason is None, "model_catalog_unavailable" if reason else None, message,
            reason=reason, deferred_checks=("model_catalog",) if name == "codex_model_aliases" and reason is None else (),
            live_verified=False,
        )

    checks = []
    for name in registry:
        if name in _APP_TOOLS_PARTS:
            if name in selected:
                checks.append(FeatureStatus(
                    name, False, "unsupported_setting",
                    _APP_TOOLS_PARTS[name],
                    reason="unsupported_route", live_verified=False,
                ))
            continue
        if name == "turn_usage" and operation != "interactive":
            continue
        if name in ("model_catalog", "codex_model_aliases"):
            if operation == "run":
                checks.append(model_status(name))
            continue
        if name in admission_names:
            if operation == "run":
                checks.append(templated_status(name) if templated(name) else admission_status(name))
            continue
        if set(selected) & set(admission_names) and name not in ("text", "timeout"):
            checks.append(FeatureStatus(name, False, "unsupported_setting",
                                        "This combination has no verified admission route.", live_verified=False))
            continue
        if tools and not set((*selected, name)).intersection((*_tables.RUN_USAGE_FEATURES, "max_turns", "turn_usage")):
            checks.append(native_status(name, (*selected, name), tools))
            continue
        failed = evaluate((*selected, name))
        deferred = () if failed else tuple(facts["deferred"])
        message = failed[1] if failed else None
        if not failed and operation == "run" and info.provider == "codex" and "reports" in (*selected, name):
            deferred += ("developer_instructions",)
            message = "Codex task reports (reports) are requestable. Codex checks developer_instructions at launch."
        checks.append(FeatureStatus(name, failed is None, failed[0] if failed else None, message,
                                    facts.get("minimum_version") if operation == "interactive" and retention == "ephemeral" else None,
                                    deferred, remedy=TURN_LIMIT_REMEDY if failed and failed[0] == "limit_unsupported" else None,
                                    live_verified=failed is None if name == "turn_usage" else None))
    if operation == "run" or tools:
        for name in _NATIVE_RULES["tools"]:
            if templated(name):
                checks.append(templated_status(name))
            elif set(selected) & set(admission_names):
                checks.append(FeatureStatus(name, False, "unsupported_setting",
                                            "This combination has no verified admission route.", live_verified=False))
            else:
                checks.append(native_status(name, selected, tuple(dict.fromkeys((*tools, name)))))

    return tuple(checks)


CONFIGURED_UNAVAILABLE = _tables.CONFIGURED_RUN["unavailable"]


def _configured_inputs_failure(request):
    from ._wire import WireError, _deadline, _provider, _working_directory
    try:
        _provider(request.provider)
        _working_directory(request.cwd)
        _deadline(request.deadline_seconds)
    except WireError as error:
        return error.code, error.message
    if request.workspace_trusted is not True:
        return "invalid_request", _tables.CONFIGURED_RUN["consent"]
    if request.approval_timeout_seconds is not None:
        try:
            _deadline(request.approval_timeout_seconds)
            if request.approval_timeout_seconds > 315360000:
                raise ValueError()
        except (WireError, ValueError):
            return "invalid_request", _tables.CONFIGURED_RUN["timeout"]
    return None


def configured_failure(request):
    """The configured manual route is distinct from clean feature evidence."""
    if failed := _configured_inputs_failure(request):
        return failed
    if request.approval_policy is not None:
        from ._approval_policy import check
        failed = check(request.approval_policy, operation="run", provider=request.provider, mode="ask", retention=request.session)
        if failed:
            return failed
    failed = selection(request.permissions, request.session, request.resume_session_id, request.answer_deltas)
    if failed:
        return failed
    features = tuple(name for name in FEATURES if (request.answer_deltas is True if name == "answer_deltas" else getattr(request, name) is not None))
    failed = refusal(RunMode(request.provider, host_os(), "user_cli", "resume" if request.resume_session_id else request.session, features))
    if failed:
        return failed
    if request.session != "ephemeral" or request.resume_session_id is not None:
        return "unsupported_setting", _tables.CONFIGURED_RUN["shape"]
    if ("run_user_cli", request.provider, host_os(), "user_cli", "ephemeral") not in _tables.RUN_EVIDENCE:
        return "unsupported_setting", CONFIGURED_UNAVAILABLE
    return None
