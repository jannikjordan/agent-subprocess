"""Where the description and the schemas differ on purpose, one path at a time.

Each exception names the changed value and a good one. A difference is accepted only if
the frame with the good value at that path is judged alike by both, so nothing else in
the frame hides behind the exception. Member names are written with dots, `*` for an item.
"""

import re
import unicodedata
from collections.abc import Callable
from copy import deepcopy
from dataclasses import dataclass
from decimal import Decimal

from _description import is_absolute
from _description_frames import ANSWERS
from _policy_cells import load_generator

_load = load_generator().load
_COMMON = _load("common")
_CONTENT_BYTES = _COMMON["x-limits"]["content_bytes"]
_INSTALL = _load("install-cli")["$defs"]
_WIRE_ID = re.compile(_COMMON["$defs"]["wire_id"]["pattern"])
_COUNTS = _COMMON["$defs"]["run_usage"]["properties"]
_TIME = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})")
# The names a status row may hold, by the registries that list them.
_FEATURES = {*_load("auth")["$defs"]["feature"]["enum"], *_COMMON["x-discovery-features"],
             *_load("status")["$defs"]["row"]["properties"]["name"]["x-names"],
             *(feature["name"] for feature in _load("run")["x-run-mode-rules"]["features"]),
             *_COMMON["x-native-tool-rules"]["tools"]}
# The opt-in codes an inventory's error schema does not refuse itself.
_OPT_IN = set(_COMMON["x-opt-in"]["error_codes"]) - {"output_invalid", "session_busy", "session_not_found"}
REMOVE = object()
# What the root of `finished` says of any refused frame.
ONE_OF = "'oneOf'"


@dataclass(frozen=True)
class Allowed:
    reason: str
    kind: str  # the frame type
    path: str
    changed: Callable[[object, dict], bool]  # the value and the object that holds it
    good: Callable[[object, dict], object]
    error: str | None = None  # part of the schema's error; None where the schema admits the value


_ANSWERS = ANSWERS
_ROW = ANSWERS["answers"][0]


def _rows_named_once(value: object) -> bool:
    if not isinstance(value, list) or not value or not all(isinstance(row, dict) for row in value):
        return False
    names = [row.get("name") for row in value]
    return len({str(name) for name in names}) == len(names)


def _not_a_path(value: object, _) -> bool:
    return isinstance(value, str) and (not is_absolute(value)
                                       or any(unicodedata.category(char) == "Cc" for char in value))


def _written_as_float(value: object, _) -> bool:
    return isinstance(value, (float, Decimal)) and value == int(value)


def _too_long(value: object, _) -> bool:
    return isinstance(value, str) and len(value.encode("utf-8")) > _CONTENT_BYTES


def _below_64_bits(value: object, _) -> bool:
    """Less than the least count, by less than a double can tell."""
    return isinstance(value, (int, float, Decimal)) and float(value) == -2.0**63 and Decimal(str(value)) < -2**63


def _no_usage_summary(value: object, _) -> bool:
    return not (isinstance(value, dict) and value.keys() <= _COUNTS.keys()
                and all(item is None or type(item) is int and 0 <= item < 2**64 for item in value.values()))


def _setup_of(_, parent: dict) -> str:
    return _INSTALL.get(f"{parent.get('provider')}_setup", _INSTALL["codex_setup"])["const"]


def _all(reason: str, kind: str, paths: str, changed, good, error: str | None = None) -> list[Allowed]:
    return [Allowed(reason, kind, path, changed, good, error) for path in paths.split()]


