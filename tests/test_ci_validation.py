import os
import shutil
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

    def test_stale_dispatch_is_rejected_before_fetching_ci_evidence(self):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_SHA=OLDER):
            with patch.object(ci, "api") as api:
                with self.assertRaisesRegex(ValueError, "Dispatch tested"):
                    ci.verify_ci(REPO, 17, "main", MAIN, 77)
                api.assert_not_called()


def release_pr():
    return {
        "number": 17,
        "head": {"sha": MAIN, "ref": "release/1.2.3", "repo": {"full_name": REPO}},
        "base": {"ref": "main"},
        "merged": False,
    }


def suite(run_id, start, **updates):
    return {
        "id": run_id,
        "run_attempt": 1,
        "run_started_at": f"2026-12-17T22:{start:02}:00Z",
        "check_suite_id": run_id + 100,
        "status": "completed",
        "conclusion": "success",
        "event": "pull_request",
        "head_repository": {"full_name": REPO},
        "head_branch": "release/1.2.3",
        "head_sha": MAIN,
        "pull_requests": [release_pr()],
        "display_title": "Release checks / PR 17 / main",
        **updates,
    }


class ApprovalTest(unittest.TestCase):
    def test_matches_the_triggering_pr_and_base_on_shared_heads(self):
        main = suite(1, 1)
        manual = suite(2, 2, event="workflow_dispatch", pull_requests=[])
        legacy = suite(3, 3, display_title="Older release workflow")
        fork = suite(4, 4, status="queued", head_repository={"full_name": "fork/repo"})
        other = suite(5, 5, status="queued", display_title="Release checks / PR 21 / main")
        dev = suite(6, 6, status="queued", display_title="Release checks / PR 17 / dev")
        ambiguous = suite(7, 7, display_title="Ambiguous", pull_requests=[release_pr(), {"number": 21}])
        legacy_dispatch = suite(8, 8, event="workflow_dispatch", display_title="Older dispatch", pull_requests=[])
        other_link = suite(9, 9, status="queued", pull_requests=[{**release_pr(), "number": 21}])
        dev_link = suite(10, 10, status="queued", pull_requests=[{**release_pr(), "base": {"ref": "dev"}}])
        with patch.object(ci, "paged", return_value=[
            fork, other, dev, ambiguous, main, manual, legacy, legacy_dispatch, other_link, dev_link,
        ]):
            self.assertEqual(ci.relevant_runs(REPO, release_pr()), [main, manual, legacy])

    def test_legacy_dispatch_requires_an_api_link_to_the_exact_pr_base_and_head(self):
        def legacy(run_id, links):
            return suite(
                run_id, run_id, event="workflow_dispatch", display_title="Older dispatch",
                pull_requests=links,
            )

        correct = legacy(1, [release_pr()])
        missing = legacy(2, [])
        other_pr = legacy(3, [{**release_pr(), "number": 21}])
        other_base = legacy(4, [{**release_pr(), "base": {"ref": "dev"}}])
        other_sha = legacy(5, [{**release_pr(), "head": {**release_pr()["head"], "sha": OLDER}}])
        ambiguous = legacy(6, [release_pr(), {**release_pr(), "number": 21}])
        with patch.object(ci, "paged", return_value=[
            missing, other_pr, other_base, other_sha, ambiguous, correct,
        ]):
            self.assertEqual(ci.relevant_runs(REPO, release_pr()), [correct])

    def test_active_suite_blocks_a_previous_green_verdict(self):
        for status in ("queued", "pending", "waiting", "in_progress", "requested"):
            with self.subTest(status=status), patch.object(ci, "attempt_verdict") as verdict:
                runs = [suite(1, 1), suite(2, 2, status=status)]
                self.assertEqual(ci.verdict_state(REPO, runs, MAIN), "pending")
                verdict.assert_not_called()

    def test_latest_start_uses_its_own_verdict_even_with_an_earlier_green(self):
        earlier_green = suite(2, 1)
        latest_red = suite(1, 2, conclusion="failure")
        jobs = [{"name": "ci-ok (main)", "check_run_url": "https://api.github.com/check-runs/57"}]
        with (
            patch.object(ci, "paged", return_value=jobs) as paged,
            patch.object(ci, "api", return_value={
                "name": "ci-ok (main)", "app": {"id": 15368}, "head_sha": MAIN,
                "check_suite": {"id": 101}, "conclusion": "failure",
            }) as api,
        ):
            self.assertEqual(ci.verdict_state(REPO, [earlier_green, latest_red], MAIN), "failure")
        paged.assert_called_once_with(REPO, "actions/runs/1/attempts/1/jobs", "jobs")
        api.assert_called_once_with(REPO, "check-runs/57")

    def test_missing_completed_verdict_never_uses_an_earlier_green(self):
        with patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict:
            self.assertEqual(ci.verdict_state(REPO, [suite(1, 1), suite(2, 2)], MAIN), "missing")
            self.assertEqual(verdict.call_count, 1)

    def test_cancelled_first_attempt_blocks_an_earlier_green_suite(self):
        cancelled = suite(2, 2, conclusion="cancelled")
        earlier = suite(1, 1)
        with patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict:
            self.assertEqual(ci.verdict_state(REPO, [earlier, cancelled], MAIN), "cancelled")
        verdict.assert_called_once_with(REPO, cancelled, MAIN)

    def test_cancelled_rerun_without_any_prior_verdict_blocks(self):
        first = suite(1, 1, conclusion="cancelled")
        rerun = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, None, "success"]) as verdict,
            patch.object(ci, "api", return_value=first),
        ):
            self.assertEqual(ci.verdict_state(REPO, [suite(2, 2), rerun], MAIN), "cancelled")
        self.assertEqual(verdict.call_count, 2)

    def test_cancelled_rerun_without_a_verdict_can_use_the_previous_green(self):
        previous = suite(1, 1)
        cancelled = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict,
            patch.object(ci, "api", return_value=previous) as api,
        ):
            self.assertEqual(ci.verdict_state(REPO, [cancelled], MAIN), "success")
        api.assert_called_once_with(REPO, "actions/runs/1/attempts/1")
        self.assertEqual([call.args[1] for call in verdict.call_args_list], [cancelled, previous])

    def test_cancelled_rerun_does_not_skip_an_intervening_failed_suite(self):
        cancelled = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, "success", "failure"]) as verdict,
            patch.object(ci, "api", return_value=suite(1, 1)),
        ):
            self.assertEqual(ci.verdict_state(REPO, [cancelled, suite(2, 2)], MAIN), "failure")
        self.assertEqual(verdict.call_args.args[1]["id"], 2)

    def test_approval_rechecks_the_suite_after_reading_green_verdict(self):
        approval = {"id": 8, "state": "APPROVED", "author_association": "OWNER",
                    "commit_id": MAIN, "user": {"login": "jannikjordan"}}
        with (
            patch.object(ci, "release_pr", return_value=release_pr()),
            patch.object(ci, "paged", return_value=[approval]),
            patch.object(ci, "relevant_runs", side_effect=[[suite(1, 1)], [suite(2, 2, conclusion="failure")]]),
            patch.object(ci, "attempt_verdict", return_value="success"),
        ):
            self.assertEqual(ci.approval_state(REPO, 17, MAIN, 8), "pending")


