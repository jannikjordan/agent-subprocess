"""The settings of a request as a `check` frame carries them.

The encoder knows no setting: it walks the names of the generated table and
writes what JSON can carry, marking the rest (`check.schema.json`). The core
decides what a marked value means and whether it is refused. Each setting is
read once; the request frame is written from what was read here, so only the
contents marked as present are read later.

Values are the application's: nothing here logs them or repeats them in an
error.
"""

import math
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass, field, fields, replace

from . import _protocol_tables as _tables
from ._models import MAX_PROMPT_BYTES, AppToolsConfig, AppToolsServers, Prompt, ReportSpec, RunRequest
from ._wire import _encode

# Text beyond this goes as its length; the frame schema's `$long` minimum.
_LONG_BYTES = 64 * 1024
# Far above every limit of a setting, so a longer or deeper value is refused
# by the core whether or not the rest of it is read.
_MOST_ENTRIES = 1024
_DEEPEST = 8

_INVALID = {"$invalid": True}
_APP_FIELDS = tuple(member.name for member in fields(AppToolsConfig))


@dataclass(frozen=True, slots=True)
class Settings:
    """One request as read once: the selection of its check and a request that
    holds the same values, from which its frame is written."""

    selection: dict = field(repr=False)
    request: RunRequest = field(repr=False)

    def frame(self, run_id: str, executable: object = None) -> bytes:
        """The `check` frame of a run."""
        selection = self.selection
        if executable is not None:
            selection = {**selection, "executable": _executable(executable)}
        return _encode({"type": "check", "id": run_id, "operation": "run", "selection": selection})


def read_run(request: RunRequest, tags_fit: bool) -> Settings:
    """Read every setting of a run. `tags_fit` is the SDK's verdict on the tags,
    which never leave it."""
    selection: dict = {}
    kept: dict = {}
    for name in _tables.CHECK_RUN_SETTINGS:
        if name == "tags":
            if not tags_fit:
                selection[name] = _INVALID
            continue
        value = getattr(request, name)
        payload = _PAYLOADS.get(name)
        if payload is not None:
            selection[name], kept[name] = payload(value), value
        else:
            selection[name], kept[name] = encode(value)
    return Settings(selection, replace(request, tags=None, **kept))


def encode(value: object, depth: int = 0) -> tuple[object, object]:
    """(what the selection carries, what the request frame may use) of one value."""
    if depth > _DEEPEST:
        return _INVALID, value
    if value is None or type(value) is bool:
        return value, value
    if isinstance(value, str):
        return _text(value), value
    if type(value) in (int, float):
        return _number(value), value
    try:
        return _container(value, depth)
    except Exception:  # iterating and __fspath__ are the caller's code
        return _INVALID, value


def _container(value: object, depth: int) -> tuple[object, object]:
    if isinstance(value, os.PathLike):
        path = os.fspath(value)
        if not isinstance(path, str):
            return _INVALID, value
        written = _text(path)
        return ({"$path": written} if isinstance(written, str) else written), path
    if type(value) in (list, tuple):
        items = [encode(item, depth + 1) for item in value[:_MOST_ENTRIES]]
        written = [item[0] for item in items]
        kept = type(value)(item[1] for item in items)
        return (written if type(value) is list else {"$tuple": written}), kept
    if isinstance(value, Mapping):
        pairs = []
        for key in value:
            pairs.append((encode(key, depth + 1), encode(value[key], depth + 1)))
            if len(pairs) == _MOST_ENTRIES:
                break
        written = {"$pairs": [[key[0], item[0]] for key, item in pairs]}
        return written, {key[1]: item[1] for key, item in pairs}
    if isinstance(value, AppToolsConfig):
        members = {name: encode(getattr(value, name), depth + 1) for name in _APP_FIELDS}
        written = {"$app": {name: item[0] for name, item in members.items()}}
        return written, AppToolsConfig(**{name: item[1] for name, item in members.items()})
    if isinstance(value, AppToolsServers):
        servers, native = encode(value.servers, depth + 1), encode(value.native_tools, depth + 1)
        written = {"$servers": {"servers": servers[0], "native_tools": native[0]}}
        return written, AppToolsServers(servers[1], native_tools=native[1])
    return _INVALID, value


def _text(value: str) -> object:
    """A str by its own content, whatever a subclass overrides."""
    nul = {"nul": True} if str.__contains__(value, "\0") else {}
    try:
        size = len(str.encode(value))
    except UnicodeEncodeError:
        return {"$invalid": "text", **nul}
    if size > _LONG_BYTES:
        return {"$long": size, **nul}
    return value if type(value) is str else {"$text": str.__str__(value)}


def _number(value: float) -> object:
    # An integer is compared exactly, so an oversized one is never converted.
    fits = abs(value) <= sys.float_info.max if type(value) is int else math.isfinite(value)
    return value if fits else _INVALID


def _prompt(value: object) -> object:
    """A prompt's content goes only into the run frame. With images the core also
    needs to know whether the text could be sent with them."""
    if not isinstance(value, Prompt) or not isinstance(value.content, str):
        return _INVALID
    if not value.images:
        return {"$present": True}
    content = value.content
    try:
        usable = content.strip() and "\0" not in content and len(content.encode()) <= MAX_PROMPT_BYTES
    except UnicodeError:
        usable = False
    return {**({"$present": True} if usable else _INVALID), "images": True}


def _payload(kind: type):
    """The marker of a payload: present when its class is right, and never its contents."""
    def marker(value: object) -> object:
        if value is None:
            return None
        return {"$present": True} if isinstance(value, kind) else _INVALID

    return marker


# The settings whose contents only the request frame carries.
_PAYLOADS = {"prompt": _prompt, "output_schema": _payload(Mapping), "reports": _payload(ReportSpec)}


def _executable(executable: object) -> object:
    """The launcher as the run frame writes it, for the evidence that depends on it.

    A value that is no list of paths is left for the run frame to refuse.
    """
    items = executable if isinstance(executable, (list, tuple)) else (executable,)
    try:
        argv = [os.fspath(item) for item in items]
    except Exception:
        return []
    return argv if all(isinstance(item, str) for item in argv) else []