EXCEPTIONS = [
    *[Allowed("x-integer token: written as an integer", kind, path, _written_as_float, lambda value, _: int(value))
      for kind, path in (("hello", "protocol"), ("auth_event", "sequence"), ("commands_done", "last_sequence"),
                         ("commands_done", "ordinary_count"))],
    *_all("x-check: an absolute path without control characters", "finished",
          "cli_update.installed.executable cli_update.before.executable cli_update.after.executable "
          "cli_update.selected.executable install_cli.destination.executable install_cli.selected.executable "
          "workspace_trust.report.workspace workspace_trust.report.profile workspace_trust.report.prior.inherited_from "
          "workspace_trust.report.current.inherited_from workspace_trust.error.effective_root",
          _not_a_path, lambda value, _: "/work"),
    *_all("x-max-bytes: a byte limit that the schema does not state", "session_event",
          "data.text data.action.command data.action.changes.*.diff data.action.plan data.action.rule.text data.entries.*.text",
          _too_long, lambda value, _: "x"),
    Allowed("x-integer whole: at most the unsigned 64-bit maximum", "finished", "providers.*.models.*.context_window",
            lambda value, _: isinstance(value, int) and value >= 2**64, lambda value, _: 1, None),
    *[Allowed("x-names: a feature some registry knows", kind, path,
              lambda value, _: isinstance(value, str) and value not in _FEATURES, lambda value, _: "interactive")
      for kind, path in (("status", "features.*.name"), ("finished", "providers.*.status_answers.answers.*.name"))],
    Allowed("a plain payload: a row number is written as an integer", "finished",
            "providers.*.status_answers.queries.*.*.*", _written_as_float, lambda value, _: int(value)),
    *_all("x-rows: an answer without a refusal has rows, and no name twice", "status", "features",
          lambda value, parent: parent.get("refusal") is None and not _rows_named_once(value),
          lambda _, __: [_ROW]),
    *_all("x-picks: the schema cannot bound an index by another array", "finished", "providers.*.status_answers.queries",
          lambda value, _: value != _ANSWERS["queries"], lambda _, __: _ANSWERS["queries"]),
    *_all("a reader bounds no length of the status answers but by the frame", "finished",
          "providers.*.status_answers.answers", lambda value, _: isinstance(value, list) and len(value) > 4096,
          lambda _, __: _ANSWERS["answers"], ONE_OF),
    Allowed("x-inventory: no opt-in code", "finished", "providers.*.error.code",
            lambda value, _: isinstance(value, str) and value in _OPT_IN, lambda value, _: "cli_missing"),
    Allowed("x-frame: a reply names no review", "approval_reply", "request_id",
            lambda value, _: isinstance(value, str) and value.startswith("review:"), lambda value, _: "a1"),
    Allowed("x-frame: a reply carries only a usage summary", "approval_reply", "usage_summary",
            _no_usage_summary, lambda value, _: REMOVE),
    Allowed("the validator reads integers beyond 64 bits as doubles", "session_event", "data.exit_code",
            _below_64_bits, lambda value, _: 0),
    *_all("x-frame: an echoed operation ID is any short string", "finished",
          "cli_update.operation_id install_cli.operation_id",
          lambda value, _: isinstance(value, str) and 0 < len(value) <= 256 and not _WIRE_ID.fullmatch(value),
          lambda value, _: "o1", ONE_OF),
    Allowed("x-frame: a setup page is any short string", "finished", "install_cli.setup_url",
            lambda value, parent: isinstance(value, str) and 0 < len(value) <= 256
            and value != _setup_of(value, parent), _setup_of, ONE_OF),
    *_all("x-payload: a nested document has its own reader", "finished",
          "providers.*.operation_facts_v1",
          lambda value, _: value == {}, lambda value, _: REMOVE, ONE_OF),
    *_all("format date-time: a time is parsed later", "finished",
          "providers.*.limits.*.resets_at providers.*.model_catalog_error.resets_at result.error.resets_at "
          "result.usage_readings.*.resets_at",
          lambda value, _: isinstance(value, str) and not _TIME.fullmatch(value),
          lambda value, _: "2026-01-01T00:00:00Z", ONE_OF),
]


def _replace(value: object, names: list, allowed: Allowed) -> bool:
    """Put the good value at every place under `value` that `names` and the exception match."""
    name, rest = names[0], names[1:]
    if name == "*" and not rest:  # each item of a list is the value
        matched = [index for index, item in enumerate(value)
                   if allowed.changed(item, value)] if isinstance(value, list) else []
        for index in matched:
            value[index] = allowed.good(value[index], value)
        return bool(matched)
    if name == "*":
        return isinstance(value, list) and any([_replace(item, rest, allowed) for item in value])
    if not isinstance(value, dict) or name not in value:
        return False
    if rest:
        return _replace(value[name], rest, allowed)
    if not allowed.changed(value[name], value):
        return False
    good = allowed.good(value[name], value)
    if good is REMOVE:
        del value[name]
    else:
        value[name] = good
    return True


def repaired(frame: dict) -> tuple[dict, list[Allowed]]:
    """`frame` with a good value wherever an exception matches, and those exceptions."""
    changed = deepcopy(frame)
    return changed, [allowed for allowed in EXCEPTIONS
                     if allowed.kind == frame["type"] and _replace(changed, allowed.path.split("."), allowed)]
