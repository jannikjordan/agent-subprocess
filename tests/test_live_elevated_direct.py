"""Run direct elevated checks with credential-free provider processes."""

import importlib.machinery
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager, redirect_stdout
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
            for row, version in (("C-A", "2.1.346"), ("C-F", "2.1.346"), ("X-A", "0.177.4"), ("X-F", "0.177.4"))
        ])
        self.assertEqual(list(self.base.iterdir()), [])

    def test_keep_requires_dry_run(self):
        result = subprocess.run(
            [sys.executable, "-B", SCRIPT, "--keep", "--holder", "fixture"], capture_output=True,
            text=True, timeout=5, check=False, env=os.environ | self.env,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--keep requires --dry-run", result.stderr)
        self.assertEqual(list(self.base.iterdir()), [])

    def test_missing_answer_and_missing_file_are_distinct(self):
        for case, reason in (("missing-answer", "final answer did not match nonce"),
                             ("extra-answer", "final answer did not match nonce"),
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

    def test_unverified_cli_version_refuses_before_inventory(self):
        for row, version in (("C-F", "2.1.345"), ("X-A", "0.177.0")):
            with self.subTest(row=row), patch.object(direct, "Client") as client:
                code, line = self.exercise(row, "wrong-version")
                self.assertEqual(code, 1)
                self.assertIn(f"fail (CLI version lacks verified launch controls) | version {version} | launches 0", line)
                client.assert_not_called()

    def test_answer_delta_after_the_nonce_prevents_a_pass(self):
        code, line = self.exercise("X-A", "late-answer-delta")
        self.assertEqual(code, 1)
        self.assertIn("fail (final answer did not match nonce)", line)

    def test_wrong_provider_model_refuses_before_the_turn(self):
        code, line = self.exercise("X-A", "wrong-model")
        self.assertEqual(code, 1)
        self.assertIn("fail (provider model mismatch)", line)
        self.assertNotIn("unexpected-model", line)

    def test_codex_refuses_wrong_effort_and_persistent_thread_before_the_turn(self):
        for case, reason in (("wrong-effort", "provider effort mismatch"),
                             ("persistent-thread", "provider did not attest ephemeral session")):
            with self.subTest(case=case):
                code, line = self.exercise("X-A", case)
                self.assertEqual(code, 1)
                self.assertIn(f"fail ({reason})", line)

    def test_rejects_unrelated_or_failed_proof_events(self):
        for row in ("C-F", "X-F"):
            for case, reason in (("wrong-tool", "unexpected proof tool"), ("failed-tool", "proof tool did not succeed")):
                with self.subTest(row=row, case=case):
                    code, line = self.exercise(row, case)
                    self.assertEqual(code, 1)
                    self.assertIn(f"fail ({reason})", line)

    def test_codex_rejects_shell_proof(self):
        code, line = self.exercise("X-A", "shell-tool")
        self.assertEqual(code, 1)
        self.assertIn("fail (unexpected proof tool)", line)

    def test_managed_claude_account_is_refused_before_open(self):
        code, line = self.exercise("C-F", "managed-login")
        self.assertEqual(code, 1)
        self.assertIn("fail (default personal login unverified)", line)
        self.assertIn("| launches 0 |", line)

    def test_claude_refuses_cached_managed_policy_before_any_cli_launch(self):
        @contextmanager
        def cached_policy(keep):
            with fixture_home(keep):
                (Path.home() / ".claude/remote-settings.json").symlink_to("missing-policy")
                yield

        fixture_home = direct.fixture_home
        with (patch.object(direct, "fixture_home", cached_policy),
              patch.object(direct, "check_cli_version") as version,
              patch.object(direct, "Client") as client):
            code, line = self.exercise("C-F")
        self.assertEqual(code, 1)
        self.assertIn("fail (Claude managed policy cache present) | version unavailable | launches 0", line)
        version.assert_not_called()
        client.assert_not_called()

    def test_codex_accepts_global_instructions_and_disables_configured_mcp(self):
        with (patch.dict(os.environ, self.env), patch.object(tempfile, "tempdir", str(self.base)),
              direct.fixture_home(False)):
            workspace = direct.scratch_root() / "direct-test"
            workspace.mkdir()
            plan = direct.NativePlan("codex", workspace.parent, Path.home(), Path(sys.executable))
            (plan.store / "config.toml").write_text('[mcp_servers."fixture.name"]\ncommand = "unused"\n')
            (plan.store / "AGENTS.md").touch()
            (plan.store / "AGENTS.override.md").touch()
            self.assertIn('mcp_servers={"fixture.name"={enabled=false}}', direct.codex_controls(plan, workspace))
            rules = plan.store / "rules"
            rules.mkdir()
            (rules / "default.rules").touch()
            with self.assertRaisesRegex(direct.Gate, "rules present"):
                direct.codex_controls(plan, workspace)
            (rules / "default.rules").unlink()
            (workspace / ".codex").mkdir()
            with self.assertRaisesRegex(direct.Gate, "project configuration present"):
                direct.codex_controls(plan, workspace)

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
        self.assertNotIn((workspace / "proof.txt").read_text().strip(), evidence.read_text())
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

    def test_stale_finish_cannot_release_a_replacement_campaign(self):
        harness = direct.harness
        with (patch.dict(os.environ, self.env), patch.object(tempfile, "tempdir", str(self.base)),
              direct.fixture_home(False)):
            state = harness.state_dir()
            harness.take_lock("same-holder", state / "run-01234567")
            file_lock = harness.file_lock

            @contextmanager
            def replace_before_lock(*args):
                harness.release_lock()
                harness.take_lock("same-holder", state / "run-89abcdef")
                with file_lock(*args) as fd:
                    yield fd

            with (patch.object(harness, "file_lock", replace_before_lock),
                  self.assertRaisesRegex(harness.HarnessError, "campaign changed")):
                harness.finish("same-holder", False)
            self.assertEqual(harness.read_lock()["run"], str(state / "run-89abcdef"))

    def test_existing_scratch_requires_marker_and_private_mode(self):
        root = self.base / "scratch"
        root.mkdir(mode=0o700)
        with patch.object(direct.harness, "codex_workspace", return_value=root):
            with self.assertRaises(direct.harness.HarnessError):
                direct.scratch_root()
            (root / direct.harness.MARKER).write_text(direct.harness.MARKER_TEXT)
            root.chmod(0o755)
            with self.assertRaisesRegex(direct.harness.HarnessError, "mode 0700"):
                direct.scratch_root()
            root.chmod(0o700)
            self.assertEqual(direct.scratch_root(), root)

    def test_cleanup_removes_replacement_symlink_without_following_it(self):
        root = self.base / "scratch"
        root.mkdir()
        target = self.base / "target"
        target.mkdir()
        (target / "sentinel").touch()

        async def replace(workspace, *_):
            shutil.rmtree(workspace)
            workspace.symlink_to(target, target_is_directory=True)

        with patch.object(direct, "run_session", replace):
            direct.run_row(root, "C-F", direct.Evidence(), True, False)
        self.assertEqual(list(root.iterdir()), [])
        self.assertTrue((target / "sentinel").is_file())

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
