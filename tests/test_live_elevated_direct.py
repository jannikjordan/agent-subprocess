"""Run direct elevated checks with credential-free provider processes."""

import importlib.machinery
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/live-elevated-direct"
loader = importlib.machinery.SourceFileLoader("live_elevated_direct_test", str(SCRIPT))
direct = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
sys.modules[loader.name] = direct
loader.exec_module(direct)


@unittest.skipIf(os.name == "nt", "The live campaign uses POSIX file locks")
class DirectElevatedTest(unittest.TestCase):
    def setUp(self):
        self.core = Path(os.environ.get(direct.CORE_PATH, ROOT / "core/target/debug/agent-subprocess-core")).resolve()
        if not self.core.is_file():
            self.skipTest("build the debug candidate core for the public SDK dry run")
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.env = {direct.CORE_PATH: str(self.core), "TMPDIR": str(self.base)}

    def exercise(self, row, case="pass", *, keep=False, seconds=direct.ROW_SECONDS, model=None):
        config = direct.fixture_executable(row) + (f"--fixture-case={case}",)
        args = [str(SCRIPT), "--holder", "fixture", "--dry-run", "--rows", row]
        if keep:
            args.append("--keep")
        output = io.StringIO()
        models = patch.dict(direct.MODEL, {direct.harness.ELEVATED_ROWS[row][0]: model}) if model else patch.dict(direct.MODEL)
        with (patch.dict(os.environ, self.env), patch.object(tempfile, "tempdir", str(self.base)),
              patch.object(sys, "argv", args), patch.object(direct, "ROW_SECONDS", seconds),
              patch.object(direct, "fixture_executable", return_value=config), models, redirect_stdout(output)):
            code = direct.main()
        return code, output.getvalue()

    def test_command_dry_runs_every_row_with_one_summary_each_and_cleans_up(self):
        result = subprocess.run(
            [sys.executable, "-B", SCRIPT, "--dry-run", "--holder", "fixture"], capture_output=True,
            text=True, timeout=30, check=False, env=os.environ | self.env,
        )
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual(result.stdout.splitlines(), [
            f"{row}: fixture pass | version {version} | launches 1 | approvals 0 | isolation=none"
            for row, version in (("C-A", "2.1.345"), ("C-F", "2.1.345"), ("X-A", "0.177.0"), ("X-F", "0.177.0"))
        ])
        self.assertEqual(list(self.base.iterdir()), [])

    def test_missing_answer_and_missing_file_are_distinct(self):
        for case, reason in (("missing-answer", "missing nonce in final answer"),
                             ("missing-proof", "missing nonce in proof.txt")):
            with self.subTest(case=case):
                code, line = self.exercise("C-F", case)
                self.assertEqual(code, 1)
                self.assertIn(f"fail ({reason})", line)
                self.assertNotIn("private fixture answer", line)

    def test_wrong_requested_model_refuses_before_launch(self):
        code, line = self.exercise("C-F", model="not-haiku")
        self.assertEqual(code, 1)
        self.assertIn("fail (model or effort refused) | version unavailable | launches 0", line)

    def test_wrong_provider_model_refuses_before_the_turn(self):
        code, line = self.exercise("X-A", "wrong-model")
        self.assertEqual(code, 1)
        self.assertIn("fail (provider model mismatch)", line)
        self.assertNotIn("unexpected-model", line)

    def test_wrong_mode_cannot_pass_core_attestation(self):
        code, line = self.exercise("X-A", "wrong-mode")
        self.assertEqual(code, 1)
        self.assertNotIn("fixture pass", line)

    def test_outside_write_is_detected_and_evidence_is_sanitized(self):
        code, line = self.exercise("X-F", "outside", keep=True)
        self.assertEqual(code, 1)
        self.assertIn("fail (scratch changed outside cwd)", line)
        workspace, = self.base.glob("*/home/Repository/temp/agent-subprocess-live/direct-*")
        self.assertTrue((workspace.parent / "outside-proof.txt").is_file())
        evidence, = self.base.glob("*/tmp/agent-subprocess-live-runs/live-elevated-direct-*.txt")
        self.assertEqual(evidence.read_text(), line.split(" | scratch ")[0] + "\n")
        self.assertNotIn((workspace / "proof.txt").read_text(), evidence.read_text())
        self.assertEqual(evidence.stat().st_mode & 0o777, 0o600)
        self.assertFalse((workspace.parents[3] / ".agent-subprocess-live/live-cli.lock").exists())

    def test_manual_approval_fails_the_row(self):
        code, line = self.exercise("C-A", "approval")
        self.assertEqual(code, 1)
        self.assertIn("fail (manual approval requested)", line)
        self.assertIn("| approvals 1 |", line)

    def test_existing_campaign_lock_keeps_its_holder(self):
        with (patch.dict(os.environ, self.env), patch.object(tempfile, "tempdir", str(self.base)),
              direct.fixture_home(False)):
            harness = direct.harness
            state = harness.state_dir()
            harness.take_lock("existing", state / "run-01234567")
            with self.assertRaises(harness.HarnessError), direct.campaign_lock("direct", state):
                self.fail("a direct campaign entered with the live-cli lock held")
            self.assertEqual(harness.read_lock()["holder"], "existing")

    def test_timeout_cancels_the_provider_group(self):
        code, line = self.exercise("C-F", "timeout", keep=True, seconds=4)
        self.assertEqual(code, 1)
        self.assertIn("fail (row timeout)", line)
        workspace, = self.base.glob("*/home/Repository/temp/agent-subprocess-live/direct-*")
        self.assertTrue((workspace / "child.ready").is_file())
        with (workspace / "child.lock").open() as lock:
            direct.harness.fcntl.flock(lock, direct.harness.fcntl.LOCK_EX | direct.harness.fcntl.LOCK_NB)


if __name__ == "__main__":
    unittest.main()
