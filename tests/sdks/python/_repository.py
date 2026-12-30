"""Repository paths shared by the package tests, so no test counts parent directories."""

import json
from pathlib import Path
import sys



def host_os() -> str:
    """The closed host label of the packaged evidence tables, for this system."""
    return "linux" if sys.platform.startswith("linux") else sys.platform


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
#: What an SDK requires of hello; a fake core that lists it is current.
CURRENT = tuple(CORE_FEATURES["release"])
#: The one answer of every operation to an older core.
OLDER_CORE = "The core is older than this SDK. Update the core or remove AGENT_SUBPROCESS_CORE_PATH."
# The wire features this SDK supports in production (docs/protocol/runner-contract.md#feature-vocabulary).
SUPPORTED_FEATURES_FILE = REPOSITORY / "src" / "sdks" / "python" / "supported-features.json"
