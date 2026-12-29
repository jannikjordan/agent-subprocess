"""The tags of a run: checked and copied by the SDK, never sent to the core."""

from collections.abc import Mapping

from . import _protocol_tables as tables


class _RunTags(Mapping[str, str]):
    # Keep this a plain mapping so asdict delegates to the detached copy.
    __slots__ = ("_entries",)

    def __init__(self, entries: tuple[tuple[str, str], ...]):
        if hasattr(self, "_entries"):
            raise AttributeError("Run tags are immutable.")
        object.__setattr__(self, "_entries", entries)

    def __setattr__(self, name, value):
        raise AttributeError("Run tags are immutable.")

    def __delattr__(self, name):
        raise AttributeError("Run tags are immutable.")

    def __iter__(self):
        return (key for key, _ in self._entries)

    def __len__(self):
        return len(self._entries)

    def __getitem__(self, key):
        for name, value in self._entries:
            if key == name:
                return value
        raise KeyError(key)

    def __reduce__(self):
        return type(self), (self._entries,)

    def __deepcopy__(self, memo):
        return dict(self._entries)


def _snapshot_tags(tags: Mapping[str, str] | None) -> _RunTags | None:
    if tags is None:
        return None
    if not isinstance(tags, Mapping):
        raise ValueError()
    entries = {}
    total = 0
    for index, key in enumerate(tags):
        if index == tables.MAX_RUN_TAGS or type(key) is not str or not 1 <= len(key) <= tables.MAX_RUN_TAG_KEY_BYTES:
            raise ValueError()
        key_bytes = len(key.encode("utf-8"))
        if key_bytes > tables.MAX_RUN_TAG_KEY_BYTES or key in entries:
            raise ValueError()
        value = tags[key]
        if type(value) is not str or len(value) > tables.MAX_RUN_TAG_VALUE_BYTES:
            raise ValueError()
        value_bytes = len(value.encode("utf-8"))
        total += key_bytes + value_bytes
        if value_bytes > tables.MAX_RUN_TAG_VALUE_BYTES or total > tables.MAX_RUN_TAGS_BYTES:
            raise ValueError()
        entries[key] = value
    return _RunTags(tuple(entries.items()))
