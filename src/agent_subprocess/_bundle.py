"""Locate the core executable that a platform wheel bundles."""

import os
from pathlib import Path

CORE_NAME = "agent-subprocess-core.exe" if os.name == "nt" else "agent-subprocess-core"


def core_path() -> Path | None:
    """Return the bundled core, or None when the install has none.

    The runtime is still pure Python and does not start the core. A source
    install and the sdist have no core; platform wheels carry one.
    """
    path = Path(__file__).resolve().parent / "_core" / CORE_NAME
    return path if path.is_file() else None
