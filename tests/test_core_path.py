"""The core that platform wheels bundle, as the installed package sees it."""

import importlib.metadata
import json
import os
import subprocess
import unittest

import agent_subprocess
from agent_subprocess import _bundle, _core_path

# Set by the release smoke tests, which install a platform wheel.
EXPECT_CORE = os.environ.get("AGENT_SUBPROCESS_EXPECT_CORE") == "1"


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
        path = _core_path()
        if path is None:
            self.skipTest("no bundled core in this install")
        process = subprocess.run(
            [str(path)], input=b"", capture_output=True, timeout=30, check=False
        )
        hello = json.loads(process.stdout.splitlines()[0])
        self.assertEqual(hello["type"], "hello")
        self.assertEqual(hello["protocol"], 1)
        self.assertEqual(
            hello["core_version"], importlib.metadata.version("agent-subprocess")
        )


if __name__ == "__main__":
    unittest.main()
