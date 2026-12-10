"""Exercise the example checker's workspace and home isolation."""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class ExampleCheckerTest(unittest.TestCase):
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
