"""`ProviderInfo.feature_status`: the default answers an inventory came with,
and the core that answers every other question.

The core holds every rule of the answers. Here are only the checks of the
argument types, the question's frame and what to show where no core answers.
"""

import sys
import uuid
from pathlib import Path
from typing import Any

from . import _core
from . import _protocol_tables as tables
from ._core_check import StatusFrames
from ._models import FeatureStatus, ProviderInfo, RunError
from ._run_check import ask_core, raise_refusal
from ._wire import Hello, _encode

_STALE = "The core or the system differs from the one of this inventory. Call list_providers() again."
_PERMISSIONS = ("prompt_only", "workspace_read", "user_cli", "app_tools")
# The app profile has one row, named after it: apps unpack it. B2 should generate this name.
_APP_TOOLS = "app_tools"
# The most tool names a question carries; more is refused all the same.
_MOST_TOOLS = 1024
# Stands for a selector that is no text: no domain holds it.
_NO_TEXT = object()
# The types whose truth runs none of the application's code.
_PLAIN = (type(None), bool, int, float, str, bytes, dict, set, frozenset)


def feature_status(info: ProviderInfo, *, permissions: str, session: str | None, resume: bool,
                   selected: tuple[str, ...], operation: str | None, approval_mode: str,
                   native_tools: object) -> tuple[FeatureStatus, ...]:
    """The status of one question about `info`; see `ProviderInfo.feature_status`."""
    named = not (_is_names(native_tools) and not native_tools)
    operation = _selector(operation)
    if operation == "auth":
        query: dict[str, Any] = {"operation": "auth"}
        key = ("auth", None, None, None, None)
    elif operation is None:
        if named:
            raise ValueError('native_tools requires operation="run" or operation="interactive".')
        _check_legacy(permissions, session, resume, selected)
        query = {"operation": None, "permissions": permissions, "session": session, "resume": resume,
                 "selected": list(selected)}
        key = (None, permissions, session, resume, None) if not selected else None
    else:
        permissions, session, approval_mode = map(_selector, (permissions, session, approval_mode))
        _check_operation(operation, permissions, session, resume, selected, approval_mode)
        query = {"operation": operation, "permissions": permissions, "session": session, "resume": resume,
                 "selected": list(selected), "approval_mode": approval_mode,
                 "native_tools": _written(native_tools)}
        key = (operation, permissions, session, resume, approval_mode) if not selected and not named else None
    inventory = info._inventory
    if inventory is not None and key in inventory.answers:
        return inventory.answers[key]
    return _fresh(info, query)


def _selector(value: object) -> object:
    """A selector of a run or chat question as it is compared: text as an exact
    str, None as it is. Runs no code of the value or of its class."""
    if value is None:
        return None
    return str.__str__(value) if issubclass(type(value), str) else _NO_TEXT


def _is_names(value: object) -> bool:
    """Whether `value` lists names. By identity, so no metaclass is asked."""
    kind = type(value)
    return kind is tuple or kind is list


def _check_legacy(permissions: object, session: object, resume: object, selected: object) -> None:
    """Refuse an argument no question without an operation can carry."""
    if type(resume) is not bool:
        raise ValueError("resume must be a boolean.")
    session = "ephemeral" if session is None else session
    for parameter, value, domain in (("permissions", permissions, tables.RUN_LABELS["permissions"]),
                                     ("session", session, ("ephemeral", "persistent"))):
        if type(value) is not str or value not in domain:
            raise ValueError(tables.RUN_VALIDATION_MESSAGES["selector"].format(
                parameter=parameter, domain=tables.RUN_SELECTOR_DOMAINS[parameter]))
    if resume and session != "persistent":
        raise ValueError(tables.RUN_VALIDATION_MESSAGES["retention_pair"])
    names = tuple(feature["name"] for feature in tables.RUN_FEATURES)
    if type(selected) is not tuple or any(type(name) is not str or name not in names for name in selected):
        raise ValueError("selected must be a tuple of registered run feature names.")


