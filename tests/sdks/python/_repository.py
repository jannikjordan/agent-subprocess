"""Repository paths shared by the package tests, so no test counts parent directories."""

import json
from pathlib import Path

# The nearest ancestor with the shared protocol sources, so moving the tests
# deeper or shallower needs no edit here.
REPOSITORY = next(
    path for path in Path(__file__).resolve().parents if (path / "src" / "protocol").is_dir()
)
SCHEMA_DIR = REPOSITORY / "src" / "protocol" / "schema"
HELP_DIR = REPOSITORY / "tests" / "conformance" / "help"
CASES = REPOSITORY / "tests" / "conformance" / "cases"
SDK_CASES = REPOSITORY / "tests" / "conformance" / "sdk"
PACKAGE_SCRIPT = REPOSITORY / "scripts" / "release" / "package.py"
# The shared runner constants (docs/protocol/runner-contract.md#runner-constants): runners read them, never copy them.
RUNNER = json.loads((REPOSITORY / "tests" / "conformance" / "runner.json").read_text("utf-8"))
# The features each core build must list in hello.features (S6).
CORE_FEATURES = json.loads((REPOSITORY / "tests" / "conformance" / "core-features.json").read_text("utf-8"))
# The wire features this SDK supports in production (docs/protocol/runner-contract.md#feature-vocabulary).
SUPPORTED_FEATURES_FILE = REPOSITORY / "src" / "sdks" / "python" / "supported-features.json"
