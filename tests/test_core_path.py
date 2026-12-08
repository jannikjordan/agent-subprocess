"""The core that platform wheels bundle, as the installed package sees it."""

import importlib.util
import io
import os
import unittest
from contextlib import redirect_stdout
from pathlib import Path

import agent_subprocess
from agent_subprocess import _bundle, _core_path

# Set by the release smoke tests, which install a platform wheel.
EXPECT_CORE = os.environ.get("AGENT_SUBPROCESS_EXPECT_CORE") == "1"
# The release scripts check a launched core the same way.
SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "package.py"
SPEC = importlib.util.spec_from_file_location("package_script", SCRIPT)
package = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(package)


class CorePathTest(unittest.TestCase):
    def test_core_is_package_data_or_absent(self):
        path = _core_path()
        if path is None:
            self.assertFalse(EXPECT_CORE, "the installed wheel bundles no core")
            return
        package = os.path.dirname(os.path.realpath(agent_subprocess.__file__))
        self.assertEqual(path, path.resolve())
        self.assertEqual(str(path.parent), os.path.join(package, "_core"))
        self.assertEqual(path.name, _bundle.CORE_NAME)

    def test_bundled_core_says_hello_with_the_package_version(self):
        if _core_path() is None:
            self.skipTest("no bundled core in this install")
        with redirect_stdout(io.StringIO()):
            package.launch()


if __name__ == "__main__":
    unittest.main()
