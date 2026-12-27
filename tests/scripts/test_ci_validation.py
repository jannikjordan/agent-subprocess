import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "ci"))
import ci_validation as ci  # noqa: E402

REPO = "example/agent-subprocess"
MAIN = "a" * 40
OLDER = "b" * 40
CHILD = "c" * 40


def sync_pr(sha=MAIN, *, merged=False, base="dev", draft=False):
    return {
        "number": 7,
        "head": {"sha": sha, "ref": "sync/main", "repo": {"full_name": REPO}},
        "base": {"ref": base},
        "draft": draft,
        "user": {"login": "github-actions[bot]"},
        "state": "closed" if merged else "open",
        "merged": merged,
        "mergeable": True,
        "auto_merge": {"merge_method": "merge"},
    }


class InventoryTest(unittest.TestCase):
    def test_inventory_covers_every_required_leg(self):
        main = ci.required_jobs("main", False)
        self.assertEqual(len(main), 20)
        self.assertEqual(len(set(main)), len(main))
        self.assertEqual(ci.required_jobs("dev", True), main)
        dev = ci.required_jobs("dev", False)
        self.assertEqual(len(dev), 9)
        self.assertIn("Core tests (windows-2025)", dev)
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

    def test_a_core_job_that_did_not_pass_blocks_both_bases(self):
        env = dict(SYNC_HEAD="", NODE="false", DOTNET="false", PACKAGING="false",
                   CANDIDATE="success", CORE="success", FIXTURES="success", CLASSIFY="success")
        for base, artifacts in (("dev", "skipped"), ("main", "success")):
            jobs = [{"name": name, "conclusion": "success"} for name in ci.required_jobs(base, False)]
            core = [job for job in jobs if job["name"].startswith("Core tests (")]
            self.assertEqual(len(core), 3)
            with (patch.dict(os.environ, {**env, "ARTIFACTS": artifacts}, clear=True),
                  patch.object(ci, "verify_pr_head")):
                with patch.object(ci, "paged", return_value=jobs):
                    ci.verify_ci(REPO, 17, base, MAIN, 77)
                for result in ("skipped", "failure", "cancelled", ""):
                    with self.subTest(base=base, needs=result), patch.dict(os.environ, CORE=result):
                        with self.assertRaisesRegex(ValueError, "Required dependency core did not pass"):
                            ci.verify_ci(REPO, 17, base, MAIN, 77)
                for job in core:
                    others = [item for item in jobs if item is not job]
                    for conclusion in (None, "skipped", "failure", "cancelled", "missing"):
                        inventory = others if conclusion == "missing" else [
                            *others, {**job, "conclusion": conclusion},
                        ]
                        with (self.subTest(base=base, job=job["name"], conclusion=conclusion),
                              patch.object(ci, "paged", return_value=inventory)):
                            with self.assertRaisesRegex(ValueError, "Required job missing.*Core tests"):
                                ci.verify_ci(REPO, 17, base, MAIN, 77)

    def test_stale_dispatch_is_rejected_before_fetching_ci_evidence(self):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_SHA=OLDER):
            with patch.object(ci, "api") as api:
                with self.assertRaisesRegex(ValueError, "Dispatch tested"):
                    ci.verify_ci(REPO, 17, "main", MAIN, 77)
                api.assert_not_called()

    def test_rejects_a_pr_that_changes_during_inventory_validation(self):
        env = dict(SYNC_HEAD="", NODE="false", DOTNET="false", PACKAGING="false",
                   CANDIDATE="success", CORE="success", FIXTURES="success", CLASSIFY="success", ARTIFACTS="skipped")
        jobs = [{"name": name, "conclusion": "success"} for name in ci.required_jobs("dev", False)]
        live = {"state": "open", "base": {"ref": "dev"}, "head": {"sha": MAIN}}
        with (patch.dict(os.environ, env, clear=True), patch.object(ci, "paged", return_value=jobs),
              patch.object(ci, "api", side_effect=[live, {**live, "head": {"sha": OLDER}}])):
            with self.assertRaisesRegex(ValueError, "Stale verdict"):
                ci.verify_ci(REPO, 17, "dev", MAIN, 77)

    def test_sync_inventory_requires_packaging_even_with_negative_classification(self):
        env = dict(SYNC_HEAD=CHILD, NODE="false", DOTNET="false", PACKAGING="false",
                   CANDIDATE="success", CORE="success", FIXTURES="success", CLASSIFY="success", ARTIFACTS="skipped")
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

    def test_bot_release_pr_event_cannot_block_a_green_dispatch(self):
        approval = {"id": 8, "state": "APPROVED", "author_association": "OWNER",
                    "commit_id": MAIN, "user": {"login": ci.OWNER}}
        pr = {**release_pr(), "user": {"login": ci.BOT}}
        dispatch = dispatched_suite(1, 1)
        for title in ("Release checks / PR 17 / main", "Release checks / PR 17 / main / dispatched separately"):
            for status, conclusion in (("completed", "action_required"), ("in_progress", None),
                                       ("completed", "success"), ("completed", "cancelled")):
                with self.subTest(title=title, status=status, conclusion=conclusion):
                    pr_event = suite(2, 2, status=status, conclusion=conclusion,
                                     display_title=title, actor={"login": ci.BOT},
                                     triggering_actor={"login": ci.OWNER})
                    with (
                        patch.object(ci, "release_pr", return_value=pr),
                        patch.object(ci, "paged", side_effect=[
                            [approval], [dispatch, pr_event], [commit_status()], [dispatch, pr_event],
                        ]),
                        patch.object(ci, "attempt_verdict", return_value="success") as verdict,
                    ):
                        self.assertEqual(ci.approval_state(REPO, 17, MAIN, 8), "success")
                        verdict.assert_called_once_with(REPO, dispatch, MAIN)

    def test_maintainer_push_to_bot_release_pr_supplies_ci(self):
        pr = {**release_pr(), "user": {"login": ci.BOT}}
        run = suite(1, 1, actor={"login": ci.OWNER})
        with patch.object(ci, "paged", return_value=[run]):
            self.assertEqual(ci.relevant_runs(REPO, pr), [run])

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
                self.assertEqual(ci.verdict_state(REPO, runs, MAIN)[0], "pending")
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
            self.assertEqual(ci.verdict_state(REPO, [earlier_green, latest_red], MAIN)[0], "failure")
        paged.assert_called_once_with(REPO, "actions/runs/1/attempts/1/jobs", "jobs")
        api.assert_called_once_with(REPO, "check-runs/57")

    def test_missing_completed_verdict_never_uses_an_earlier_green(self):
        with patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict:
            self.assertEqual(ci.verdict_state(REPO, [suite(1, 1), suite(2, 2)], MAIN)[0], "missing")
            self.assertEqual(verdict.call_count, 1)

    def test_cancelled_first_attempt_blocks_an_earlier_green_suite(self):
        cancelled = suite(2, 2, conclusion="cancelled")
        earlier = suite(1, 1)
        with patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict:
            self.assertEqual(ci.verdict_state(REPO, [earlier, cancelled], MAIN)[0], "cancelled")
        verdict.assert_called_once_with(REPO, cancelled, MAIN)

    def test_cancelled_rerun_without_any_prior_verdict_blocks(self):
        first = suite(1, 1, conclusion="cancelled")
        rerun = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, None, "success"]) as verdict,
            patch.object(ci, "api", return_value=first),
        ):
            self.assertEqual(ci.verdict_state(REPO, [suite(2, 2), rerun], MAIN)[0], "cancelled")
        self.assertEqual(verdict.call_count, 2)

    def test_cancelled_rerun_without_a_verdict_can_use_the_previous_green(self):
        previous = suite(1, 1)
        cancelled = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, "success"]) as verdict,
            patch.object(ci, "api", return_value=previous) as api,
        ):
            self.assertEqual(ci.verdict_state(REPO, [cancelled], MAIN)[0], "success")
        api.assert_called_once_with(REPO, "actions/runs/1/attempts/1")
        self.assertEqual([call.args[1] for call in verdict.call_args_list], [cancelled, previous])

    def test_cancelled_rerun_does_not_skip_an_intervening_failed_suite(self):
        cancelled = suite(1, 3, run_attempt=2, conclusion="cancelled")
        with (
            patch.object(ci, "attempt_verdict", side_effect=[None, "success", "failure"]) as verdict,
            patch.object(ci, "api", return_value=suite(1, 1)),
        ):
            self.assertEqual(ci.verdict_state(REPO, [cancelled, suite(2, 2)], MAIN)[0], "failure")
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


