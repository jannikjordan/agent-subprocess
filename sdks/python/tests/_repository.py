"""Repository paths shared by the package tests, so no test counts parent directories."""

from pathlib import Path

# The nearest ancestor with the shared protocol directory, so moving the tests
# deeper or shallower needs no edit here.
REPOSITORY = next(
    path for path in Path(__file__).resolve().parents if (path / "protocol").is_dir()
)
SCHEMA_DIR = REPOSITORY / "protocol" / "schema"
HELP_DIR = REPOSITORY / "protocol" / "conformance" / "help"
CASES = REPOSITORY / "protocol" / "conformance" / "cases"
SDK_CASES = REPOSITORY / "protocol" / "conformance" / "sdk"
PACKAGE_SCRIPT = REPOSITORY / "scripts" / "package.py"
# The wire features this SDK supports in production (docs/sdk-conformance.md S6).
SUPPORTED_FEATURES_FILE = REPOSITORY / "sdks" / "python" / "supported-features.json"
