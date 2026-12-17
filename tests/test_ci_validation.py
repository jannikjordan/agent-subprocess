import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import ci_validation as ci  # noqa: E402

REPO = "example/agent-subprocess"
MAIN = "a" * 40
OLDER = "b" * 40


def sync_pr(sha=MAIN, *, merged=False):
    return {
        "number": 7,
        "head": {"sha": sha, "ref": "sync/main", "repo": {"full_name": REPO}},
        "base": {"ref": "dev"},
        "user": {"login": "github-actions[bot]"},
        "state": "closed" if merged else "open",
        "merged": merged,
        "mergeable": True,
        "auto_merge": {"merge_method": "merge"},
    }


class InventoryTest(unittest.TestCase):
    def test_inventory_covers_every_required_leg(self):
        main = ci.required_jobs("main", False)
        self.assertEqual(len(main), 17)
        self.assertEqual(len(set(main)), len(main))
        self.assertEqual(ci.required_jobs("dev", True), main)
        dev = ci.required_jobs("dev", False)
        self.assertEqual(len(dev), 6)
        self.assertTrue(all(name.startswith("Offline fixtures (") for name in dev))
        self.assertIn("Build artifacts / Smoke (aarch64-pc-windows-msvc)", main)

    def test_aggregate_success_cannot_hide_red_missing_or_duplicate_legs(self):
        jobs = [{"name": name, "conclusion": "success"} for name in ci.required_jobs("main", False)]
        ci.verify_inventory(jobs, ci.required_jobs("main", False))
        for conclusion in ("skipped", "cancelled", "failure", None):
            with self.subTest(conclusion=conclusion):
                jobs[-1]["conclusion"] = conclusion
                with self.assertRaisesRegex(ValueError, "Build artifacts / Smoke"):
                    ci.verify_inventory(jobs, ci.required_jobs("main", False))
        jobs[-1]["conclusion"] = "success"
        for inventory in (jobs[:-1], [*jobs, jobs[-1]]):
            with self.assertRaisesRegex(ValueError, "missing, ambiguous or unsuccessful"):
                ci.verify_inventory(inventory, ci.required_jobs("main", False))

    def test_active_suite_blocks_a_previous_green_verdict(self):
        green = {"conclusion": "success"}
        for status in ("queued", "pending", "waiting", "in_progress", "requested"):
            with self.subTest(status=status):
                self.assertEqual(ci.verdict_state([{"status": status}], green), "pending")
        self.assertEqual(ci.verdict_state([{"status": "completed"}], green), "success")

    def test_stale_dispatch_is_rejected_before_fetching_ci_evidence(self):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_SHA=OLDER):
            with patch.object(ci, "api") as api:
                with self.assertRaisesRegex(ValueError, "Dispatch tested"):
                    ci.verify_ci(REPO, 17, "main", MAIN, 77)
                api.assert_not_called()


class SyncTest(unittest.TestCase):
    def test_a_reserved_name_alone_does_not_prove_ref_ownership(self):
        with patch.object(ci, "is_ancestor", return_value=False) as ancestor:
            self.assertFalse(ci.sync_ref_is_owned(OLDER, None, MAIN))
            ancestor.assert_called_once_with(OLDER, MAIN)
            self.assertTrue(ci.sync_ref_is_owned("", None, MAIN))
            self.assertTrue(ci.sync_ref_is_owned(OLDER, OLDER, MAIN))
        with patch.object(ci, "is_ancestor", return_value=True):
            self.assertTrue(ci.sync_ref_is_owned(OLDER, None, MAIN))

    def test_merged_pr_is_done_only_when_dev_contains_the_target(self):
        with patch.object(ci, "dev_contains", side_effect=[False, True]) as contains:
            self.assertEqual(ci.sync_pr_state(sync_pr(OLDER, merged=True), REPO, MAIN), "retry")
            self.assertEqual(ci.sync_pr_state(sync_pr(OLDER, merged=True), REPO, MAIN), "done")
            self.assertEqual([call.args for call in contains.call_args_list], [(MAIN,), (MAIN,)])

    def test_sync_needs_evidence_for_the_exact_head(self):
        self.assertTrue(ci.sync_needs_dispatch(None, MAIN))
        self.assertTrue(ci.sync_needs_dispatch({"head_sha": OLDER, "conclusion": "success"}, MAIN))
        self.assertTrue(ci.sync_needs_dispatch({"head_sha": MAIN, "conclusion": "skipped"}, MAIN))
        self.assertFalse(ci.sync_needs_dispatch({"head_sha": MAIN, "conclusion": "success"}, MAIN))

    def test_older_merge_is_retried_and_armed_pr_without_ci_gets_dispatched(self):
        with (
            patch.object(ci, "git", return_value=MAIN),
            patch.object(ci, "dev_contains", side_effect=[False, False]),
            patch.object(ci, "update_sync_pr", side_effect=[6, 7]) as update,
            patch.object(ci, "api", side_effect=[sync_pr(OLDER, merged=True), sync_pr(), sync_pr()]),
            patch.object(ci, "latest_verdict", return_value=None),
            patch.object(ci, "github") as gh,
        ):
            ci.sync_dev(REPO)
        self.assertEqual(update.call_count, 2)
        gh.assert_called_once_with(
            "workflow", "run", "release-checks.yml", "--repo", REPO,
            "--ref", "sync/main", "-f", "pr=7", "-f", "base=dev",
        )

    def test_divergent_ref_is_never_pushed(self):
        with (
            patch.object(ci, "paged", return_value=[]),
            patch.object(ci, "is_ancestor", return_value=False),
            patch.object(ci, "git", return_value=f"{OLDER}\t{ci.SYNC_REF}") as git,
        ):
            with self.assertRaisesRegex(ValueError, "Refusing to overwrite"):
                ci.update_sync_pr(REPO, MAIN)
        git.assert_called_once_with("ls-remote", "--refs", "origin", ci.SYNC_REF)

    def test_git_ancestry_errors_are_not_negative_results(self):
        result = subprocess.CompletedProcess(["git", "merge-base"], 128)
        with patch.object(ci.subprocess, "run", return_value=result):
            with self.assertRaises(subprocess.CalledProcessError):
                ci.is_ancestor(OLDER, MAIN)


if __name__ == "__main__":
    unittest.main()
