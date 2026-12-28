"""Home of `_BundledCore`. A pickled `Client` names the enum by this module, so
it stays here: moved, pickles written by an earlier release would not load."""

from enum import Enum, auto


class _BundledCore(Enum):
    DEFAULT = auto()
