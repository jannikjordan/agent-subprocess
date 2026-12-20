import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import ci_validation as ci  # noqa: E402

REPO = "example/agent-subprocess"
MAIN = "a" * 40
OLDER = "b" * 40
CHILD = "c" * 40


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
        self.assertIn("Fixtures (ubuntu-24.04, Python 3.11)", dev)
        self.assertIn("Fixtures (macos-26, Python 3.15)", dev)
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

    def test_rejects_a_pr_that_changes_during_inventory_validation(self):
        env = dict(SYNC_HEAD="", NODE="false", DOTNET="false", PACKAGING="false",
                   CANDIDATE="success", FIXTURES="success", CLASSIFY="success", ARTIFACTS="skipped")
        jobs = [{"name": name, "conclusion": "success"} for name in ci.required_jobs("dev", False)]
        live = {"state": "open", "base": {"ref": "dev"}, "head": {"sha": MAIN}}
        with (patch.dict(os.environ, env, clear=True), patch.object(ci, "paged", return_value=jobs),
              patch.object(ci, "api", side_effect=[live, {**live, "head": {"sha": OLDER}}])):
            with self.assertRaisesRegex(ValueError, "Stale verdict"):
                ci.verify_ci(REPO, 17, "dev", MAIN, 77)

    def test_sync_inventory_requires_packaging_even_with_negative_classification(self):
        env = dict(SYNC_HEAD=CHILD, NODE="false", DOTNET="false", PACKAGING="false",
                   CANDIDATE="success", FIXTURES="success", CLASSIFY="success", ARTIFACTS="skipped")
        offline = [{"name": name, "conclusion": "success"} for name in ci.required_jobs("dev", False)]
        with (patch.dict(os.environ, env), patch.object(ci, "verify_pr_head"),
              patch.object(ci, "paged", return_value=offline)):
            with self.assertRaisesRegex(ValueError, "Build artifacts to conclude success"):
                ci.verify_ci(REPO, 7, "dev", CHILD, 50)
            with patch.dict(os.environ, ARTIFACTS="success"):
                with self.assertRaisesRegex(ValueError, "Required job missing.*Build artifacts"):
                    ci.verify_ci(REPO, 7, "dev", CHILD, 50)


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