@unittest.skipUnless(shutil.which("ruby"), "workflow YAML inspection uses Ruby")
class BotPullRequestWorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/release-checks.yml"
        cls.workflow = json.loads(subprocess.check_output([
            "ruby", "-rpsych", "-rjson", "-e",
            'puts JSON.generate(Psych.safe_load(File.read(ARGV[0])))',
            str(workflow),
        ], text=True))

    def test_the_verdict_waits_for_the_required_core_jobs(self):
        jobs = self.workflow["jobs"]
        core, verdict = jobs["core"], jobs["verdict"]
        self.assertEqual(core["needs"], "candidate")
        self.assertNotIn("if", core)
        self.assertEqual(
            [core["name"].replace("${{ matrix.os }}", runner) for runner in core["strategy"]["matrix"]["os"]],
            [name for name in ci.required_jobs("dev", False) if name.startswith("Core tests")],
        )
        self.assertIn("core", verdict["needs"])
        self.assertEqual(verdict["steps"][-1]["env"]["CORE"], "${{ needs.core.result }}")

    def test_pr_events_cannot_cancel_dispatches(self):
        concurrency = self.workflow["concurrency"]
        self.assertIn("release-checks-${{ github.event_name }}-", concurrency["group"])
        self.assertIn("inputs.sync_head && format('-sync-{0}', github.run_id)", concurrency["group"])
        self.assertTrue(concurrency["cancel-in-progress"])

    def test_only_same_repo_bot_release_and_sync_pr_events_are_skipped(self):
        jobs = self.workflow["jobs"]
        predicate = (
            "github.event_name == 'pull_request' && github.actor == 'github-actions[bot]' && "
            "github.event.pull_request.user.login == 'github-actions[bot]' && "
            "github.event.pull_request.head.repo.full_name == github.repository && "
            "((github.base_ref == 'main' && startsWith(github.head_ref, 'release/')) || "
            "(github.base_ref == 'dev' && github.head_ref == 'sync/main'))"
        )
        self.assertEqual(" ".join(jobs["candidate"]["if"].split()), f"!({predicate})")
        dispatch_title = (
            "Release checks / PR ${{ github.event.pull_request.number || inputs.pr || 'none' }} / "
            "${{ github.base_ref || inputs.base || 'unset' }}${{ inputs.sync_head && ' / sync' || '' }}"
        )
        self.assertTrue(self.workflow["run-name"].startswith(dispatch_title + "${{"))
        self.assertIn(f"{predicate} && ' / dispatched separately' || ''", " ".join(self.workflow["run-name"].split()))
        self.assertEqual(jobs["verdict"]["if"], "always() && needs.candidate.result != 'skipped'")
        self.assertIn("needs.candidate.result == 'skipped' && 'Release checks handled by dispatch'",
                      jobs["verdict"]["name"])
        self.assertIn("format('ci-ok ({0})'", jobs["verdict"]["name"])

    def test_bot_staging_base_is_excluded_from_open_and_synchronize_triggers(self):
        workflows = Path(__file__).resolve().parents[2] / ".github/workflows"
        events = json.loads(subprocess.check_output([
            "ruby", "-rpsych", "-rjson", "-e",
            'puts JSON.generate(ARGV.map { |f| w = Psych.safe_load(File.read(f)); w["on"] || w[true] })',
            *map(str, sorted(workflows.glob("*.yml"))),
        ], text=True))
        for triggers in events:
            pr = triggers.get("pull_request")
            if pr and set(pr.get("types", ("opened", "synchronize", "reopened"))) & {"opened", "synchronize"}:
                self.assertTrue(set(pr["branches"]) <= {"main", "dev"})


