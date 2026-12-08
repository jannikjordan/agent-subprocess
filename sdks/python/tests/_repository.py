"""Repository paths shared by the package tests, so no test counts parent directories."""

from pathlib import Path

# sdks/python/tests/_repository.py -> the repository root.
REPOSITORY = Path(__file__).resolve().parents[3]
HELP_DIR = REPOSITORY / "protocol" / "conformance" / "help"
CASES = REPOSITORY / "protocol" / "conformance" / "cases"
PACKAGE_SCRIPT = REPOSITORY / "scripts" / "package.py"
