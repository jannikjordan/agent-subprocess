"""A public result, event or error as comparable JSON, every public field of it."""

import dataclasses
from pathlib import Path

from agent_subprocess._models import RunSettingError

# Result fields that differ on every call.
_IDENTIFIERS = ("run_id", "auth_id", "operation_id", "session_ref", "preview_token", "command_id")


# Public fields added after the recording. While one is None it is no answer.
_LATER = ("execution", "sub_agents", "sign_in_ends_at", "account_email")


def reduce(recorder, found):
    """The fields and properties an application can read; private state is left out."""
    if isinstance(found, RunSettingError):
        return recorder.failure(found)
    if isinstance(found, BaseException):
        inner = getattr(found, "result", None) or getattr(found, "failure", None)
        return [type(found).__name__, reduce(recorder, inner)] if inner is not None else recorder.failure(found)
    if isinstance(found, (list, tuple)):
        return [reduce(recorder, item) for item in found]
    if isinstance(found, dict):
        return {key: reduce(recorder, item) for key, item in sorted(found.items())}
    if found is None or isinstance(found, (bool, int, float)):
        return found
    if isinstance(found, (str, Path)):
        return recorder.scrub(str(found))
    names = [field.name for field in dataclasses.fields(found)] if dataclasses.is_dataclass(found) else []
    names += [name for kind in type(found).__mro__ for name, member in vars(kind).items() if isinstance(member, property)]
    result = {}
    for name in names:
        if name.startswith("_"):
            continue
        value = getattr(found, name)
        later = name in _LATER or (name == "agent_id" and not type(found).__name__.startswith("Approval"))
        if value is None and later:
            continue
        # An identifier is random, but whether there is one is an answer.
        result[name] = value is not None if name in _IDENTIFIERS else reduce(recorder, value)
    # The class is what an application matches on, so it is part of the answer.
    return {"class": type(found).__name__, **result}