@unittest.skipUnless(shutil.which("ruby"), "workflow input detection uses Ruby on the runner")
class RetargetInputTest(unittest.TestCase):
    def test_inspects_the_head_dispatch_input_declarations(self):
        workflows = Path(__file__).resolve().parents[2] / ".github" / "workflows"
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
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/open-release-pr.yml"
        opener = subprocess.check_output([
            "ruby", "-rpsych", "-e",
            'puts Psych.safe_load(File.read(ARGV[0]))["jobs"]["open"]["steps"][0]["run"]',
            str(workflow),
        ], text=True)
        shell = r'''
          git() {
            case "$1" in
              check-ref-format) return 0 ;;
              ls-remote)
                if [[ "$*" == *"refs/heads/$STAGING_BASE" ]]; then
                  [[ "$STAGING_AVAILABLE" == true ]] || return 2
                  printf '%s\trefs/heads/%s\n' "$HEAD_SHA" "$STAGING_BASE"
                else
                  printf '%s\trefs/heads/%s\n' "$HEAD_SHA" "$BRANCH"
                fi
                ;;
              *) return 1 ;;
            esac
          }
          gh() {
            case "$*" in
              "api repos/$GITHUB_REPOSITORY/compare/main...$HEAD_SHA --jq .ahead_by") echo 1 ;;
              "api --method GET repos/$GITHUB_REPOSITORY/pulls "*) printf '%s\n' "$PRS" ;;
              "api repos/$GITHUB_REPOSITORY/pulls/$PR") printf '%s\n' "$LIVE" ;;
              "api --method PATCH repos/$GITHUB_REPOSITORY/pulls/$PR -f base=main")
                printf 'retargeted\n' >&2
                jq '.base.ref = "main"' <<< "$LIVE"
                ;;
              "api --paginate --slurp repos/$GITHUB_REPOSITORY/pulls/$PR/reviews")
                printf '%s\n' "$REVIEWS"
                return "$REVIEWS_RESULT"
                ;;
              "api --method POST repos/$GITHUB_REPOSITORY/pulls/$PR/requested_reviewers -f reviewers[]=$CODE_OWNER --silent")
                printf 'requested\n'
                return "$REQUEST_RESULT"
                ;;
              "api --method POST repos/$GITHUB_REPOSITORY/pulls -f base=$STAGING_BASE -F draft=true "*)
                printf 'opened draft\n' >&2
                echo "$PR"
                ;;
              "pr ready $PR --repo $GITHUB_REPOSITORY") printf 'ready\n' >&2 ;;
              "workflow run release-checks.yml "*)
                if [[ $(jq -r '.base.ref' <<< "$LIVE") == "$STAGING_BASE" ]]; then
                  printf 'dispatched\n' >&2
                fi
                printf '%s\n' "$*"
                ;;
              *) return 1 ;;
            esac
          }
        ''' + opener
        pr = {"number": 17, "state": "open", "base": {"ref": "main"},
              "head": {"sha": MAIN, "ref": "release/1.2.3", "repo": {"full_name": REPO}},
              "draft": False,
              "user": {"login": "github-actions[bot]"}, "requested_reviewers": []}
        approval = {"id": 1, "state": "APPROVED", "commit_id": MAIN, "user": {"login": ci.OWNER}}
        env = {**os.environ, "BRANCH": "release/1.2.3", "HEAD_SHA": MAIN, "PR": "17",
               "GITHUB_REPOSITORY": REPO, "GITHUB_REPOSITORY_OWNER": "example",
               "GITHUB_SERVER_URL": "https://github.com", "CODE_OWNER": ci.OWNER, "STAGING_BASE": ci.STAGING_BASE,
               "STAGING_AVAILABLE": "true"}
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
                if not existing:
                    live.update(base={"ref": ci.STAGING_BASE}, draft=True)
                result = subprocess.run(
                    ["bash", "-c", shell],
                    env={**env, "PRS": json.dumps([pr] if existing else []), "LIVE": json.dumps(live),
                         "REVIEWS": json.dumps(reviews), "REVIEWS_RESULT": str(int(review_error)),
                         "REQUEST_RESULT": str(int(request_error))},
                    text=True, capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "" if existing else "opened draft\nretargeted\nready\ndispatched\n")
                self.assertEqual(result.stdout.splitlines(),
                                 [dispatch] + (["requested"] if requested else []) + ([warning] if warning else []))
        for existing in (True, False):
            with self.subTest(staging_missing=True, existing=existing):
                result = subprocess.run(
                    ["bash", "-c", shell], text=True, capture_output=True,
                    env={**env, "STAGING_AVAILABLE": "false", "PRS": json.dumps([pr] if existing else []),
                         "LIVE": json.dumps(pr), "REVIEWS": "[[]]", "REVIEWS_RESULT": "0", "REQUEST_RESULT": "0"},
                )
                self.assertEqual(result.returncode, 0 if existing else 1, result.stderr)
                self.assertEqual(result.stdout.splitlines(), [dispatch, "requested"] if existing else [])
                if existing:
                    self.assertEqual(result.stderr, "")
                else:
                    self.assertIn(f"Could not verify the required staging branch {ci.STAGING_BASE}.", result.stderr)


def commit_status(state="success", *, run_id=1, context="ci-ok (main)", creator=ci.BOT):
    return {"context": context, "state": state, "creator": {"login": creator},
            "target_url": f"https://github.com/{REPO}/actions/runs/{run_id}/attempts/1"}


def dispatched_suite(run_id, start):
    return suite(run_id, start, event="workflow_dispatch", pull_requests=[],
                 html_url=f"https://github.com/{REPO}/actions/runs/{run_id}")


class RequiredStatusTest(unittest.TestCase):
    def state(self, run, statuses):
        with patch.object(ci, "paged", return_value=statuses):
            return ci.required_status_state(REPO, MAIN, run)

    def test_dispatched_verdict_needs_the_newest_status_of_its_run(self):
        run = dispatched_suite(1, 1)
        self.assertEqual(self.state(run, [commit_status(), commit_status("pending")]), "success")
        for statuses in (
            [], [commit_status(context="ci-ok (dev)")], [commit_status(run_id=2)], [commit_status(creator="human")],
            [commit_status("pending"), commit_status()], [commit_status("failure"), commit_status()],
        ):
            with self.subTest(statuses=statuses):
                self.assertEqual(self.state(run, statuses), ci.MISSING_STATUS)

    def test_pr_event_verdict_only_refuses_a_leftover_that_is_not_success(self):
        for statuses in ([], [commit_status(run_id=9)], [commit_status("failure", context="ci-ok (dev)")]):
            with self.subTest(statuses=statuses):
                self.assertEqual(self.state(suite(2, 2), statuses), "success")
        for leftover in ("pending", "failure", "error"):
            with self.subTest(leftover=leftover):
                self.assertIn(f"blocked by a {leftover} commit status", self.state(suite(2, 2), [commit_status(leftover)]))

    def approval(self, runs, statuses, rechecked=None):
        with (
            patch.object(ci, "release_pr", return_value={**release_pr(), "user": {"login": ci.BOT}}),
            patch.object(ci, "paged", side_effect=[[{
                "id": 8, "state": "APPROVED", "author_association": "OWNER",
                "commit_id": MAIN, "user": {"login": ci.OWNER},
            }], statuses]),
            patch.object(ci, "relevant_runs", side_effect=[runs, rechecked or runs]),
            patch.object(ci, "attempt_verdict", return_value="success"),
        ):
            return ci.approval_state(REPO, 17, MAIN, 8)

    def test_bot_release_approval_applies_the_status_to_the_newest_verdict(self):
        dispatch = dispatched_suite(1, 1)
        self.assertEqual(self.approval([dispatch], []), ci.MISSING_STATUS)
        self.assertEqual(self.approval([dispatch], [commit_status()]), "success")
        # A maintainer's reopen is newer than the dispatch and needs no status.
        self.assertEqual(self.approval([dispatch, suite(2, 2)], []), "success")
        self.assertEqual(self.approval([dispatch], [], [dispatch, suite(2, 2)]), "pending")

    def test_dependabot_pr_with_only_dispatched_runs_stops_with_the_reason(self):
        approval = {"id": 8, "state": "APPROVED", "author_association": "OWNER",
                    "commit_id": MAIN, "user": {"login": ci.OWNER}}
        pr = {**release_pr(), "user": {"login": "dependabot[bot]"}}
        for runs, expected in (
            ([dispatched_suite(1, 1)], ci.UNCOUNTED_VERDICT),
            ([suite(2, 1), dispatched_suite(1, 2)], "success"),
        ):
            with (
                self.subTest(expected=expected),
                patch.object(ci, "release_pr", return_value=pr),
                patch.object(ci, "paged", return_value=[approval]),
                patch.object(ci, "relevant_runs", return_value=runs),
                patch.object(ci, "attempt_verdict", return_value="success"),
            ):
                self.assertEqual(ci.approval_state(REPO, 17, MAIN, 8), expected)

    def test_missing_status_waits_until_the_timeout_names_it(self):
        with (
            patch.object(ci, "approval_state", return_value=ci.MISSING_STATUS),
            patch.object(ci.time, "monotonic", side_effect=[0, 0, 3600]),
            patch.object(ci.time, "sleep"),
            self.assertRaisesRegex(ValueError, f"Timed out.*{ci.MISSING_STATUS}"),
        ):
            ci.wait_for_approval(REPO, 17, MAIN, 8)


