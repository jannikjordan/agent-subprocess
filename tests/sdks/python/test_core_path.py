"""The core that platform wheels bundle, as the installed package sees it."""

import asyncio
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import _binaries
import _scenarios
import agent_subprocess
from _binaries import EXPECT_CORE
from _repository import PACKAGE_SCRIPT
from agent_subprocess import Client, Prompt, RunRequest, Session, _core_path
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import core_transport as _core_transport, locate as _locate
from agent_subprocess._codec.outbound import MAX_OUTBOUND_FRAME_BYTES, _deadline
from agent_subprocess._codec.errors import WireError

# The release scripts check a launched core the same way.
SPEC = importlib.util.spec_from_file_location("package_script", PACKAGE_SCRIPT)
package = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(package)


class CorePathTest(unittest.TestCase):
    """The package-data core, whatever the override says for the other tests."""

    def setUp(self):
        environment = patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        os.environ.pop(_locate.CORE_PATH_VARIABLE, None)

    def test_core_is_package_data_or_absent(self):
        path = _core_path()
        if path is None:
            self.assertFalse(EXPECT_CORE, "the installed wheel bundles no core")
            return
        package = os.path.dirname(os.path.realpath(agent_subprocess.__file__))
        self.assertEqual(path, path.resolve())
        self.assertEqual(str(path.parent), os.path.join(package, "_core"))
        self.assertEqual(path.name, _locate.CORE_NAME)

    def test_bundled_core_says_hello_with_the_package_version(self):
        if _core_path() is None:
            self.skipTest("no bundled core in this install")
        with redirect_stdout(io.StringIO()):
            package.launch()


