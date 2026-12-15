"""Static run-mode rules: which run features a selection excludes, and why.

One ordered table (`x-run-mode-rules` in protocol/schema/run.schema.json) is
generated into `_protocol_tables` and into the core, so the SDK and the core
refuse a request with the same code and words before any CLI starts.
Evaluation reads only the selection and packaged evidence: no probe, flag,
path or login.
"""

from collections.abc import Callable
from dataclasses import dataclass, replace

from . import _protocol_tables as _tables

FEATURES = tuple(name for name, _ in _tables.RUN_FEATURES)
_FEATURE_LABELS = dict(_tables.RUN_FEATURES)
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
    target = replace(mode, retention="ephemeral", features=(feature,))
    if _reasons(target, eligible):
        target = replace(target, permissions=_tables.RUN_REMEDY["fallback_permissions"])
    settings = [
        f'permissions="{target.permissions}"', 'session="ephemeral"', "omit resume_session_id",
        *(f"{'keep' if name == feature else 'omit'} {name}" for name in FEATURES),
    ]
    text = _tables.RUN_REMEDY["alternative"].format(
        feature=_FEATURE_LABELS[feature], settings=", ".join(settings),
    )
    if not _reasons(target, eligible):
        return text
    build = _tables.RUN_REMEDY["missing_build"].format(
        provider=_label("provider", mode.provider), capability=feature,
        permissions=target.permissions, retention=_label("retention", target.retention),
    )
    return f"{build} {text}"


def _render(template: str, mode: RunMode, features: tuple[str, ...]) -> str:
    return template.format(
        features=", ".join(_FEATURE_LABELS[name] for name in features),
        **{key: _label(key, getattr(mode, key)) for key in _ROUTE_KEYS},
    )


def _label(key: str, value: str) -> str:
    # Callers pass only table values, so a missing label is a programming error.
    return _tables.RUN_LABELS[key][value]