class PublishStatusTest(unittest.TestCase):
    ENV = {"GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_SHA": CHILD,
           "GITHUB_SERVER_URL": "https://github.com", "GITHUB_RUN_ID": "50", "GITHUB_RUN_ATTEMPT": "2"}

    def publish(self, live, base, state="success", post_failures=0, **env):
        """Return the posted fields, one list per attempt."""
        posts = []

        def api(repo, path, *args):
            if path == "pulls/7":
                return live
            self.assertEqual((path, args[:2]), (f"statuses/{CHILD}", ("--method", "POST")))
            posts.append(list(args[3::2]))
            if len(posts) <= post_failures:
                raise subprocess.CalledProcessError(1, "gh")
            return {}

        ref = "refs/heads/release/1.2.3" if base == "main" else ci.SYNC_REF
        environ = {**self.ENV, "GITHUB_REF": ref, "SYNC_HEAD": "" if base == "main" else CHILD, **env}
        with patch.dict(os.environ, environ), patch.object(ci, "api", side_effect=api), patch.object(ci.time, "sleep"):
            ci.publish_status(REPO, 7, base, CHILD, state)
        return posts

    def live(self, base):
        pr = sync_pr(CHILD, base=base)
        if base == "main":
            pr["head"]["ref"] = "release/1.2.3"
        return pr

    def test_posts_the_context_of_the_verified_ref_and_base(self):
        target = f"target_url=https://github.com/{REPO}/actions/runs/50/attempts/2"
        for base, state, kind in (
            ("dev", "success", "Sync"), ("main", "pending", "Release"),
            ("main", "success", "Release"), ("main", "failure", "Release"),
        ):
            with self.subTest(base=base, state=state):
                self.assertEqual(self.publish(self.live(base), base, state), [[
                    f"context=ci-ok ({base})", f"state={state}", f"description={kind} PR #7", target,
                ]])

    def test_refuses_stale_or_foreign_prs(self):
        for base in ("dev", "main"):
            live = self.live(base)
            changes = [
                {"head": {**live["head"], "sha": OLDER}}, {"state": "closed"}, {"draft": True},
                {"base": {"ref": "other"}}, {"head": {**live["head"], "repo": {"full_name": "other/repo"}}},
                {"head": {**live["head"], "ref": "other"}},
            ]
            if base == "dev":
                changes.append({"user": {"login": "human"}})
            for change in changes:
                with self.subTest(base=base, change=change), self.assertRaisesRegex(ValueError, "not the open bot PR"):
                    self.publish({**live, **change}, base)

    def test_a_maintainers_release_pr_gets_no_status(self):
        self.assertEqual(self.publish({**self.live("main"), "user": {"login": "human"}}, "main"), [])

    def test_a_run_cannot_post_the_other_branchs_status(self):
        for base, state, env in (
            ("main", "success", {"GITHUB_REF": ci.SYNC_REF, "SYNC_HEAD": CHILD}),
            ("dev", "success", {"GITHUB_REF": "refs/heads/release/1.2.3"}),
            ("dev", "success", {"SYNC_HEAD": OLDER}),
            ("dev", "failure", {}),
            ("main", "success", {"GITHUB_EVENT_NAME": "pull_request"}),
        ):
            with self.subTest(base=base, state=state, env=env), self.assertRaisesRegex(ValueError, "cannot post"):
                self.publish(self.live(base), base, state, **env)
        with self.assertRaisesRegex(ValueError, "Dispatch tested"):
            self.publish(self.live("main"), "main", GITHUB_SHA=OLDER)

    def test_retries_the_post_a_bounded_number_of_times(self):
        self.assertEqual(len(self.publish(self.live("main"), "main", post_failures=2)), ci.STATUS_ATTEMPTS)
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish(self.live("main"), "main", post_failures=ci.STATUS_ATTEMPTS)