class ResolveCoreTest(unittest.TestCase):
    """`resolve_core` reads the override or the package data, never PATH."""

    def resolve(self, value):
        # A plain mapping, because os.environ itself refuses a NUL.
        environment = {} if value is None else {_locate.CORE_PATH_VARIABLE: value}
        with patch.object(_locate.os, "environ", environment):
            return _locate.resolve_core()

    def test_without_an_override_the_package_data_core_is_chosen(self):
        package = Path(_locate.__file__).resolve().parents[1]
        self.assertEqual(self.resolve(None), package / "_core" / _locate.CORE_NAME)

    def test_an_absolute_override_is_taken_as_given(self):
        path = Path(tempfile.gettempdir()).resolve() / "core"
        self.assertEqual(self.resolve(str(path)), path)

    def test_a_malformed_override_raises(self):
        # A rooted path without a drive is relative on Windows.
        for value in ("", "relative/core", "core", "/core\0x", "\\core.exe", "C:core.exe"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                self.resolve(value)


class UnusableCoreTest(unittest.IsolatedAsyncioTestCase):
    """A core that cannot start settles as core_error, naming it and the release wheels."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    async def outcome(self, core):
        operation = _requests.RunOperation(
            "run-1", RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=5), tags_fit=None)
        events = []
        transport = _core_transport.CoreTransport(core, operation, events.append)
        finished = await asyncio.wait_for(transport.result(), 5)
        await asyncio.wait_for(transport.closed(), 5)
        self.assertEqual(events, [])
        return finished.result

    async def assert_core_error(self, core):
        result = await self.outcome(core)
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))
        self.assertIn(str(core), result.error.message)
        self.assertIn("platform wheel", result.error.message)

    async def test_a_missing_override_is_a_core_error_even_with_a_core_on_path(self):
        decoys = self.root / "bin"
        decoys.mkdir()
        decoy = decoys / _locate.CORE_NAME
        decoy.write_bytes(Path(sys.executable).read_bytes() if os.name == "nt" else b"#!/bin/sh\n")
        decoy.chmod(0o755)
        with patch.dict(os.environ, {"PATH": f"{decoys}{os.pathsep}{os.environ.get('PATH', '')}"}):
            await self.assert_core_error(self.root / "missing" / _locate.CORE_NAME)

    async def test_a_directory_is_a_core_error(self):
        await self.assert_core_error(self.root)

    @unittest.skipIf(os.name == "nt", "Windows has no execute permission bit")
    async def test_a_file_without_execute_permission_is_a_core_error(self):
        core = self.root / "core"
        core.write_bytes(b"#!/bin/sh\n")
        core.chmod(0o644)
        await self.assert_core_error(core)

    async def test_a_missing_package_data_core_is_a_core_error(self):
        with patch.object(_locate, "__file__", str(self.root / "agent_subprocess" / "_transport" / "locate.py")):
            with patch.dict(os.environ):
                os.environ.pop(_locate.CORE_PATH_VARIABLE, None)
                core = _locate.resolve_core()
        self.assertEqual(core, self.root / "agent_subprocess" / "_core" / _locate.CORE_NAME)
        await self.assert_core_error(core)

    async def test_a_file_the_os_cannot_launch_is_a_core_error(self):
        core = self.root / _locate.CORE_NAME
        core.write_bytes(b"\0not a program\0")
        core.chmod(0o755)
        await self.assert_core_error(core)

    async def blocked_launch(self, interrupt, deadline=5):
        """A launch that fails only after `interrupt` ran: the interruption wins."""
        operation = _requests.RunOperation(
            "run-1", RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=deadline), tags_fit=None)
        release = asyncio.Event()

        async def blocked(transport):
            await release.wait()
            raise OSError("launch failed late")

        with patch.object(_core_transport.CoreTransport, "_open", blocked):
            transport = _core_transport.CoreTransport(Path(sys.executable), operation, lambda value: None)
            await interrupt(transport)
            release.set()
            finished = await asyncio.wait_for(transport.result(), 5)
            await asyncio.wait_for(transport.closed(), 5)
        return finished.result.error.code

    async def test_a_launch_failing_after_cancel_stays_cancelled(self):
        async def cancel(transport):
            await asyncio.sleep(0.05)
            transport.cancel()

        self.assertEqual(await self.blocked_launch(cancel), "cancelled")

    async def test_a_launch_failing_after_the_deadline_stays_timed_out(self):
        self.assertEqual(await self.blocked_launch(lambda _: asyncio.sleep(0.3), deadline=0.1), "timeout")


class PublicWiringTest(unittest.IsolatedAsyncioTestCase):
    """`Client` and a directly built `Session` both resolve the core through `resolve_core`."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=5)

    def core(self, value: str):
        return patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: value})

    async def test_a_malformed_override_raises_from_both_constructors(self):
        for value in ("", "relative/core"):
            with self.subTest(value=value), self.core(value):
                with self.assertRaises(ValueError):
                    Client()
                with self.assertRaises(ValueError):
                    Session(self.request, None)

    async def test_a_core_that_cannot_launch_is_a_core_error_from_both(self):
        missing = str(self.root / "missing" / _locate.CORE_NAME)
        with self.core(missing):
            client = Client()
            session = Session(self.request, None)
        for result in (await client.run(self.request), await session.wait()):
            self.assertEqual((result.status, result.error.code), ("failed", "core_error"))
            self.assertIn(missing, result.error.message)
        for info in await client.list_providers():
            self.assertEqual(info.error.code, "core_error")
            self.assertIn(missing, info.error.message)


