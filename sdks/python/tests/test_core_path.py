"""The core that platform wheels bundle, as the installed package sees it."""

import asyncio
import importlib.util
import io
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import agent_subprocess
from _binaries import EXPECT_CORE
from _repository import PACKAGE_SCRIPT
from agent_subprocess import Prompt, RunRequest, _core, _core_path

# The release scripts check a launched core the same way.
SPEC = importlib.util.spec_from_file_location("package_script", PACKAGE_SCRIPT)
package = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(package)


class CorePathTest(unittest.TestCase):
    def test_core_is_package_data_or_absent(self):
        if _core.CORE_PATH_VARIABLE in os.environ:
            self.skipTest(f"{_core.CORE_PATH_VARIABLE} chooses the core")
        path = _core_path()
        if path is None:
            self.assertFalse(EXPECT_CORE, "the installed wheel bundles no core")
            return
        package = os.path.dirname(os.path.realpath(agent_subprocess.__file__))
        self.assertEqual(path, path.resolve())
        self.assertEqual(str(path.parent), os.path.join(package, "_core"))
        self.assertEqual(path.name, _core.CORE_NAME)

    def test_bundled_core_says_hello_with_the_package_version(self):
        if _core_path() is None:
            self.skipTest("no bundled core in this install")
        with redirect_stdout(io.StringIO()):
            package.launch()


class ResolveCoreTest(unittest.TestCase):
    """`resolve_core` reads the override or the package data, never PATH."""

    def resolve(self, value):
        environment = {key: item for key, item in os.environ.items() if key != _core.CORE_PATH_VARIABLE}
        if value is not None:
            environment[_core.CORE_PATH_VARIABLE] = value
        with patch.dict(os.environ, environment, clear=True):
            return _core.resolve_core()

    def test_without_an_override_the_package_data_core_is_chosen(self):
        package = Path(_core.__file__).resolve().parent
        self.assertEqual(self.resolve(None), package / "_core" / _core.CORE_NAME)

    def test_an_absolute_override_is_taken_as_given(self):
        path = Path(tempfile.gettempdir()).resolve() / "core"
        self.assertEqual(self.resolve(str(path)), path)

    def test_a_malformed_override_raises(self):
        for value in ("", "relative/core", "core", "/core\0x"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                self.resolve(value)


class UnusableCoreTest(unittest.IsolatedAsyncioTestCase):
    """A core that cannot start settles as core_error, naming it and the release wheels."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    async def outcome(self, core):
        operation = _core.RunOperation(
            "run-1", RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=5)
        )
        events = []
        transport = _core.CoreTransport(core, operation, events.append)
        finished = await asyncio.wait_for(transport.result(), 5)
        await asyncio.wait_for(transport.closed(), 5)
        self.assertEqual(events, [])
        return finished.result

    async def assert_core_error(self, core, *, names_wheels=True):
        result = await self.outcome(core)
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))
        self.assertIn(str(core), result.error.message)
        if names_wheels:
            self.assertIn("platform wheel", result.error.message)

    async def test_a_missing_override_is_a_core_error(self):
        await self.assert_core_error(self.root / "missing-core")

    async def test_a_directory_is_a_core_error(self):
        await self.assert_core_error(self.root)

    @unittest.skipIf(os.name == "nt", "Windows has no execute permission bit")
    async def test_a_file_without_execute_permission_is_a_core_error(self):
        core = self.root / "core"
        core.write_bytes(b"#!/bin/sh\n")
        core.chmod(0o644)
        await self.assert_core_error(core)

    async def test_a_missing_package_data_core_is_a_core_error(self):
        with patch.object(_core, "__file__", str(self.root / "agent_subprocess" / "_core.py")):
            with patch.dict(os.environ):
                os.environ.pop(_core.CORE_PATH_VARIABLE, None)
                core = _core.resolve_core()
        self.assertEqual(core, self.root / "agent_subprocess" / "_core" / _core.CORE_NAME)
        await self.assert_core_error(core)

    async def test_a_file_the_os_cannot_launch_is_a_core_error(self):
        core = self.root / _core.CORE_NAME
        core.write_bytes(b"\0not a program\0")
        core.chmod(0o755)
        await self.assert_core_error(core, names_wheels=False)


if __name__ == "__main__":
    unittest.main()