@unittest.skipIf(os.name != "posix", "The release opener test requires POSIX Bash")
@unittest.skipUnless(all(shutil.which(tool) for tool in ("bash", "jq", "ruby")), "opener test uses Bash, jq, and Ruby")
class OpenReleaseTest(unittest.TestCase):
    def test_dispatches_checks_before_recovering_review_requests(self):
        workflow = Path(__file__).resolve().parents[1] / ".github/workflows/open-release-pr.yml"
        opener = subprocess.check_output([
            "ruby", "-rpsych", "-e",
            'puts Psych.safe_load(File.read(ARGV[0]))["jobs"]["open"]["steps"][0]["run"]',
            str(workflow),
        ], text=True)
        shell = r'''
          git() {
            case "$1" in
              check-ref-format) return 0 ;;
              ls-remote) printf '%s\trefs/heads/%s\n' "$HEAD_SHA" "$BRANCH" ;;
              *) return 1 ;;
            esac
          }
          gh() {
            case "$*" in
              "api repos/$GITHUB_REPOSITORY/compare/main...$HEAD_SHA --jq .ahead_by") echo 1 ;;
              "api --method GET repos/$GITHUB_REPOSITORY/pulls "*) printf '%s\n' "$PRS" ;;
              "api repos/$GITHUB_REPOSITORY/pulls/$PR") printf '%s\n' "$LIVE" ;;
              "api --paginate --slurp repos/$GITHUB_REPOSITORY/pulls/$PR/reviews")
                printf '%s\n' "$REVIEWS"
                return "$REVIEWS_RESULT"
                ;;
              "api --method POST repos/$GITHUB_REPOSITORY/pulls/$PR/requested_reviewers -f reviewers[]=$CODE_OWNER --silent")
                printf 'requested\n'
                return "$REQUEST_RESULT"
                ;;
              "api --method POST repos/$GITHUB_REPOSITORY/pulls "*) printf 'opened\n' >&2; echo "$PR" ;;
              "workflow run release-checks.yml "*) printf '%s\n' "$*" ;;
              *) return 1 ;;
            esac
          }
        ''' + opener
        pr = {"number": 17, "state": "open", "base": {"ref": "main"},
              "head": {"sha": MAIN, "repo": {"full_name": REPO}},
              "user": {"login": "github-actions[bot]"}, "requested_reviewers": []}
        approval = {"id": 1, "state": "APPROVED", "commit_id": MAIN, "user": {"login": ci.OWNER}}
        env = {**os.environ, "BRANCH": "release/1.2.3", "HEAD_SHA": MAIN, "PR": "17",
               "GITHUB_REPOSITORY": REPO, "GITHUB_REPOSITORY_OWNER": "example",
               "GITHUB_SERVER_URL": "https://github.com", "CODE_OWNER": ci.OWNER}
        dispatch = f"workflow run release-checks.yml --repo {REPO} --ref release/1.2.3 -f pr=17 -f base=main"
        for case, existing, pending, reviews, review_error, request_error, requested, warning in (
            ("new PR", False, False, [], False, False, False, ""),
            ("missing request", True, False, [], False, False, True, ""),
            ("pending owner", True, True, [], False, False, False, ""),
            ("current approval on later page", True, False, [[], [approval]], False, False, False, ""),
            ("stale approval", True, False, [[{**approval, "commit_id": OLDER}]], False, False, True, ""),
            ("dismissed approval", True, False, [[{**approval, "state": "DISMISSED"}]], False, False, True, ""),
            ("review lookup fails", True, False, [], True, False, False,
             "::warning::Could not read reviews for release PR #17."),
            ("request fails", True, False, [], False, True, True,
             "::warning::Could not request the code owner for release PR #17."),
        ):
            with self.subTest(case=case):
                live = {**pr, "requested_reviewers": [{"login": ci.OWNER}] if pending else []}
                result = subprocess.run(
                    ["bash", "-c", shell],
                    env={**env, "PRS": json.dumps([pr] if existing else []), "LIVE": json.dumps(live),
                         "REVIEWS": json.dumps(reviews), "REVIEWS_RESULT": str(int(review_error)),
                         "REQUEST_RESULT": str(int(request_error))},
                    text=True, capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "" if existing else "opened\n")
                self.assertEqual(result.stdout.splitlines(),
                                 [dispatch] + (["requested"] if requested else []) + ([warning] if warning else []))


@unittest.skipIf(os.name != "posix", "The publisher shell test requires POSIX Bash")
@unittest.skipUnless(all(shutil.which(tool) for tool in ("bash", "jq", "ruby")), "publisher test uses Bash, jq, and Ruby")
class SyncPublisherTest(unittest.TestCase):
    def test_publisher_posts_only_for_the_open_bot_pr_at_the_tested_head(self):
        workflow = Path(__file__).resolve().parents[1] / ".github/workflows/release-checks.yml"
        publisher = json.loads(subprocess.check_output([
            "ruby", "-rpsych", "-rjson", "-e",
            'puts JSON.generate(Psych.safe_load(File.read(ARGV[0]), aliases: true)["jobs"]["publish-sync-status"])',
            str(workflow),
        ], text=True))
        self.assertEqual(publisher["permissions"], {"pull-requests": "read", "statuses": "write"})
        self.assertEqual(len(publisher["steps"]), 1)
        self.assertIn("needs.verdict.result == 'success'", publisher["if"])
        shell = '''
          gh() {
            case "$*" in
              "api repos/$GITHUB_REPOSITORY/pulls/$PR") printf '%s\\n' "$LIVE" ;;
              "api --method POST repos/$GITHUB_REPOSITORY/statuses/$HEAD_SHA "*) printf '%s\\n' "$*" ;;
              *) return 1 ;;
            esac
          }
        ''' + publisher["steps"][0]["run"]
        live = sync_pr(CHILD)
        env = {**os.environ, "PR": "7", "GITHUB_REPOSITORY": REPO, "HEAD_SHA": CHILD,
               "GITHUB_SHA": CHILD, "GITHUB_SERVER_URL": "https://github.com", "GITHUB_RUN_ID": "50",
               "GITHUB_RUN_ATTEMPT": "2"}
        for pr, success in (
            (live, True), (sync_pr(OLDER), False), (sync_pr(CHILD, merged=True), False),
            ({**live, "base": {"ref": "main"}}, False),
            ({**live, "user": {"login": "human"}}, False),
            ({**live, "head": {**live["head"], "repo": {"full_name": "other/repo"}}}, False),
        ):
            with self.subTest(pr=pr):
                result = subprocess.run(["bash", "-c", shell], env={**env, "LIVE": json.dumps(pr)},
                                        text=True, capture_output=True)
                if success:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn(f"statuses/{CHILD} -f context=ci-ok (dev) -f state=success", result.stdout)
                    self.assertIn(f"https://github.com/{REPO}/actions/runs/50/attempts/2", result.stdout)
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, "")


