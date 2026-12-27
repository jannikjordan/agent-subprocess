"""Which cases a comparison asks.

Linux asks every case. Elsewhere the recording already says which answers the
system gives like Linux: a comparison asks every case that differs, every single
setting, every pair that names a file or a path, and a fixed eighth of the rest.
"""

import json
import zlib

# What a case that was not asked holds instead of an answer.
SKIPPED = "not asked"
_SHARE = 8
_PATH_SETTINGS = ("cwd", "artifact_dir")
_PATH_MARKERS = ('"$path"', '"$cwd"', '"$image_path"', '"$image_file"', '"$prompt_file"')


class Selection:
    """The cases of one run; without `differing` it takes all of them."""

    def __init__(self, differing: set[str] | None = None):
        self._differing = differing

    def asks(self, key: str, chosen: dict | None = None) -> bool:
        """Whether the case `key` is asked; `chosen` are the settings it sets."""
        if self._differing is None or key in self._differing or zlib.crc32(key.encode()) % _SHARE == 0:
            return True
        return chosen is not None and _names_a_file(chosen)

    def left_out(self, recorded) -> set[str]:
        """Which of the `recorded` cases may stay unasked: pairs and feature queries
        only, worked out from the case table and the recording, not from a run."""
        if self._differing is None:
            return set()
        from _rule_values import CASES, PROVIDERS, pair_cases

        pairs = {f"{operation} {provider}/{base} {key}={row},{column}": chosen
                 for operation in ("run", "open_session") for provider in PROVIDERS
                 for base in CASES["bases"][operation]
                 for key, row, column, chosen in pair_cases(operation)}
        queries = {key for key in recorded if key.startswith("status ")
                   and not key.startswith("status listing ") and not key.endswith(" info ")}
        return {key for key in recorded if (key in pairs and not self.asks(key, pairs[key]))
                or (key in queries and not self.asks(key))}


def _names_a_file(chosen: dict) -> bool:
    text = json.dumps(chosen)
    return any(name in chosen for name in _PATH_SETTINGS) or any(marker in text for marker in _PATH_MARKERS)


def selection(system: str) -> Selection:
    """The cases a comparison asks on `system`."""
    # The recording's reader builds on the queries, which skip cases themselves.
    from _rule_file import cases, inline, load

    if system == "linux":
        return Selection()
    stored = load()
    linux, own = (cases(inline(stored["systems"][name], stored["outcomes"], stored["statuses"], stored["blocks"]))
                  for name in ("linux", system))
    return Selection({key for key in linux.keys() | own.keys() if linux.get(key) != own.get(key)})
