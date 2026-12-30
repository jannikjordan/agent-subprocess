"""Run every example's tests and fail when an example has none.

Plain discovery succeeds with zero tests before Python 3.12, so a moved or
renamed test file would pass unnoticed.
"""

import argparse
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

REPOSITORY = Path(__file__).resolve().parents[2]
EXAMPLES = Path("docs/examples/python")
FAKE_HELP = Path("tests/conformance/help")
PROVIDER_CONFIG = {".codex", ".claude", ".claude.json", ".mcp.json"}


def load(examples: Path) -> unittest.TestSuite:
    """Discover each example folder's tests, requiring at least one per folder."""
    suite = unittest.TestSuite()
    folders = sorted(
        path for path in examples.iterdir() if path.is_dir() and path.name != "__pycache__"
    )
    if not folders:
        raise ValueError(f"No examples in {examples}.")
    for folder in folders:
        tests = unittest.TestLoader().discover(str(folder))
        if not tests.countTestCases():
            raise ValueError(f"No tests in {folder}.")
        suite.addTests(tests)
    return suite


class ArgumentParser(argparse.ArgumentParser):
    """Format help consistently with the other scripts."""

    def format_help(self) -> str:
        """Place the script summary above the usage line."""
        return f"{__doc__}\nUsage:{super().format_help().removeprefix('usage:')}"


def _has_provider_config(directory: Path) -> bool:
    # Traversal can be permitted even when listing the directory is denied.
    for name in PROVIDER_CONFIG:
        try:
            (directory / name).lstat()
        except FileNotFoundError:
            continue
        return True
    return False


def staging_directory() -> tempfile.TemporaryDirectory:
    """Create a writable scratch directory with no checkout or config ancestor."""
    candidates = [os.environ.get(name) for name in ("TMPDIR", "TEMP", "TMP")]
    if os.name != "nt":
        candidates.append("/tmp")
    elif system_root := os.environ.get("SystemRoot"):
        candidates.append(str(Path(system_root) / "Temp"))
    for candidate in dict.fromkeys(candidates):
        if not candidate:
            continue
        try:
            base = Path(candidate).resolve(strict=True)
            ancestors = (base, *base.parents)
            if any(directory.samefile(REPOSITORY) for directory in ancestors):
                continue
            if any(_has_provider_config(directory) for directory in ancestors):
                continue
            return tempfile.TemporaryDirectory(dir=base)
        except (OSError, RuntimeError):
            continue
    raise OSError("No writable temporary directory outside the checkout with configuration-free ancestors.")


def resolve_fake_core() -> Path:
    """Resolve the schema validator before replacing the host's home and temp."""
    sys.path.insert(0, str(REPOSITORY / "tests" / "sdks" / "python"))
    try:
        from _binaries import fake_core

        try:
            with patch.dict(os.environ, {"CARGO_NET_OFFLINE": "true"}):
                return fake_core()
        except unittest.SkipTest as error:
            raise RuntimeError(f"Example schema checks require fake-core: {error}") from error
    finally:
        sys.path.pop(0)


def main() -> int:
    """Run the example tests and return a CLI exit code."""
    parser = ArgumentParser(prog="check_examples.py")
    parser.add_argument("--verbose", action="store_true", help="name every test")
    args = parser.parse_args()
    try:
        validator = resolve_fake_core()
        staging = staging_directory()
    except (OSError, RuntimeError) as error:
        print(error, file=sys.stderr)
        return 1
    with staging as temporary:
        root = Path(temporary).resolve()
        examples = root / EXAMPLES
        shutil.copytree(REPOSITORY / EXAMPLES, examples, ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(REPOSITORY / FAKE_HELP, root / FAKE_HELP)
        environment = dict.fromkeys(("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TMP", "TEMP"), str(root))
        # Tests launch examples from scratch workspaces. Keep a checkout SDK
        # importable when the caller supplied a relative PYTHONPATH.
        if "PYTHONPATH" in os.environ:
            environment["PYTHONPATH"] = os.pathsep.join(
                str(Path(part or os.curdir).resolve())
                for part in os.environ["PYTHONPATH"].split(os.pathsep)
            )
        environment["AGENT_SUBPROCESS_FAKE_CORE"] = str(validator)
        folders = {"CODEX_HOME": root / ".codex", "CLAUDE_CONFIG_DIR": root / ".claude"}
        for folder in folders.values():
            # A run refuses a Codex folder that does not exist.
            folder.mkdir()
        environment.update({name: str(folder) for name, folder in folders.items()})
        with patch.dict(os.environ, environment):
            try:
                suite = load(examples)
            except ValueError as error:
                print(error, file=sys.stderr)
                return 1
            result = unittest.TextTestRunner(verbosity=2 if args.verbose else 1).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main())
