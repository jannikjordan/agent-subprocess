"""Read Git revisions and their package versions."""

import re
import subprocess
import tomllib

from asset_catalog import METADATA_PATHS

VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")


def git(*args: str) -> str:
    """Run Git against the workflow checkout."""
    return git_raw(*args).strip()


def git_raw(*args: str) -> str:
    """Read Git output without stripping file contents."""
    return subprocess.check_output(["git", *args]).decode("utf-8")


def revision_version(revision: str) -> str:
    """Read the package version as `revision` lays it out.

    The metadata moved to the Python SDK in 0.4.0. Only a revision without that
    file falls back to the root file, so a malformed new file never does.
    """
    for path in METADATA_PATHS:
        if git("ls-tree", "--full-tree", "--name-only", revision, "--", path):
            return package_version(git("show", f"{revision}:{path}"))
    raise ValueError(f"{revision} has no package metadata.")


def package_version(metadata: str) -> str:
    """Read a stable three-part version from TOML package metadata."""
    version = tomllib.loads(metadata)["project"]["version"]
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise ValueError("The package version must be a stable X.Y.Z version.")
    return version


def version_key(version: str) -> tuple[int, ...]:
    """Compare stable versions by their numeric components."""
    return tuple(map(int, version.split(".")))