def _check_operation(operation: object, permissions: object, session: object, resume: object,
                     selected: object, approval_mode: object) -> None:
    """Refuse an argument no question about a run or a chat can carry."""
    if operation not in ("run", "interactive"):
        raise ValueError("operation must be run or interactive.")
    # A chat's session is persistent unless it says otherwise.
    persistent = session == "persistent" or session is None and operation == "interactive"
    if (type(resume) is not bool or session not in (None, "ephemeral", "persistent")
            or resume and not persistent):
        raise ValueError("Invalid session or resume selector.")
    if permissions not in _PERMISSIONS:
        raise ValueError("Invalid permissions selector.")
    if approval_mode not in tables.APPROVAL_MODES:
        raise ValueError("Invalid approval_mode selector.")
    if type(selected) is not tuple or any(
            type(name) is not str or name not in tables.DISCOVERY_FEATURES for name in selected):
        raise ValueError("selected must be a tuple of registered feature names.")


def _written(native_tools: object) -> object:
    """Native tools as the question carries them. The core refuses every value
    that is no list of registered names, so only such a name keeps its text,
    and another value only says whether it names anything."""
    if not _is_names(native_tools):
        if not any(type(native_tools) is kind for kind in _PLAIN):
            return True
        return None if native_tools is None else bool(native_tools)
    return [name if type(name) is str and name in tables.NATIVE_TOOL_NAMES else None
            for name in native_tools[:_MOST_TOOLS]]


def _fresh(info: ProviderInfo, query: dict) -> tuple[FeatureStatus, ...]:
    """Ask the core of the inventory, or the configured one for a value no
    inventory made. Raises what the core refuses as a wrong setting."""
    inventory = info._inventory
    if inventory is not None and inventory.failure is not None:
        return _closed(query, inventory.failure)
    origin = None if inventory is None else inventory.origin
    if origin is not None and origin.system != sys.platform:
        return _closed(query, RunError("core_error", _STALE))
    try:
        core = _core.configured_core() if origin is None else Path(origin.path)
    except ValueError as error:
        return _closed(query, RunError("core_error", str(error)))
    request_id = uuid.uuid4().hex

    def question(hello: Hello):
        features = tuple(hello.features)
        if origin is not None and (hello.core_version, features) != (origin.core_version, origin.features):
            return RunError("core_error", _STALE)
        frame = {
            "type": "feature_status", "id": request_id, "query": query,
            "facts": {"provider": info.provider} if inventory is None else inventory.facts,
            # A value built by hand has no inventory, so no core advertised anything for it.
            "core_features": list(features) if inventory is not None else [],
            "requested_operation": None if inventory is None else inventory.requested,
        }
        return _encode(frame), StatusFrames(request_id)

    answer = ask_core(core, question, _core.WATCHDOG_SECONDS)
    if isinstance(answer, RunError):
        return _closed(query, answer)
    raise_refusal(answer)
    return answer.features


def _names(query: dict) -> tuple[str, ...]:
    """The row names of a successful answer to the question, and every selected one."""
    operation = query["operation"]
    if operation == "auth":
        return (*sorted(tables.AUTH_FEATURES), "gui_sign_in")
    if operation is None:
        return tuple(feature["name"] for feature in tables.RUN_FEATURES)
    chat, selected, scopes = operation == "interactive", query["selected"], tables.DISCOVERY_SCOPES
    if query["permissions"] == _APP_TOOLS:
        # The profile's row, then what the question selects: the parts first.
        order = sorted((name for name in tables.DISCOVERY_FEATURES if name in selected),
                       key=lambda name: (scopes.get(name) != "selected", scopes.get(name) != "chat"))
        return (_APP_TOOLS, *order)
    everywhere = (None, "chat" if chat else "run")
    names = tuple(name for name in tables.DISCOVERY_FEATURES if scopes.get(name) in everywhere or name in selected)
    # The core lists the native tools for every run, and for a chat that names one.
    if not chat or query["native_tools"]:
        names += tuple(tables.NATIVE_TOOL_RULES["tools"])
    return names


def _closed(query: dict, error: RunError) -> tuple[FeatureStatus, ...]:
    """Every row the question would answer with, unavailable for `error`."""
    return tuple(FeatureStatus(name, False, error.code, error.message) for name in _names(query))