class SyncTest(unittest.TestCase):
    def test_generated_child_is_reproducible_and_preserves_main_tree(self):
        with tempfile.TemporaryDirectory() as repo:
            def git(*args):
                return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()

            git("init", "-q")
            with patch.dict(os.environ, GIT_DIR=str(Path(repo) / ".git")):
                tree = subprocess.check_output(["git", "mktree"], input="", text=True).strip()
                main = git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.org",
                           "-c", "commit.gpgsign=false", "commit-tree", tree, "-m", "Release")
                with patch.object(ci, "git", git):
                    child = ci.sync_commit(main, 7)
                    self.assertEqual(ci.sync_commit(main, 7), child)
                    self.assertNotEqual(ci.sync_commit(main, 8), child)
                self.assertEqual(git("show", "-s", "--format=%P %T %s", child),
                                 f"{main} {tree} Sync main into dev (#7)")

    def test_second_release_leases_retained_child_of_historical_bot_pr(self):
        old_pr = sync_pr(CHILD, merged=True)
        fresh_pr = {**sync_pr(), "number": 8}
        next_child = "d" * 40
        with (
            patch.object(ci, "git", side_effect=[f"{CHILD}\t{ci.SYNC_REF}", "", f"{OLDER}\nSync main into dev (#7)", "", ""]) as git,
            patch.object(ci, "paged", return_value=[]),
            patch.object(ci, "is_ancestor", side_effect=[False, True]),
            patch.object(ci, "sync_commit", side_effect=[CHILD, next_child]) as commit,
            patch.object(ci, "api", side_effect=[old_pr, fresh_pr]) as api,
        ):
            self.assertEqual(ci.update_sync_pr(REPO, MAIN), (8, next_child, MAIN))
        self.assertEqual(commit.call_args_list, [call(OLDER, 7), call(MAIN, 8)])
        self.assertEqual(api.call_args_list[0], call(REPO, "pulls/7"))
        self.assertEqual(git.call_args_list[-2:], [
            call("push", f"--force-with-lease={ci.SYNC_REF}:{CHILD}", "origin", f"{MAIN}:{ci.SYNC_REF}"),
            call("push", f"--force-with-lease={ci.SYNC_REF}:{MAIN}", "origin", f"{next_child}:{ci.SYNC_REF}"),
        ])

    def test_ref_advanced_while_historical_pr_merged_an_older_head(self):
        with (
            patch.object(ci, "git", side_effect=["", f"{OLDER}\nSync main into dev (#7)"]),
            patch.object(ci, "is_ancestor", side_effect=[False, True]),
            patch.object(ci, "sync_commit", return_value=CHILD),
            patch.object(ci, "api", return_value=sync_pr(OLDER, merged=True)),
        ):
            self.assertTrue(ci.sync_ref_is_owned(REPO, CHILD, MAIN, None))

    def test_resume_after_pr_creation_before_child_push(self):
        with (
            patch.object(ci, "git", side_effect=[f"{MAIN}\t{ci.SYNC_REF}", "", ""]) as git,
            patch.object(ci, "paged", return_value=[sync_pr()]),
            patch.object(ci, "is_ancestor", return_value=True),
            patch.object(ci, "sync_commit", return_value=CHILD),
            patch.object(ci, "api") as api,
        ):
            self.assertEqual(ci.update_sync_pr(REPO, MAIN), (7, CHILD, MAIN))
        api.assert_not_called()
        git.assert_called_with("push", f"--force-with-lease={ci.SYNC_REF}:{MAIN}", "origin", f"{CHILD}:{ci.SYNC_REF}")

    def test_merged_pr_is_done_only_when_dev_contains_the_target(self):
        with patch.object(ci, "dev_contains", side_effect=[False, True]) as contains:
            self.assertEqual(ci.sync_pr_state(sync_pr(OLDER, merged=True), REPO, MAIN, CHILD), "retry")
            self.assertEqual(ci.sync_pr_state(sync_pr(OLDER, merged=True), REPO, MAIN, CHILD), "done")
            self.assertEqual([call.args for call in contains.call_args_list], [(MAIN,), (MAIN,)])

    def test_sync_needs_receipt_for_the_exact_dispatch_attempt(self):
        url = f"https://github.com/{REPO}/actions/runs/50"
        run = {**suite(50, 1), "head_sha": CHILD, "head_branch": "sync/main", "html_url": url,
               "run_attempt": 2, "display_title": "Release checks / PR 7 / dev / sync"}
        receipt = {"context": "ci-ok (dev)", "state": "success", "description": "Sync PR #7",
                   "target_url": f"{url}/attempts/2", "creator": {"login": ci.BOT}}
        for runs, statuses, expected in (
            ([], [], (0, "missing")),
            ([{**run, "head_sha": MAIN}], [receipt], (0, "missing")),
            ([{**run, "display_title": "Release checks / PR 6 / dev / sync"}], [receipt], (0, "missing")),
            ([{**run, "status": "in_progress"}], [], (50, "pending")),
            ([{**run, "conclusion": "failure"}], [receipt], (50, "failed")),
            ([run], [], (50, "missing-status")),
            ([run], [{**receipt, "target_url": f"{url}/attempts/1"}], (50, "missing-status")),
            ([run], [receipt], (50, "published")),
        ):
            with self.subTest(runs=runs, statuses=statuses), patch.object(ci, "paged", side_effect=[runs, statuses]):
                self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD), expected)
        with patch.object(ci, "paged", return_value=[run]):
            self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD, after=50), (50, "missing"))

    def test_waits_for_generated_head_and_its_mergeability(self):
        good = sync_pr(CHILD)
        reads = [sync_pr(OLDER), {**good, "mergeable": None}, good]
        with patch.object(ci, "api", side_effect=reads), patch.object(ci.time, "sleep") as sleep:
            self.assertEqual(ci.sync_mergeability(REPO, 7, MAIN, CHILD, OLDER), (good, "open"))
            self.assertEqual(sleep.call_count, 2)

    def test_rejects_unrelated_head_while_waiting_for_mergeability(self):
        with patch.object(ci, "api", return_value=sync_pr(MAIN)), patch.object(ci.time, "sleep") as sleep:
            with self.assertRaisesRegex(ValueError, "selected sync commit"):
                ci.sync_mergeability(REPO, 7, MAIN, CHILD, OLDER)
            sleep.assert_not_called()

    def test_prepare_retries_older_merge_and_hands_off_exact_candidate(self):
        with (
            patch.object(ci, "git", return_value=MAIN),
            patch.object(ci, "dev_contains", side_effect=[False, False]),
            patch.object(ci, "update_sync_pr", side_effect=[(6, "d" * 40, OLDER), (7, CHILD, MAIN)]) as update,
            patch.object(ci, "api", side_effect=[sync_pr(OLDER, merged=True), sync_pr(CHILD)]),
            patch.object(ci, "github") as gh,
        ):
            self.assertEqual(ci.sync_dev(REPO), (MAIN, 7, CHILD))
        self.assertEqual(update.call_count, 2)
        gh.assert_not_called()

    def test_prepare_command_writes_the_observer_handoff(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "outputs"
            with (
                patch.dict(os.environ, GITHUB_REPOSITORY=REPO),
                patch.object(sys, "argv", ["ci_validation.py", "sync-dev", "--output", str(output)]),
                patch.object(ci, "sync_dev", return_value=(MAIN, 7, CHILD)),
            ):
                self.assertEqual(ci.main(), 0)
            self.assertEqual(output.read_text(), f"main_sha={MAIN}\npr=7\nhead_sha={CHILD}\n")

    def test_superseded_head_cannot_dispatch_or_arm_auto_merge(self):
        live = {**sync_pr(CHILD), "auto_merge": None}
        for reads, dispatches in (([sync_pr(OLDER)], 0), ([live, sync_pr(OLDER)], 1)):
            with (
                self.subTest(reads=reads),
                patch.object(ci, "api", side_effect=reads),
                patch.object(ci, "sync_dispatch_state", side_effect=[(0, "missing"), (51, "published")]),
                patch.object(ci, "github") as gh,
            ):
                with self.assertRaisesRegex(ValueError, "selected sync commit"):
                    ci.wait_for_sync_status(REPO, 7, MAIN, CHILD)
                self.assertEqual(gh.call_count, dispatches)

    def test_overdue_run_is_left_active_without_redispatch(self):
        for initial, dispatches in (((50, "pending"), 0), ((0, "missing"), 1)):
            with (
                self.subTest(initial=initial),
                patch.object(ci, "api", return_value=sync_pr(CHILD)),
                patch.object(ci, "sync_dispatch_state", side_effect=[initial, (50, "pending")]),
                patch.object(ci, "github") as gh,
                patch.object(ci, "SYNC_RUN_WAIT", 0),
            ):
                with self.assertRaisesRegex(ValueError, "overdue.*pending"):
                    ci.wait_for_sync_status(REPO, 7, MAIN, CHILD)
                self.assertEqual(gh.call_count, dispatches)

    def test_automatically_replaces_failed_dispatch_once(self):
        live = {**sync_pr(CHILD), "auto_merge": None}
        with (
            patch.object(ci, "api", return_value=live),
            patch.object(ci, "sync_dispatch_state", side_effect=[(0, "missing"), (50, "failed"),
                                                                (50, "missing"), (51, "published")]) as state,
            patch.object(ci, "github") as gh,
            patch.object(ci.time, "sleep"),
        ):
            self.assertEqual(ci.wait_for_sync_status(REPO, 7, MAIN, CHILD), "done")
        self.assertEqual([args[0] for args, _ in gh.call_args_list], ["workflow", "workflow", "pr"])
        self.assertEqual(state.call_args_list[-2:], [call(REPO, 7, CHILD, 50)] * 2)
        self.assertEqual(gh.call_args.args[-2:], ("--match-head-commit", CHILD))

    def test_errors_after_bounded_wait_for_missing_status(self):
        with (
            patch.object(ci, "api", return_value=sync_pr(CHILD)),
            patch.object(ci, "sync_dispatch_state", side_effect=[(50, "pending"), (50, "missing-status"),
                                                                (50, "missing-status"), (51, "failed")]),
            patch.object(ci, "github") as gh,
            patch.object(ci, "SYNC_RECEIPT_WAIT", 0),
        ):
            with self.assertRaisesRegex(ValueError, "after two attempts"):
                ci.wait_for_sync_status(REPO, 7, MAIN, CHILD)
        gh.assert_called_once()
        self.assertEqual(gh.call_args.args[0], "workflow")

    def test_divergent_ref_is_never_pushed_even_with_a_historical_pr(self):
        with (
            patch.object(ci, "paged", return_value=[]),
            patch.object(ci, "is_ancestor", side_effect=[False, True]),
            patch.object(ci, "git", side_effect=[f"{CHILD}\t{ci.SYNC_REF}", "", f"{OLDER}\nSync main into dev (#7)"]) as git,
            patch.object(ci, "sync_commit", return_value="d" * 40),
        ):
            with self.assertRaisesRegex(ValueError, "Refusing to overwrite"):
                ci.update_sync_pr(REPO, MAIN)
        self.assertEqual([args[0] for args, _ in git.call_args_list], ["ls-remote", "fetch", "show"])

    def test_git_ancestry_errors_are_not_negative_results(self):
        result = subprocess.CompletedProcess(["git", "merge-base"], 128)
        with patch.object(ci.subprocess, "run", return_value=result):
            with self.assertRaises(subprocess.CalledProcessError):
                ci.is_ancestor(OLDER, MAIN)


if __name__ == "__main__":
    unittest.main()
