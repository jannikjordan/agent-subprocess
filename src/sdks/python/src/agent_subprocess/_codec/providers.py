"""The provider inventory: its request, its entries and their status answers."""

from __future__ import annotations

import json
from collections.abc import Mapping
from decimal import Decimal
from pathlib import Path
from typing import Any

from .. import _protocol_tables as tables
from .._models import FeatureStatus, ModelInfo, Provider, ProviderInfo, RunError, _Inventory
from .errors import _bad_frame, _bad_request
from .exact_payload import _ExactPayload
from .fields import MAX_COUNT, _whole
from .frame_reader import _KEY_VALUES, _PROVIDER_INFO, _STATUS_ROW, _validate
from .outbound import _PROVIDERS, _argv, _deadline, _encode, _provider
from .results import _rate_limit, _run_error


def model_request(operation: str | None, include_models: bool) -> tuple[str | None, bool]:
    """The operation a model catalog is asked under, and whether this inventory asks for one."""
    if include_models and operation in tables.MODEL_OPERATIONS:
        return tables.MODEL_OPERATION, True
    return operation, False


def encode_list_providers(
    include_usage: bool,
    deadline_seconds: float,
    executables: Mapping[Provider, object] | None = None,
    operation: str | None = None,
    include_models: bool = False,
    status_answers: bool = False,
) -> bytes:
    """Encode the `list_providers` frame, with its trailing newline."""
    if not isinstance(include_usage, bool):
        raise _bad_request("The usage option must be true or false.")
    frame: dict[str, Any] = {
        "type": "list_providers",
        "include_usage": include_usage,
        "deadline_seconds": _deadline(deadline_seconds),
    }
    if status_answers:
        frame["status_answers"] = True
    operation, include_models = model_request(operation, include_models)
    if include_models:
        frame["include_models"] = True
        frame["model_names"] = True
    if operation is not None:
        if operation not in tuple(tables.INVENTORY_OPERATIONS):
            raise _bad_request("operation must be run, interactive or auth.")
        frame["operation"] = operation
    if executables is not None and not isinstance(executables, Mapping):
        raise _bad_request("The executable overrides must map providers to paths.")
    if executables:
        frame["executables"] = {
            _provider(provider): _argv(argv) for provider, argv in executables.items()
        }
    return _encode(frame)


def _status_row(raw: object) -> FeatureStatus:
    """One row of a status answer, of exactly the members a `FeatureStatus` has."""
    if type(raw) is not dict or raw.keys() != _STATUS_ROW.keys():
        raise _bad_frame("The core sent an invalid status row.")
    _validate(raw, "status row", _STATUS_ROW)
    return FeatureStatus(**{name: tuple(value) if type(value) is list else value for name, value in raw.items()})


def _status_rows(rows: list[FeatureStatus]) -> tuple[FeatureStatus, ...]:
    """The rows of one answer: at least one, and no name twice."""
    if not rows or len({row.name for row in rows}) != len(rows):
        raise _bad_frame("The core sent an invalid status row.")
    return tuple(rows)


def _array(value: object, length: int | None = None) -> list:
    """`value` if it is a JSON array, of `length` items where given; an object or text never passes."""
    if type(value) is not list or length is not None and len(value) != length:
        raise ValueError
    return value


def _status_answers(value: Any) -> dict:
    """The default answers of one entry by their question:
    (operation, permissions, session, resume, approval_mode)."""
    if value is None:
        return {}
    try:
        if value.keys() != {"queries", "answers"}:
            raise ValueError
        rows = [_status_row(row) for row in _array(value["answers"])]
        found = {}
        for query in _array(value["queries"]):
            written, numbers = _array(query, 2)
            # The types are exact, so 0 never stands for False.
            if any(item is not None and (type(item) is not type(known[0]) or item not in known)
                   for item, known in zip(_array(written, len(_KEY_VALUES)), _KEY_VALUES)):
                raise ValueError
            key = tuple(written)
            if key in found or any(
                    type(number) is not int or not 0 <= number < len(rows) for number in _array(numbers)):
                raise ValueError
            found[key] = _status_rows([rows[number] for number in numbers])
        return found
    except (AttributeError, TypeError, ValueError):
        raise _bad_frame("The core sent an invalid providers (status_answers).") from None


def _json_number(number: Decimal) -> int | float:
    """A decoded number as JSON writes it: a whole one stays whole. Written another way than
    as an integer, up to MAX_COUNT only, so a huge exponent builds no giant number."""
    whole = number.as_tuple().exponent == 0 or _whole(-MAX_COUNT)(number)
    return int(number) if whole else float(number)


def _inventory_facts(raw: dict[str, Any]) -> dict:
    """The entry as the core takes it back in a status question: its known members,
    in plain values."""
    facts = {name: raw[name] for name in _PROVIDER_INFO if name in raw and name != "status_answers"}
    plain = {name: value.value() if isinstance(value, _ExactPayload) else value for name, value in facts.items()}
    # A copy of its own, with no number type that JSON cannot write.
    return json.loads(json.dumps(plain, default=_json_number))


def _models(rows: list[dict[str, Any]]) -> tuple[ModelInfo, ...]:
    """The rows in the shape the request negotiated: with names."""
    try:
        return tuple(
            ModelInfo(row["id"], row["display_name"], tuple(row["effort_levels"]), row["context_window"],
                      row["family"], row["is_latest"], row["is_default"])
            for row in rows
        )
    except KeyError:
        raise _bad_frame("The core sent an invalid providers (models).") from None


def _provider_info(raw: dict[str, Any], provider: Provider) -> ProviderInfo:
    if raw["provider"] != provider:
        raise _bad_frame("The core must report codex and claude, in that order.")
    executable = raw["executable"]
    facts = _inventory_facts(raw)
    negotiated = facts.get("operation_facts_v1")
    error = _run_error(raw["error"])
    auth = None if negotiated is None else negotiated.get("auth")
    # The core's reason names the public code; the facts keep the core's own.
    if error is not None and type(auth) is dict and auth.get("reason") in tables.PUBLIC_AUTH_REASONS:
        error = RunError(auth["reason"], error.message)
    result = ProviderInfo(
        provider=provider,
        executable=None if executable is None else Path(executable),
        version=raw["version"],
        compatible=raw["compatible"],
        auth_status=raw["auth_status"],
        auth_source=raw.get("auth_source"),
        plan=raw["plan"],
        limits=tuple(map(_rate_limit, raw["limits"])),
        usage_status=raw["usage_status"],
        error=error,
        features=tuple(raw.get("features", ())),
        models=None if "models" not in raw else _models(raw["models"]),
        model_catalog_error=_run_error(raw.get("model_catalog_error")),
    )

    object.__setattr__(result, "_inventory", _Inventory(facts, _status_answers(raw.get("status_answers"))))
    if negotiated is not None and "install_cli" in negotiated:
        from .._install import availability

        object.__setattr__(result, "installer", availability(provider, negotiated["install_cli"]))
    return result


def _inventory(entries: list[dict[str, Any]]) -> tuple[ProviderInfo, ...]:
    if len(entries) != len(_PROVIDERS):
        raise _bad_frame("The core must report codex and claude, in that order.")
    return tuple(map(_provider_info, entries, _PROVIDERS))
