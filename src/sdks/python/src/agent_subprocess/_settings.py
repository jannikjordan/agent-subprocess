"""The settings of a request as a `check` frame carries them.

The encoder knows no setting: it walks the names of the generated table and
writes what JSON can carry, marking the rest (`check.schema.json`). The core
decides what a marked value means and whether it is refused. Each setting is
read once; the request frame is written from what was read here, so only the
contents marked as present are read later.

Values are the application's: nothing here logs them or repeats them in an
error.
"""

import contextlib
import itertools
import json
import math
import os
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, fields
from functools import partial
from typing import TypeVar

from . import _protocol_tables as _tables
from ._api_key import ApiKeyAuth
from ._models import (
    MAX_PROMPT_BYTES, AppToolsConfig, AppToolsServers, Prompt, ReportSpec, RunRequest, SessionRequest, SubAgents,
    _text_for_images,
)
from ._codec.outbound import MAX_OUTBOUND_FRAME_BYTES, _argv, _encode

# Far above every limit of a setting, so a longer or deeper value is refused
# by the core whether or not the rest of it is read.
_MOST_ENTRIES = 1024
_DEEPEST = 8
# What the containers of one setting may fill in the check frame, so that no
# setting takes the room of another and all of them stay within the frame. A
# text that does not fit goes as unreadable, and so does the whole setting once
# anything else does not; the core gives its refusal for either.
_ROOM = MAX_OUTBOUND_FRAME_BYTES // 32
# Above the brackets, separators and member names written around one value.
_ENTRY = 16

_INVALID = {"$invalid": True}
_APP_FIELDS = tuple(member.name for member in fields(AppToolsConfig))


@dataclass(frozen=True, slots=True)
class Settings:
    """One request as read once: the selection of its check and a request that
    holds the same values, from which its frame is written."""

    selection: dict = field(repr=False)
    request: RunRequest | SessionRequest = field(repr=False)

    def frame(self, request_id: str, executable: object = None) -> bytes:
        """The `check` frame of a run or a chat."""
        operation = "open_session" if isinstance(self.request, SessionRequest) else "run"
        frame = {"type": "check", "id": request_id, "operation": operation, "selection": self.selection}
        if executable is not None:
            # A launcher the run frame cannot carry is that frame's own error.
            with contextlib.suppress(Exception):
                frame["executable"] = _argv(executable)
        return _encode(frame)


_Request = TypeVar("_Request", RunRequest, SessionRequest)


def snapshot(request: object, kind: type[_Request]) -> _Request:
    """Every field of the caller's request, read once, in a request of the
    library's own class, so that no code of a subclass runs again. The provider
    is kept as the characters that are checked and looked up."""
    values = {member.name: _read(partial(getattr, request, member.name)) for member in fields(kind)}
    if isinstance(values["provider"], str):
        values["provider"] = str.__str__(values["provider"])
    return kind(**values)


def _read(read: Callable[[], object]) -> object:
    """What the caller's code gives, or what no core accepts where it raises."""
    try:
        return read()
    except Exception:
        return object()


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
        if name == "auth":
            _read_auth(selection, value)
            kept[name] = value
            continue
        payload = _PAYLOADS.get(name)
        if payload is not None:
            selection[name], kept[name] = payload(value), value
        else:
            selection[name], kept[name] = encode(value)
    return Settings(selection, RunRequest(**kept, tags=None))


def _read_auth(selection: dict, value: object) -> None:
    """Name the way to sign in, never the key. The plan is left out, so that an
    older core still answers."""
    if isinstance(value, ApiKeyAuth):
        selection["auth"] = "api_key"
    elif not (type(value) is str and value in _tables.PLAN_AUTH):
        selection["auth"] = _INVALID


def read_chat(request: SessionRequest) -> Settings:
    """Read every setting of a chat."""
    selection: dict = {}
    kept: dict = {}
    for name in _tables.CHECK_CHAT_SETTINGS:
        value = getattr(request, name)
        if name == "env_passthrough":
            value = _as_tuple(value)
        if name in _tables.CHECK_CHAT_LEFT_OUT:
            # Left out while unset, so that an older core still answers.
            # _sub_agents takes anything else as it is.
            if value is not None:
                selection[name], kept[name] = _sub_agents(value)
        else:
            selection[name], kept[name] = encode(value)
    return Settings(selection, SessionRequest(**kept))


