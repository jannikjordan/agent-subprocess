"""Where the core is."""

import os
import stat
from enum import Enum, auto
from pathlib import Path


CORE_NAME = "agent-subprocess-core.exe" if os.name == "nt" else "agent-subprocess-core"
CORE_PATH_VARIABLE = "AGENT_SUBPROCESS_CORE_PATH"


class _BundledCore(Enum):
    DEFAULT = auto()


CoreLocation = Path | _BundledCore


def configured_core() -> CoreLocation:
    """Capture and validate the override, deferring bundled lookup to startup.

    `AGENT_SUBPROCESS_CORE_PATH` is trusted deployment input. An empty,
    relative or NUL-containing value raises `ValueError`. Whether the file
    can run is checked at launch, so that failure is a `core_error` result.
    The core is never searched on `PATH`.
    """
    configured = os.environ.get(CORE_PATH_VARIABLE)
    if configured is None:
        return _BundledCore.DEFAULT
    if "\0" in configured or not Path(configured).is_absolute():
        raise ValueError(f"{CORE_PATH_VARIABLE} must be an absolute path to the core.")
    return Path(configured)


def _bundled_core() -> Path:
    return Path(__file__).resolve().parents[1] / "_core" / CORE_NAME


def resolve_core() -> Path:
    """Resolve the override or bundled core for synchronous release checks."""
    core = configured_core()
    return _bundled_core() if core is _BundledCore.DEFAULT else core


def core_path() -> Path | None:
    """The resolved core when it is a file, else None (the release scripts' view)."""
    path = resolve_core()
    return path if path.is_file() else None


def _cannot_run(core: Path) -> str:
    """The `core_error` message for a core that cannot start: its path and the fix."""
    return (
        f"The core {core} is missing or cannot be started. Install a platform "
        "wheel of agent-subprocess from its GitHub release, which bundles the "
        f"core, or set {CORE_PATH_VARIABLE} to a built core."
    )


def _runnable(core: Path) -> bool:
    try:
        return stat.S_ISREG(os.stat(core).st_mode) and os.access(core, os.X_OK)
    except (OSError, ValueError):
        return False