@unittest.skipUnless(shutil.which("ruby"), "workflow input detection uses Ruby on the runner")
class RetargetInputTest(unittest.TestCase):
    def test_inspects_the_head_dispatch_input_declarations(self):
        workflows = Path(__file__).resolve().parents[1] / ".github" / "workflows"
        router = (workflows / "retarget-release-checks.yml").read_text("utf-8")
        # Run the same parser shipped inside the metadata-only routing job.
        parser = router.split("ruby -rpsych -e '", 1)[1].split("'", 1)[0]
        for yaml, expected in (
            ((workflows / "release-checks.yml").read_text("utf-8"), "pr-base"),
            ('"on": {workflow_dispatch: {inputs: {pr: {type: string}}}}', "pr"),
            ("on: {workflow_dispatch: {inputs: {base: {type: string}}}}", "none"),
            ("on: {workflow_dispatch: null, workflow_call: {inputs: {pr: {type: string}}}}", "none"),
            ("on: [pull_request, workflow_dispatch]", "none"),
            ("on: pull_request", "none"),
        ):
            with self.subTest(expected=expected, workflow=yaml[:96]):
                response = subprocess.run(
                    ["ruby", "-rpsych", "-e", parser], input=yaml, text=True, capture_output=True, check=True,
                )
                self.assertEqual(response.stdout.strip(), expected)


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
