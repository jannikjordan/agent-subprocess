"""Exercise the example checker's workspace and home isolation."""

import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest.mock import patch

from scripts import check_examples


def clean_directory() -> tempfile.TemporaryDirectory:
    """A scratch root the checker itself accepts.

    The checker refuses every directory below a provider config folder, and a
    profile with a real Codex install has one, so the default temp directory
    is not a fixture root there.
    """
    return check_examples.staging_directory()


class ExampleCheckerTest(unittest.TestCase):
    def test_examples_can_stage_below_a_traversal_only_parent(self):
        listdir = os.listdir
        with clean_directory() as temporary:
            root = Path(temporary).resolve()
            parent = root / "traversal-only"
            usable = parent / "temp"
            usable.mkdir(parents=True)
            fallback = root / "fallback"
            fallback.mkdir()

            def restricted_listdir(directory):
                if directory == parent:
                    raise PermissionError("The fixture permits traversal but denies listing.")
                return listdir(directory)

            environment = {"TMPDIR": str(usable), "TEMP": str(fallback), "TMP": ""}
            with (
                patch.dict(os.environ, environment),
                patch.object(os, "listdir", side_effect=restricted_listdir),
                check_examples.staging_directory() as staging,
            ):
                self.assertEqual(Path(staging).parent, usable)

    def test_examples_use_a_clean_profile_temp_when_system_temp_is_denied(self):
        create = tempfile.TemporaryDirectory
        with clean_directory() as temporary:
            root = Path(temporary).resolve()
            configured = root / "configured"
            unsafe = configured / "temp"
            unsafe.mkdir(parents=True)
            (configured / ".codex").mkdir()
            profile = root / "profile"
            usable = profile / "AppData" / "Local" / "Temp"
            usable.mkdir(parents=True)
            denied = root / "denied"
            denied.mkdir()

            def create_stage(*, dir):
                if dir != usable:
                    raise PermissionError("Temporary directory denied by the fixture.")
                return create(dir=dir)

            def load(examples):
                self.assertTrue(examples.is_relative_to(usable))
                self.assertEqual(Path.home(), examples.parents[1])
                return unittest.TestSuite([unittest.FunctionTestCase(lambda: None)])

            for first, attempted in ((unsafe, [usable]), (denied, [denied, usable])):
                environment = {"TMPDIR": str(first), "TEMP": str(usable), "TMP": "",
                               "HOME": str(profile), "USERPROFILE": str(profile)}
                with (
                    self.subTest(first=first.name),
                    patch.dict(os.environ, environment),
                    patch.object(sys, "argv", ["check_examples.py"]),
                    patch.object(check_examples, "load", side_effect=load),
                    patch.object(tempfile, "TemporaryDirectory", side_effect=create_stage) as staging,
                    redirect_stderr(io.StringIO()),
                ):
                    self.assertEqual(check_examples.main(), 0)
                    self.assertEqual([call.kwargs["dir"] for call in staging.call_args_list], attempted)

    def test_examples_are_confined_when_the_host_temp_is_inside_the_checkout(self):
        checker = Path(__file__).resolve().parents[1] / "scripts" / "check_examples.py"
        with tempfile.TemporaryDirectory() as temporary:
            home = Path(temporary).resolve()
            checkout = home / "checkout"
            host_temp = checkout / "temp"
            host_temp.mkdir(parents=True)
            (checkout / ".codex").mkdir()
            script = checkout / "scripts" / checker.name
            script.parent.mkdir()
            shutil.copyfile(checker, script)
            (checkout / "protocol" / "conformance" / "help").mkdir(parents=True)
            fixture = checkout / "examples" / "python" / "fixture"
            fixture.mkdir(parents=True)
            (fixture / "test_example.py").write_text('''
import os
import unittest
from pathlib import Path

class ConfinedExample(unittest.TestCase):
    def test_workspace_and_configuration_share_a_scratch_root(self):
        workspace = Path(__file__).resolve().parent
        root = workspace.parents[2]
        self.assertNotIn(Path(os.environ["SYNTHETIC_CHECKOUT"]), workspace.parents)
        self.assertEqual(Path.home(), root)
        self.assertEqual(Path(os.environ["CODEX_HOME"]), root / ".codex")
        self.assertEqual(Path(os.environ["CLAUDE_CONFIG_DIR"]), root / ".claude")
''', encoding="utf-8")
            env = {**os.environ, **dict.fromkeys(("HOME", "USERPROFILE"), str(home)),
                   **dict.fromkeys(("TMPDIR", "TEMP", "TMP"), str(host_temp)),
                   "SYNTHETIC_CHECKOUT": str(checkout)}
            run = subprocess.run([sys.executable, str(script)], env=env, capture_output=True, text=True, timeout=30)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertIn("Ran 1 test", run.stderr)
