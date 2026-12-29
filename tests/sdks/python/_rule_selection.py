"""Which cases a comparison asks; `record` and `check` ask every case.

Of the status questions a comparison asks every default, every refused argument
and one of each other shape, a shape being the question without the feature or
tool it names. Each of them starts a core, and the core's own tests ask every
recorded one of its rules on each system (src/core, rules/status/tests.rs).

Linux asks every other case. Elsewhere the recording already says which answers
the system gives like Linux: a comparison asks every case that differs, every
single setting, every pair that names a file or a path, and a fixed eighth of
the rest.
"""

import json
import zlib

# What a case that was not asked holds instead of an answer.
SKIPPED = "not asked"
_SHARE = 8
_PATH_SETTINGS = ("cwd", "artifact_dir")
_PATH_MARKERS = ('"$path"', '"$cwd"', '"$image_path"', '"$image_file"', '"$prompt_file"')


class Selection:
    """The cases of one run; without arguments it takes all of them."""

    def __init__(self, differing: set[str] | None = None, picked: set[str] | None = None):
        self._differing = differing
        self._picked = picked

    def asks(self, key: str, chosen: dict | None = None) -> bool:
        """Whether the case `key` is asked; `chosen` are the settings it sets."""
        if self._picked is not None and _is_question(key):
            return key in self._picked or _always(key)
        if self._differing is None or key in self._differing or zlib.crc32(key.encode()) % _SHARE == 0:
            return True
        return chosen is not None and _names_a_file(chosen)

    def left_out(self, recorded) -> set[str]:
        """Which of the `recorded` cases may stay unasked: status questions and
        pairs, worked out from the case table and the recording, not from a run."""
        left = set()
        if self._picked is not None:
            left = {key for key in recorded if _is_question(key) and not self.asks(key)}
        if self._differing is None:
            return left
        from _rule_values import CASES, PROVIDERS, pair_cases

        pairs = {f"{operation} {provider}/{base} {key}={row},{column}": chosen
                 for operation in ("run", "open_session") for provider in PROVIDERS
                 for base in CASES["bases"][operation]
                 for key, row, column, chosen in pair_cases(operation)}
        return left | {key for key in recorded if key in pairs and not self.asks(key, pairs[key])}


def _is_question(key: str) -> bool:
    """Whether the case is one `feature_status` call."""
    if key.startswith("status "):
        return not key.startswith("status listing ") and not key.endswith(" info ")
    return key.startswith("facts ") and not key.endswith((" inventory", " models", " list_providers"))


def _always(key: str) -> bool:
    """A default question, or one the SDK itself refuses."""
    return key.startswith("status ") and (key.endswith(" ") or key.split(" ")[2] == "bad")


def _one_per_shape(keys) -> set[str]:
    shapes: dict[str, str] = {}
    for key in sorted(filter(_is_question, keys), key=lambda key: (zlib.crc32(key.encode()), key)):
        shape = key.rsplit(" ", 1)[0] if key.startswith("status ") else key.rsplit("|", 1)[0]
        shapes.setdefault(shape, key)
    return set(shapes.values())


def _names_a_file(chosen: dict) -> bool:
    text = json.dumps(chosen)
    return any(name in chosen for name in _PATH_SETTINGS) or any(marker in text for marker in _PATH_MARKERS)


def selection(system: str) -> Selection:
    """The cases a comparison asks on `system`."""
    # The recording's reader builds on the queries, which skip cases themselves.
    from _rule_file import cases, inline, load

    stored = load()

    def recorded(name: str) -> dict:
        return cases(inline(stored["systems"][name], stored["outcomes"], stored["statuses"], stored["blocks"]))

    own = recorded(system)
    picked = _one_per_shape(own)
    if system == "linux":
        return Selection(picked=picked)
    linux = recorded("linux")
    return Selection({key for key in linux.keys() | own.keys() if linux.get(key) != own.get(key)}, picked)