class TestBinaryLookupTest(unittest.TestCase):
    """An override wins over a build that cached both fakes, in either order."""

    def test_one_override_beats_the_cache_for_its_fake_only(self):
        with tempfile.TemporaryDirectory() as directory:
            built = {name: Path(directory, name).resolve() for name in ("fake-cli", "fake-core", "override")}
            for file in built.values():
                file.write_bytes(b"")
            lookups = {"fake-cli": _binaries.fake_cli, "fake-core": _binaries.fake_core}
            variables = {"fake-cli": _binaries.FAKE_CLI_VARIABLE, "fake-core": _binaries.FAKE_CORE_VARIABLE}
            for overridden in lookups:
                for order in (list(lookups), list(reversed(lookups))):
                    environment = {key: value for key, value in os.environ.items() if key not in variables.values()}
                    environment[variables[overridden]] = str(built["override"])
                    cache = {"fake-cli": built["fake-cli"], "fake-core": built["fake-core"]}
                    # The cache exists only in the optional mode, where tests may build.
                    with self.subTest(overridden=overridden, order=order), patch.dict(
                        os.environ, environment, clear=True
                    ), patch.dict(_binaries._built, cache, clear=True), patch.object(_binaries, "REQUIRED", False):
                        for name in order:
                            expected = built["override"] if name == overridden else built[name]
                            self.assertEqual(lookups[name](), expected, name)

    def test_a_staged_fake_cli_does_not_stand_in_for_the_core(self):
        # A checkout with a staged fake and no core override still requires
        # the core: the shared fixture entry point `install_fake` asks
        # `real_core`, which builds the debug core instead of returning with
        # the fake.
        with tempfile.TemporaryDirectory() as directory:
            staged = Path(directory, "fake-cli").resolve()
            staged.write_bytes(b"")
            built = Path(directory, "core").resolve()
            environment = {
                key: value for key, value in os.environ.items() if key != _binaries.DEBUG_CORE_VARIABLE
            }
            environment[_binaries.FAKE_CLI_VARIABLE] = str(staged)
            builds = []

            def build(cargo):
                builds.append(cargo)
                _binaries._built["agent-subprocess-core"] = built
                os.environ.setdefault(_binaries.DEBUG_CORE_VARIABLE, str(built))

            with (
                patch.dict(os.environ, environment, clear=True),
                patch.dict(_binaries._built, {}, clear=True),
                patch.object(_binaries, "EXPECT_CORE", False),
                # Building is the optional mode's path; CI runs in required mode.
                patch.object(_binaries, "REQUIRED", False),
                patch.object(_binaries.shutil, "which", return_value="cargo"),
                patch.object(_binaries, "_build", build),
            ):
                self.assertEqual(_binaries.fake_cli(), staged)
                self.assertEqual(builds, [], "the staged fake needs no build")
                launcher = _scenarios.install_fake(Path(directory), "codex", {})
                self.assertEqual(launcher[0], str(staged))
                self.assertEqual(len(builds), 1, "the fixture did not require the core")
                self.assertEqual(os.environ[_binaries.DEBUG_CORE_VARIABLE], str(built))


class RequestFrameTest(unittest.TestCase):
    """The request is encoded once, and its size never changes with the deadline."""

    def request(self, text, executable=None):
        operation = _requests.RunOperation(
            "run-1", RunRequest("codex", Path(tempfile.gettempdir()), Prompt.text(text)), executable, tags_fit=None)
        return _deadline(operation.budget), _requests._request_frame(operation)

    def test_a_frame_of_exactly_8_mib_is_sent_whatever_the_deadline(self):
        _, small = self.request("x")
        text = "x" * (MAX_OUTBOUND_FRAME_BYTES - len(small) + 1)
        budget, frame = self.request(text)
        self.assertEqual(len(frame), MAX_OUTBOUND_FRAME_BYTES)
        for seconds in (budget, 0.1 + 0.2, 1e-300, 1.7976931348623157e308):
            self.assertEqual(len(frame.stamp(seconds)), MAX_OUTBOUND_FRAME_BYTES, seconds)
        with self.assertRaises(WireError):
            self.request(text + "x")

    def test_a_path_like_executable_is_converted_once(self):
        class Changing:
            calls = 0

            def __fspath__(self):
                Changing.calls += 1
                # Absolute on every platform, so it reaches the frame as given.
                return os.path.join(os.path.abspath(os.sep), "opt", f"codex-{Changing.calls}")

        _, frame = self.request("Synthetic.", Changing())
        self.assertEqual(Changing.calls, 1)
        executable = json.loads(frame.stamp(2.5))["executable"]
        self.assertEqual(executable, [os.path.join(os.path.abspath(os.sep), "opt", "codex-1")])


if __name__ == "__main__":
    unittest.main()
