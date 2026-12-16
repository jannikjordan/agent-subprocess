"""Static run-mode rules: which run features a selection excludes, and why.

One ordered table (`x-run-mode-rules` in protocol/schema/run.schema.json) is
generated into `_protocol_tables` and into the core, so the SDK and the core
refuse a request with the same code and words before any CLI starts.
Evaluation reads only the selection and packaged evidence: no probe, flag,
path or login.
"""

from collections.abc import Callable
from dataclasses import dataclass, replace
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
    return (feature, *(getattr(mode, key) for key in _ROUTE_KEYS)) in _tables.RUN_EVIDENCE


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
            named = tuple(feature for feature in requested if not eligible(feature, mode))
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
        return future
    remedy = _tables.RUN_REMEDY
    target = replace(mode, retention=remedy["retention"], features=(feature,))
    if _reasons(target, eligible):
        target = replace(target, permissions=remedy["fallback_permissions"])
    settings = [
        *(clause.format(permissions=target.permissions) for clause in remedy["settings"]),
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
        features=", ".join(_FEATURES[name]["label"] for name in features),
        subject=", ".join(_FEATURES[name]["subject"] for name in features),
        **{key: _label(key, getattr(mode, key)) for key in _ROUTE_KEYS},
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


def preflight(request, *, eligible: Eligible = verified, os: str | None = None) -> None:
    """Refuse excluded S/T/D requests before allocating an operation or reading specs."""
    from ._models import RunSettingError
    from ._wire import WireError, _deadline, _provider, _working_directory

    features = tuple(name for name in FEATURES if (
        request.answer_deltas is True if name == "answer_deltas" else getattr(request, name) is not None
    ))
    if not features and request.answer_deltas is False:
        return
    try:
        _provider(request.provider)
        _working_directory(request.cwd)
        _deadline(request.deadline_seconds)
    except WireError as error:
        raise RunSettingError(error.code, error.message) from None
    failed = selection(request.permissions, request.session, request.resume_session_id, request.answer_deltas)
    if failed is None:
        mode = RunMode(request.provider, host_os() if os is None else os, request.permissions,
                       "resume" if request.resume_session_id is not None else request.session, features)
        failed = refusal(mode, eligible)
    if failed:
        raise RunSettingError(*failed)