def _sub_agents(value: object) -> tuple[object, object]:
    """SubAgents goes as the limits it sets. A mapping is not one of them."""
    if not isinstance(value, SubAgents):
        return (_INVALID, value) if isinstance(value, Mapping) else encode(value)
    limits = {member.name: _read(partial(getattr, value, member.name)) for member in fields(SubAgents)}
    written, kept = encode({name: limit for name, limit in limits.items() if limit is not None})
    return written, SubAgents(**kept) if isinstance(kept, dict) else value


def _as_tuple(value: object) -> object:
    """Any sequence of names is accepted, so it is read as a tuple."""
    if type(value) in (list, tuple) or not isinstance(value, Sequence) or isinstance(value, (str, bytes)):
        return value
    return _read(lambda: tuple(itertools.islice(value, _MOST_ENTRIES)))


class _Full(Exception):
    """A setting holds more than a check frame may carry."""


class _Room:
    """What is left of the room of one setting."""

    def __init__(self):
        self.left = _ROOM

    def take(self, size: int) -> None:
        self.left -= size
        if self.left < 0:
            raise _Full


def encode(value: object) -> tuple[object, object]:
    """(what the selection carries, what the request frame may use) of one value.

    A string is kept as the plain `str` of its characters, so that no override
    of a subclass can make the request frame differ from what was checked.
    """
    try:
        return _walk(value, _Room(), 0)
    except _Full:  # the whole setting, so that the walk ends here
        return _INVALID, value


def _walk(value: object, room: _Room, depth: int) -> tuple[object, object]:
    """`encode` of one value at `depth`; only what a container holds takes room."""
    if depth:
        room.take(_ENTRY)
    if depth > _DEEPEST:
        return _INVALID, value
    if value is None or type(value) is bool:
        written, kept = value, value
    elif isinstance(value, str):
        # A text that would take much of what is left is not read; its place
        # stays, so a count is still refused as a count.
        written = _INVALID if depth and str.__len__(value) > room.left // 16 else _text(value)
        kept = str.__str__(value)
    elif type(value) in (int, float):
        written, kept = _number(value), value
    else:
        try:
            return _container(value, room, depth)
        except _Full:
            raise
        except Exception:  # iterating and __fspath__ are the caller's code
            return _INVALID, value
    if depth:
        room.take(len(json.dumps(written)))
    return written, kept


def _container(value: object, room: _Room, depth: int) -> tuple[object, object]:
    def part(item: object) -> tuple[object, object]:
        return _walk(item, room, depth + 1)

    if isinstance(value, os.PathLike):
        path = os.fspath(value)
        if not isinstance(path, str):
            return _INVALID, value
        written = _text(path)
        room.take(len(json.dumps(written)))
        return ({"$path": written} if isinstance(written, str) else written), str.__str__(path)
    if type(value) in (list, tuple):
        items = [part(item) for item in value[:_MOST_ENTRIES]]
        written = [item[0] for item in items]
        kept = type(value)(item[1] for item in items)
        return (written if type(value) is list else {"$tuple": written}), kept
    if isinstance(value, Mapping):
        pairs = []
        for key in value:
            pairs.append((part(key), part(value[key])))
            if len(pairs) == _MOST_ENTRIES:
                break
        written = {"$pairs": [[key[0], item[0]] for key, item in pairs]}
        return written, {key[1]: item[1] for key, item in pairs}
    if isinstance(value, AppToolsConfig):
        members = {name: part(getattr(value, name)) for name in _APP_FIELDS}
        written = {"$app": {name: item[0] for name, item in members.items()}}
        return written, AppToolsConfig(**{name: item[1] for name, item in members.items()})
    if isinstance(value, AppToolsServers):
        servers, native = part(value.servers), part(value.native_tools)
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
    if size > _tables.CHECK_LONG_BYTES:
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
        usable = _text_for_images(content) and len(content.encode()) <= MAX_PROMPT_BYTES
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