class FastForwardTest(unittest.TestCase):
    RELEASED = "d" * 40

    def released_pr(self, **updates):
        return {**release_pr(), "head": {**release_pr()["head"], "sha": self.RELEASED},
                "merged_at": "2026-12-21T23:18:47Z", "merge_commit_sha": MAIN,
                "user": {"login": ci.BOT}, **updates}

    def sync(self, *, parents=None, trees=("tree", "tree"), prs=None, verdict="success", up_to_date=True,
             dev_ancestor=True, pushes=(), post_fails=False, contains=(False, False), leftover=(),
             close_fails=False, statuses=(), retract_fails=False, parents_in_dev=True):
        """Run sync_dev with the real posting helper. Return its result and the steps.

        A False in `pushes` rejects that push attempt. `statuses` are on main before
        the run. `contains` answers each check of main against dev.
        """
        events, pushes, posted, contains = [], list(pushes), list(statuses), list(contains)

        def git(*args):
            if args[:2] == ("rev-parse", "HEAD"):
                return MAIN
            if args[0] == "show":
                return parents if parents is not None else f"{OLDER} {self.RELEASED}"
            if args[0] == "rev-parse":
                return trees[0] if args[1] == f"{MAIN}^{{tree}}" else trees[1]
            if args[0] == "push":
                self.assertEqual(args, ("push", "origin", f"{MAIN}:refs/heads/dev"))
                events.append("push")
                if pushes and not pushes.pop(0):
                    raise subprocess.CalledProcessError(1, "git push")
            return ""

        def is_ancestor(ancestor, tip):
            if (ancestor, tip) == (OLDER, self.RELEASED):
                return up_to_date
            self.assertEqual((ancestor, tip), ("FETCH_HEAD", MAIN))
            return dev_ancestor

        def head_verdict(repo, pr, sha):
            self.assertEqual(sha, self.RELEASED)
            return verdict, dispatched_suite(9, 1) if verdict == "success" else None

        def api(repo, path, *args):
            if path == f"git/commits/{CHILD}":
                return {"parents": [{"sha": OLDER}]}
            fields = dict(item.split("=", 1) for item in args[3::2])
            self.assertEqual((path, fields["context"], fields["target_url"]), (
                f"statuses/{MAIN}", "ci-ok (dev)", f"https://github.com/{REPO}/actions/runs/9/attempts/1",
            ))
            state = fields["state"]
            events.append("status" if state == "success" else state)
            if post_fails if state == "success" else retract_fails:
                raise subprocess.CalledProcessError(1, "gh")
            posted.insert(0, commit_status(state, run_id=9, context="ci-ok (dev)"))
            return {}

        def paged(repo, path, **query):
            if path == "pulls":
                return list(leftover)
            if path == f"commits/{MAIN}/statuses":
                return list(posted)
            return [self.released_pr()] if prs is None else prs

        def github(*args):
            events.append(args[:3])
            if close_fails:
                raise subprocess.CalledProcessError(1, "gh")

        with (
            patch.object(ci, "git", side_effect=git),
            patch.object(ci, "paged", side_effect=paged),
            patch.object(ci, "api", side_effect=api),
            patch.object(ci, "github", side_effect=github),
            patch.object(ci, "head_verdict", side_effect=head_verdict),
            patch.object(ci, "is_ancestor", side_effect=is_ancestor),
            patch.object(ci, "dev_contains",
                         side_effect=lambda sha: parents_in_dev if sha == OLDER else contains.pop(0)),
            patch.object(ci.time, "sleep"),
            patch.object(ci, "update_sync_pr", return_value=(7, CHILD, MAIN)) as update,
            patch.object(ci, "sync_mergeability", return_value=(sync_pr(CHILD), "open")),
        ):
            result = ci.sync_dev(REPO)
        self.assertEqual(update.called, result is not None)
        return result, events

    PULL_REQUEST = (MAIN, 7, CHILD)

    def test_fast_forwards_dev_after_posting_the_status(self):
        self.assertEqual(self.sync(), (None, ["status", "push"]))

    def test_any_failed_condition_uses_the_pull_request_without_a_status(self):
        cases = {
            "dev has own commits": {"dev_ancestor": False},
            "not a merge commit": {"parents": OLDER},
            "head behind main": {"up_to_date": False},
            "different tree": {"trees": ("main", "released")},
            "no release PR": {"prs": []},
            "another merge commit": {"prs": [self.released_pr(merge_commit_sha=OLDER)]},
            "unmerged PR": {"prs": [self.released_pr(merged_at=None)]},
            "not a release branch": {"prs": [self.released_pr(
                head={"sha": self.RELEASED, "ref": "dependabot/x", "repo": {"full_name": REPO}})]},
            "fork": {"prs": [self.released_pr(
                head={"sha": self.RELEASED, "ref": "release/1.2.3", "repo": {"full_name": "other/repo"}})]},
            "failed verdict": {"verdict": "failure"},
            "missing verdict": {"verdict": "missing"},
            "missing status": {"verdict": ci.MISSING_STATUS},
        }
        for name, case in cases.items():
            with self.subTest(name):
                self.assertEqual(self.sync(**case), (self.PULL_REQUEST, []))

    def test_a_status_or_push_failure_is_bounded_and_uses_the_pull_request(self):
        self.assertEqual(self.sync(post_fails=True), (self.PULL_REQUEST, ["status"] * ci.STATUS_ATTEMPTS))
        self.assertEqual(self.sync(pushes=[False]), (None, ["status", "push", "push"]))
        # Dev moved or GitHub refuses the push: both attempts are rejected.
        self.assertEqual(self.sync(pushes=[False, False]),
                         (self.PULL_REQUEST, ["status", "push", "push", "failure"]))
        self.assertEqual(self.sync(pushes=[False, False], contains=(False, True)),
                         (None, ["status", "push", "push"]))

    def test_a_failing_retraction_stops_the_sync(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.sync(pushes=[False, False], retract_fails=True)

    def test_a_later_run_retracts_the_status_an_interrupted_one_left(self):
        left = [commit_status(run_id=9, context="ci-ok (dev)")]
        self.assertEqual(self.sync(dev_ancestor=False, statuses=left), (self.PULL_REQUEST, ["failure"]))
        for statuses in (
            [commit_status("failure", run_id=9, context="ci-ok (dev)"), *left],
            [commit_status(run_id=9, context="ci-ok (dev)", creator="human")],
        ):
            with self.subTest(statuses=statuses):
                self.assertEqual(self.sync(dev_ancestor=False, statuses=statuses), (self.PULL_REQUEST, []))

    def test_a_rerun_on_a_synced_dev_closes_the_leftover_pr(self):
        self.assertEqual(self.sync(contains=(True,), leftover=[sync_pr(CHILD)]), (None, [("pr", "close", "7")]))
        self.assertEqual(self.sync(contains=(True,), leftover=[sync_pr(CHILD)], parents_in_dev=False), (None, []))

    def test_closes_a_leftover_sync_pr_and_never_fails_on_it(self):
        foreign = {**sync_pr(CHILD), "number": 8, "user": {"login": "human"}}
        for close_fails in (False, True):
            with self.subTest(close_fails=close_fails):
                self.assertEqual(self.sync(leftover=[sync_pr(CHILD), foreign], close_fails=close_fails),
                                 (None, ["status", "push", ("pr", "close", "7")]))

    def test_an_observer_of_a_closed_sync_pr_is_done_when_dev_has_main(self):
        closed = {**sync_pr(CHILD), "state": "closed"}
        with patch.object(ci, "dev_contains", return_value=True):
            self.assertEqual(ci.sync_pr_state(closed, REPO, MAIN, CHILD), "done")
        with patch.object(ci, "dev_contains", return_value=False), self.assertRaisesRegex(ValueError, "selected"):
            ci.sync_pr_state(closed, REPO, MAIN, CHILD)


@unittest.skipUnless(shutil.which("ruby"), "workflow YAML inspection uses Ruby")
class StatusWorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflows = Path(__file__).resolve().parents[2] / ".github/workflows"
        cls.checks, cls.release = (json.loads(subprocess.check_output([
            "ruby", "-rpsych", "-rjson", "-e", "puts JSON.generate(Psych.safe_load(File.read(ARGV[0])))",
            str(workflows / name),
        ], text=True))["jobs"] for name in ("release-checks.yml", "release.yml"))

    def test_both_status_jobs_share_one_step_and_minimal_permissions(self):
        pending, publish = self.checks["mark-status-pending"], self.checks["publish-status"]
        for job in (pending, publish):
            self.assertEqual(job["permissions"],
                             {"contents": "read", "pull-requests": "read", "statuses": "write"})
            self.assertIn("github.event_name == 'workflow_dispatch'", job["if"])
        self.assertEqual(
            [{**step, "env": {**step.get("env", {}), "STATE": None}} for step in pending["steps"]],
            [{**step, "env": {**step.get("env", {}), "STATE": None}} for step in publish["steps"]],
        )

    def test_status_jobs_run_on_exactly_these_conditions_with_these_states(self):
        pending, publish = self.checks["mark-status-pending"], self.checks["publish-status"]
        self.assertEqual(pending["steps"][-1]["env"]["STATE"], "pending")
        self.assertEqual(publish["steps"][-1]["env"]["STATE"],
                         "${{ needs.verdict.result == 'success' && 'success' || 'failure' }}")
        self.assertEqual(" ".join(pending["if"].split()), (
            "github.event_name == 'workflow_dispatch' && startsWith(github.ref, 'refs/heads/release/') && "
            "needs.candidate.outputs.base == 'main' && !inputs.sync_head"
        ))
        # A release run whose candidate job failed still replaces an older success.
        self.assertEqual(" ".join(publish["if"].split()), (
            "!cancelled() && github.event_name == 'workflow_dispatch' && "
            "((startsWith(github.ref, 'refs/heads/release/') && !inputs.sync_head && "
            "(needs.candidate.outputs.base || inputs.base) == 'main') || "
            "(github.ref == 'refs/heads/sync/main' && inputs.sync_head == github.sha && "
            "needs.candidate.result == 'success' && needs.candidate.outputs.base == 'dev' && "
            "needs.verdict.result == 'success'))"
        ))
        self.assertIn("mark-status-pending", publish["needs"])
        writers = {name for name, job in self.checks.items() if "write" in job.get("permissions", {}).values()}
        self.assertEqual(writers, {"mark-status-pending", "publish-status"})

    def test_approval_jobs_can_read_statuses(self):
        for name in ("approval", "merge"):
            self.assertEqual(self.release[name]["permissions"]["statuses"], "read")


@unittest.skipUnless(shutil.which("ruby"), "workflow YAML inspection uses Ruby")
class ScheduledRecoveryTest(unittest.TestCase):
    def test_scheduled_jobs_prepare_and_finish_sync_without_a_publication_path(self):
        workflows = Path(__file__).resolve().parents[2] / ".github/workflows"
        recovery, release, reconcile, prepare_sync, finish_sync = json.loads(subprocess.check_output([
            "ruby", "-rpsych", "-rjson", "-e",
            'puts JSON.generate(ARGV.map { |f| Psych.safe_load(File.read(f)) })',
            *map(str, (workflows / name for name in (
                "recover-release-review.yml", "release.yml", "reconcile-release.yml",
                "prepare-sync.yml", "finish-sync.yml",
            ))),
        ], text=True))
        self.assertIn("schedule", recovery["true"])
        jobs = recovery["jobs"]
        self.assertEqual(set(jobs), {"recover", "prepare-sync", "recover-sync"})
        self.assertTrue(jobs["recover"]["if"].startswith("github.event_name == 'workflow_run' &&"))
        # The preparing job fast-forwards dev; its callers must allow that.
        fast_forward = {"actions": "read", "checks": "read", "contents": "write",
                        "pull-requests": "write", "statuses": "write"}
        self.assertEqual(prepare_sync["jobs"]["prepare"]["permissions"], fast_forward)
        self.assertEqual(release["jobs"]["reconcile"]["permissions"], fast_forward)
        for job in (jobs["prepare-sync"], reconcile["jobs"]["sync"]):
            self.assertEqual(job["uses"], "./.github/workflows/prepare-sync.yml")
            self.assertEqual(job["permissions"], fast_forward)
        self.assertEqual(jobs["prepare-sync"]["if"], "github.event_name == 'schedule' && github.ref == 'refs/heads/main'")
        self.assertEqual(jobs["recover-sync"]["needs"], "prepare-sync")
        self.assertEqual(set(prepare_sync["jobs"]), {"prepare"})
        prepare = prepare_sync["jobs"]["prepare"]
        self.assertEqual(prepare["concurrency"], {"group": "release-sync-prepare", "cancel-in-progress": False})
        self.assertEqual(prepare["steps"][0]["with"]["ref"], "refs/heads/main")
        self.assertEqual([step["run"] for step in prepare["steps"] if "run" in step],
                         ['python3 scripts/ci/ci_validation.py sync-dev --output "$GITHUB_OUTPUT"'])
        for job in (jobs["recover-sync"], release["jobs"]["finish-sync"]):
            self.assertEqual(job["uses"], "./.github/workflows/finish-sync.yml")
        self.assertEqual(set(finish_sync["jobs"]), {"finish"})
        finish = finish_sync["jobs"]["finish"]
        self.assertEqual(finish["steps"][0]["with"]["ref"], "refs/heads/main")
        self.assertEqual(finish["concurrency"], {"group": "release-sync-pr-${{ inputs.pr }}", "cancel-in-progress": False})
        self.assertEqual([step["run"] for step in finish["steps"] if "run" in step], [
            'python3 scripts/ci/ci_validation.py finish-sync --pr "$PR" --sha "$HEAD_SHA" --main-sha "$MAIN_SHA"',
        ])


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

    def test_recovery_opens_fresh_sync_after_historical_pr_closed_or_merged(self):
        fresh_pr = {**sync_pr(base=ci.STAGING_BASE, draft=True), "number": 8}
        next_child = "d" * 40
        draft = {**sync_pr(next_child, draft=True), "number": 8}
        ready = {**draft, "draft": False}
        for base, merged in (("dev", True), ("other", True), ("other", False)):
            historical = {**sync_pr(CHILD, base=base, merged=merged), "state": "closed"}
            with (
                self.subTest(base=base, merged=merged),
                patch.object(ci, "git", side_effect=[MAIN, OLDER, f"{CHILD}\t{ci.SYNC_REF}", "",
                                                     f"{OLDER}\nSync main into dev (#7)", OLDER, "", ""]) as git,
                patch.object(ci, "fast_forward_dev", return_value=False),
            patch.object(ci, "retract_dev_status"),
                patch.object(ci, "dev_contains", return_value=False),
                patch.object(ci, "paged", return_value=[]),
                patch.object(ci, "is_ancestor", side_effect=[False, True]),
                patch.object(ci, "sync_commit", side_effect=[CHILD, next_child]) as commit,
                patch.object(ci, "api", side_effect=[historical, fresh_pr, draft, ready]) as api,
                patch.object(ci, "github") as gh,
            ):
                self.assertEqual(ci.sync_dev(REPO), (MAIN, 8, next_child))
                self.assertEqual(commit.call_args_list, [call(OLDER, 7), call(MAIN, 8)])
                self.assertEqual(api.call_args_list[0], call(REPO, "pulls/7"))
                self.assertEqual(api.call_args_list[1].args[2:8],
                                 ("--method", "POST", "-f", f"base={ci.STAGING_BASE}", "-F", "draft=true"))
                self.assertEqual(api.call_args_list[2:], [
                    call(REPO, "pulls/8", "--method", "PATCH", "-f", "base=dev"),
                    call(REPO, "pulls/8"),
                ])
                gh.assert_called_once_with("pr", "ready", "8", "--repo", REPO)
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
            patch.object(ci, "git", side_effect=[f"{MAIN}\t{ci.SYNC_REF}", "", OLDER, ""]) as git,
            patch.object(ci, "paged", return_value=[sync_pr(base=ci.STAGING_BASE, draft=True)]),
            patch.object(ci, "is_ancestor", return_value=True),
            patch.object(ci, "sync_commit", return_value=CHILD),
            patch.object(ci, "api", return_value=sync_pr(CHILD, draft=True)) as api,
            patch.object(ci, "github") as gh,
        ):
            self.assertEqual(ci.update_sync_pr(REPO, MAIN), (7, CHILD, MAIN))
        api.assert_called_once_with(REPO, "pulls/7", "--method", "PATCH", "-f", "base=dev")
        gh.assert_called_once_with("pr", "ready", "7", "--repo", REPO)
        git.assert_called_with("push", f"--force-with-lease={ci.SYNC_REF}:{MAIN}", "origin", f"{CHILD}:{ci.SYNC_REF}")

    def test_existing_sync_pr_moves_to_staging_before_push(self):
        events = unittest.mock.Mock()
        events.git.side_effect = [f"{MAIN}\t{ci.SYNC_REF}", "", OLDER, ""]
        events.api.side_effect = [
            sync_pr(draft=True),
            sync_pr(base=ci.STAGING_BASE, draft=True),
            sync_pr(CHILD, draft=True),
        ]
        with (
            patch.object(ci, "git", events.git),
            patch.object(ci, "api", events.api),
            patch.object(ci, "github", events.github),
            patch.object(ci, "paged", return_value=[sync_pr()]),
            patch.object(ci, "is_ancestor", return_value=True),
            patch.object(ci, "sync_commit", return_value=CHILD),
        ):
            self.assertEqual(ci.update_sync_pr(REPO, MAIN), (7, CHILD, MAIN))
        self.assertEqual(events.mock_calls[2:], [
            call.git("ls-remote", "--refs", "origin", f"refs/heads/{ci.STAGING_BASE}"),
            call.github("pr", "ready", "7", "--repo", REPO, "--undo"),
            call.api(REPO, "pulls/7"),
            call.github("pr", "merge", "7", "--repo", REPO, "--disable-auto"),
            call.api(REPO, "pulls/7", "--method", "PATCH", "-f", f"base={ci.STAGING_BASE}"),
            call.git("push", f"--force-with-lease={ci.SYNC_REF}:{MAIN}", "origin", f"{CHILD}:{ci.SYNC_REF}"),
            call.api(REPO, "pulls/7", "--method", "PATCH", "-f", "base=dev"),
            call.github("pr", "ready", "7", "--repo", REPO),
        ])

    def test_missing_staging_branch_leaves_existing_sync_pr_untouched(self):
        live = sync_pr()
        with (
            patch.object(ci, "paged", return_value=[live]),
            patch.object(ci, "git", side_effect=[f"{MAIN}\t{ci.SYNC_REF}", "", ""]) as git,
            patch.object(ci, "is_ancestor", return_value=True),
            patch.object(ci, "sync_commit", return_value=CHILD),
            patch.object(ci, "api") as api,
            patch.object(ci, "github") as gh,
        ):
            with self.assertRaisesRegex(ValueError, "required staging branch"):
                ci.update_sync_pr(REPO, MAIN)
        self.assertEqual([args[0] for args, _ in git.call_args_list], ["ls-remote", "fetch", "ls-remote"])
        api.assert_not_called()
        gh.assert_not_called()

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
            ([run], [{**receipt, "target_url": f"{url}/attempts/1"}, receipt], (50, "published")),
            ([run], [{**receipt, "state": "failure"}, receipt], (50, "missing-status")),
            ([run], [receipt], (50, "published")),
        ):
            with self.subTest(runs=runs, statuses=statuses), patch.object(ci, "paged", side_effect=[runs, statuses]):
                self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD), expected)
        with patch.object(ci, "paged", side_effect=[[run], []]):
            self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD, after=50), (50, "missing"))
        for newer in (
            {**run, "id": 51, "status": "in_progress", "conclusion": None},
            {**run, "id": 51, "conclusion": "cancelled"},
        ):
            with self.subTest(newer=newer), patch.object(ci, "paged", side_effect=[[newer, run], [receipt]]):
                self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD, after=51), (50, "published"))

    def test_cancelled_newer_dispatch_does_not_hide_an_active_retry(self):
        matching = {"head_sha": CHILD, "head_branch": ci.SYNC_BRANCH,
                    "display_title": "Release checks / PR 7 / dev / sync"}
        active = suite(50, 1, **matching, status="in_progress", conclusion=None)
        cancelled = suite(51, 2, **matching, conclusion="cancelled")
        for after in (0, 49, 51):
            with self.subTest(after=after), patch.object(ci, "paged", return_value=[cancelled, active]):
                self.assertEqual(ci.sync_dispatch_state(REPO, 7, CHILD, after), (50, "pending"))

    def test_waits_for_generated_head_and_its_mergeability(self):
        good = sync_pr(CHILD)
        reads = [sync_pr(OLDER), sync_pr(CHILD, draft=True), {**good, "mergeable": None}, good]
        with patch.object(ci, "api", side_effect=reads), patch.object(ci.time, "sleep") as sleep:
            self.assertEqual(ci.sync_mergeability(REPO, 7, MAIN, CHILD, OLDER), (good, "open"))
            self.assertEqual(sleep.call_count, 3)

    def test_resume_after_retargeting_draft_to_dev(self):
        with (
            patch.object(ci, "git", side_effect=[f"{CHILD}\t{ci.SYNC_REF}", ""]) as git,
            patch.object(ci, "paged", return_value=[sync_pr(CHILD, draft=True)]),
            patch.object(ci, "is_ancestor", return_value=True),
            patch.object(ci, "sync_commit", return_value=CHILD),
            patch.object(ci, "api") as api,
            patch.object(ci, "github") as gh,
        ):
            self.assertEqual(ci.update_sync_pr(REPO, MAIN), (7, CHILD, CHILD))
        self.assertEqual([args[0] for args, _ in git.call_args_list], ["ls-remote", "fetch"])
        api.assert_not_called()
        gh.assert_called_once_with("pr", "ready", "7", "--repo", REPO)

    def test_rejects_unrelated_head_while_waiting_for_mergeability(self):
        with patch.object(ci, "api", return_value=sync_pr(MAIN)), patch.object(ci.time, "sleep") as sleep:
            with self.assertRaisesRegex(ValueError, "selected sync commit"):
                ci.sync_mergeability(REPO, 7, MAIN, CHILD, OLDER)
            sleep.assert_not_called()

    def test_prepare_retries_older_merge_and_hands_off_exact_candidate(self):
        with (
            patch.object(ci, "git", return_value=MAIN),
            patch.object(ci, "dev_contains", side_effect=[False, False, False]),
            patch.object(ci, "fast_forward_dev", return_value=False),
            patch.object(ci, "retract_dev_status"),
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

    def test_sync_preparation_recovers_missing_parked_and_retargeted_prs(self):
        staged = sync_pr(MAIN, base=ci.STAGING_BASE, draft=True)
        draft = sync_pr(CHILD, draft=True)
        ready = sync_pr(CHILD)
        for prs, refs, replies, methods in (
            ([], "", [staged, draft, ready], ["POST", "PATCH", "GET"]),
            ([staged], f"{MAIN}\t{ci.SYNC_REF}", [draft, ready], ["PATCH", "GET"]),
            ([draft], f"{CHILD}\t{ci.SYNC_REF}", [ready], ["GET"]),
            ([ready], f"{CHILD}\t{ci.SYNC_REF}", [ready], ["GET"]),
        ):
            def git(*args):
                if args[:2] == ("rev-parse", "HEAD"):
                    return MAIN
                if args[:3] == ("ls-remote", "--refs", "origin"):
                    return refs if args[3] == ci.SYNC_REF else f"{OLDER}\trefs/heads/{ci.STAGING_BASE}"
                return ""

            with (
                self.subTest(prs=prs),
                patch.object(ci, "paged", return_value=prs),
                patch.object(ci, "git", side_effect=git),
                patch.object(ci, "sync_ref_is_owned", return_value=True),
                patch.object(ci, "sync_commit", return_value=CHILD),
                patch.object(ci, "fast_forward_dev", return_value=False),
            patch.object(ci, "retract_dev_status"),
                patch.object(ci, "dev_contains", return_value=False) as contains,
                patch.object(ci, "api", side_effect=replies) as api,
                patch.object(ci, "github") as gh,
            ):
                self.assertEqual(ci.sync_dev(REPO), (MAIN, 7, CHILD))
                self.assertEqual(contains.call_args_list, [call(MAIN), call(MAIN)])
                self.assertEqual([request.args[3] if len(request.args) > 2 else "GET"
                                  for request in api.call_args_list], methods)
                self.assertEqual(gh.call_args_list, [] if prs == [ready] else [
                    call("pr", "ready", "7", "--repo", REPO),
                ])

    def test_sync_preparation_does_nothing_when_dev_contains_main(self):
        with (
            patch.object(ci, "git", return_value=MAIN),
            patch.object(ci, "dev_contains", return_value=True) as contains,
            patch.object(ci, "close_obsolete_sync_prs") as close,
            patch.object(ci, "update_sync_pr") as update,
        ):
            self.assertIsNone(ci.sync_dev(REPO))
            contains.assert_called_once_with(MAIN)
            close.assert_called_once_with(REPO)
            update.assert_not_called()

    def test_finish_requires_the_exact_generated_child_of_a_main_snapshot(self):
        argv = ["ci_validation.py", "finish-sync", "--pr", "7", "--sha", CHILD, "--main-sha", MAIN]
        for in_main, generated, exit_code in ((True, CHILD, 0), (False, CHILD, 1), (True, OLDER, 1)):
            with (
                self.subTest(in_main=in_main, generated=generated),
                patch.dict(os.environ, GITHUB_REPOSITORY=REPO),
                patch.object(sys, "argv", argv),
                patch.object(ci, "is_ancestor", return_value=in_main) as ancestor,
                patch.object(ci, "sync_commit", return_value=generated) as commit,
                patch.object(ci, "wait_for_sync_status", return_value="done") as wait,
            ):
                self.assertEqual(ci.main(), exit_code)
                ancestor.assert_called_once_with(MAIN, "HEAD")
                if in_main:
                    commit.assert_called_once_with(MAIN, 7)
                else:
                    commit.assert_not_called()
                if exit_code == 0:
                    wait.assert_called_once_with(REPO, 7, MAIN, CHILD)
                else:
                    wait.assert_not_called()

    def test_green_sync_disarms_existing_auto_merge_and_pins_the_direct_merge(self):
        ready = {**sync_pr(CHILD), "auto_merge": None}
        merged = sync_pr(CHILD, merged=True)
        for method in ("squash", "merge"):
            armed = {**ready, "auto_merge": {"merge_method": method}}
            with (
                self.subTest(method=method),
                patch.object(ci, "api", side_effect=[armed, ready, {"merged": True}, merged]) as api,
                patch.object(ci, "sync_dispatch_state", return_value=(51, "published")),
                patch.object(ci, "dev_contains", return_value=True) as contains,
                patch.object(ci, "github") as gh,
            ):
                self.assertEqual(ci.wait_for_sync_status(REPO, 7, MAIN, CHILD), "done")
                contains.assert_called_once_with(MAIN)
                gh.assert_called_once_with("pr", "merge", "7", "--repo", REPO, "--disable-auto")
                self.assertEqual(api.call_args_list, [
                    call(REPO, "pulls/7"), call(REPO, "pulls/7"),
                    call(REPO, "pulls/7/merge", "--method", "PUT", "-f", f"sha={CHILD}", "-f", "merge_method=merge"),
                    call(REPO, "pulls/7"),
                ])

    def test_retargeted_sync_pr_is_reported_without_retrying_the_merge(self):
        live = {**sync_pr(CHILD), "auto_merge": None}
        retargeted = sync_pr(CHILD, base="other")
        for reads, paths in (
            ([live, retargeted], ["pulls/7", "pulls/7"]),
            ([live, live, {"merged": True}, sync_pr(CHILD, base="other", merged=True)],
             ["pulls/7", "pulls/7", "pulls/7/merge", "pulls/7"]),
            ([live, live, subprocess.CalledProcessError(1, ["gh", "api"]), retargeted],
             ["pulls/7", "pulls/7", "pulls/7/merge", "pulls/7"]),
        ):
            with (
                self.subTest(reads=reads),
                patch.object(ci, "api", side_effect=reads) as api,
                patch.object(ci, "sync_dispatch_state", return_value=(51, "published")),
                patch.object(ci, "dev_contains") as contains,
                patch.object(ci, "github") as gh,
            ):
                with self.assertRaisesRegex(ValueError, "Expected dev, found other"):
                    ci.wait_for_sync_status(REPO, 7, MAIN, CHILD)
                self.assertEqual([request.args[1] for request in api.call_args_list], paths)
                contains.assert_not_called()
                gh.assert_not_called()

    def test_superseded_head_cannot_dispatch_or_merge(self):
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
            patch.object(ci, "api", side_effect=[live] * 6 + [{"merged": True}, sync_pr(CHILD, merged=True)]) as api,
            patch.object(ci, "sync_dispatch_state", side_effect=[(0, "missing"), (50, "failed"),
                                                                (50, "missing"), (51, "published")]) as state,
            patch.object(ci, "dev_contains", return_value=True),
            patch.object(ci, "github") as gh,
            patch.object(ci.time, "sleep"),
        ):
            self.assertEqual(ci.wait_for_sync_status(REPO, 7, MAIN, CHILD), "done")
        self.assertEqual([args[0] for args, _ in gh.call_args_list], ["workflow", "workflow"])
        self.assertEqual(state.call_args_list[-2:], [call(REPO, 7, CHILD, 50)] * 2)
        self.assertEqual(api.call_args_list[-2].args[1:4], ("pulls/7/merge", "--method", "PUT"))

    def test_scheduled_sync_resumes_after_two_failed_dispatches(self):
        live = {**sync_pr(CHILD), "auto_merge": None}
        with (
            patch.object(ci, "api", side_effect=[live] * 7 + [{"merged": True}, sync_pr(CHILD, merged=True)]) as api,
            patch.object(ci, "sync_dispatch_state", side_effect=[
                (50, "failed"), (50, "failed"), (51, "failed"),
                (51, "failed"), (51, "failed"), (52, "published"),
            ]),
            patch.object(ci, "dev_contains", return_value=True),
            patch.object(ci, "github") as gh,
        ):
            with self.assertRaisesRegex(ValueError, "after two attempts"):
                ci.wait_for_sync_status(REPO, 7, MAIN, CHILD)
            self.assertEqual(ci.wait_for_sync_status(REPO, 7, MAIN, CHILD), "done")
        self.assertEqual([args[0] for args, _ in gh.call_args_list], ["workflow", "workflow"])
        self.assertEqual(api.call_args_list[-2].args[1:4], ("pulls/7/merge", "--method", "PUT"))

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
