"""The sync of main into dev, run against real Git repositories and a fake GitHub."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "ci"))
import ci_sync as sync  # noqa: E402
import ci_validation as ci  # noqa: E402

REPO = "example/agent-subprocess"


class SyncRepository(unittest.TestCase):
    """A bare origin and the workflow checkout of main, with diverged main and dev."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        self.origin, self.work = Path(folder.name, "origin.git"), Path(folder.name, "work")
        environ = patch.dict(os.environ, {
            "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.org",
            "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.org",
            "GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_SERVER_URL": "https://github.com",
            "GITHUB_REPOSITORY": REPO, "GITHUB_RUN_ID": "900",
        })
        environ.start()
        self.addCleanup(environ.stop)
        self.run_git("init", "-q", "--bare", "-b", "main", str(self.origin))
        self.run_git("-C", str(self.origin), "config", "uploadpack.allowAnySHA1InWant", "true")
        self.run_git("clone", "-q", str(self.origin), str(self.work))
        os.chdir(self.work)
        self.run_git("checkout", "-q", "-b", "main")
        self.commit("base", "file", "base\n")
        self.run_git("branch", "dev")
        self.main = self.commit("release", "release", "1\n")
        self.run_git("push", "-q", "origin", "main")
        self.run_git("checkout", "-q", "dev")
        self.commit("feature", "feature", "1\n")
        self.run_git("push", "-q", "origin", "dev")
        self.run_git("checkout", "-q", "main")

    def run_git(self, *args):
        return subprocess.check_output(["git", *args], text=True, stderr=subprocess.PIPE).strip()

    def commit(self, message, name, text):
        Path(name).write_text(text, encoding="utf-8")
        self.run_git("add", name)
        self.run_git("commit", "-q", "-m", message)
        return self.run_git("rev-parse", "HEAD")

    def move_dev(self, name, text="1\n"):
        """Merge a commit into dev behind the sync's back."""
        self.run_git("fetch", "-q", "origin", "dev")
        self.run_git("checkout", "-q", "--detach", "FETCH_HEAD")
        sha = self.commit(f"add {name}", name, text)
        self.run_git("push", "-q", "origin", f"{sha}:refs/heads/dev")
        self.run_git("checkout", "-q", "main")
        return sha

    def ref(self, branch):
        return self.run_git("-C", str(self.origin), "rev-parse", f"refs/heads/{branch}")

    def parents(self, sha):
        return self.run_git("show", "-s", "--format=%P", sha).split()


class FakeGitHub:
    """Runs, commit statuses and commit comments. A dispatch runs the real candidate and status code."""

    def __init__(self, case, outcomes=("success",)):
        self.case, self.outcomes = case, list(outcomes)
        self.runs, self.statuses, self.comments, self.dispatched = [], {}, {}, []
        self.during_run = lambda: None

    def dispatch(self, *args):
        head = args[-1].removeprefix("sync_head=")
        self.case.assertEqual(args, (
            "workflow", "run", "release-checks.yml", "--repo", REPO, "--ref", ci.SYNC_BRANCH,
            "-f", "base=dev", "-f", f"sync_head={head}",
        ))
        self.case.assertEqual(self.case.ref(ci.SYNC_BRANCH), head)
        self.dispatched.append(head)
        number = len(self.runs) + 1
        run = {
            "id": number, "run_attempt": 1, "head_sha": head, "head_branch": ci.SYNC_BRANCH,
            "head_repository": {"full_name": REPO}, "display_title": sync.SYNC_RUN_TITLE,
            "html_url": f"https://github.com/{REPO}/actions/runs/{number}",
        }
        self.runs.append(run)
        outcome = self.outcomes.pop(0) if len(self.outcomes) > 1 else self.outcomes[0]
        self.during_run()
        if outcome == "lost":
            self.runs.pop()
            return
        if outcome == "error":
            self.runs.pop()
            raise subprocess.CalledProcessError(1, "gh workflow run")
        if outcome == "active":
            run.update(status="in_progress", conclusion=None)
        else:
            self.complete(run, outcome)

    def complete(self, run, conclusion):
        run.update(status="completed", conclusion=conclusion)
        if conclusion != "success":
            return
        sha = run["head_sha"]
        if sha != self.case.ref(ci.SYNC_BRANCH):
            return
        sync.verify_head(sha)
        environ = {
            "GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_REF": ci.SYNC_REF, "GITHUB_SHA": sha,
            "SYNC_HEAD": sha, "GITHUB_SERVER_URL": "https://github.com",
            "GITHUB_RUN_ID": str(run["id"]), "GITHUB_RUN_ATTEMPT": "1",
        }
        with patch.dict(os.environ, environ):
            ci.publish_status(REPO, 0, "dev", sha, "success")

    def api(self, repo, path, *args):
        fields = dict(item.split("=", 1) for item in args[3::2])
        kind, _, rest = path.partition("/")
        if path == f"git/ref/heads/{ci.SYNC_BRANCH}":
            return {"object": {"sha": self.case.ref(ci.SYNC_BRANCH)}}
        if kind == "statuses":
            self.statuses.setdefault(rest, []).insert(0, {**fields, "creator": {"login": ci.BOT}})
            return {}
        sha = rest.removesuffix("/comments")
        self.comments.setdefault(sha, []).append({"body": fields["body"], "user": {"login": ci.BOT}})
        return {}

    def paged(self, repo, path, key=None, **query):
        if path.startswith("actions/workflows/"):
            return [run for run in self.runs if run["head_sha"] == query["head_sha"]]
        _, sha, kind = path.split("/")
        return list({"statuses": self.statuses, "comments": self.comments, "pulls": {}}[kind].get(sha, []))


class SyncTest(SyncRepository):
    clock = 0

    def sleep(self, seconds):
        self.clock += seconds

    @contextmanager
    def faked(self, fake, event="workflow_dispatch"):
        """Answer for GitHub and let only sleeps pass time."""
        with (
            patch.dict(os.environ, GITHUB_EVENT_NAME=event), patch.object(sync, "github", fake.dispatch),
            patch.object(ci, "api", fake.api), patch.object(ci, "paged", fake.paged),
            patch.object(sync.time, "monotonic", lambda: self.clock), patch.object(sync.time, "sleep", self.sleep),
        ):
            yield

    def start(self, fake=None, event="workflow_dispatch"):
        """Run the preparation and, when it hands over a merge, the finishing job."""
        fake = fake or FakeGitHub(self)
        with self.faked(fake, event):
            candidate = sync.prepare(REPO)
            if candidate is not None:
                sync.finish(REPO, *candidate)
        return fake

    def reject_pushes(self, branch):
        hook = self.origin / "hooks" / "pre-receive"
        hook.write_text(f'#!/bin/sh\nwhile read -r old new ref; do [ "$ref" != refs/heads/{branch} ] || exit 1; done\n',
                        encoding="utf-8", newline="\n")
        hook.chmod(0o755)

    def put_branch(self, sha):
        self.run_git("push", "-q", "-f", "origin", f"{sha}:{ci.SYNC_REF}")

    def made(self, tree_of, *parents, message=ci.SYNC_TITLE):
        """Commit the tree of `tree_of` on the given parents."""
        args = [item for parent in parents for item in ("-p", parent)]
        return self.run_git("commit-tree", f"{tree_of}^{{tree}}", *args, "-m", message)

    def own_work(self):
        """A commit on main's history that neither main nor dev holds."""
        self.run_git("checkout", "-q", "--detach", self.main)
        sha = self.commit("work", "work", "1\n")
        self.run_git("checkout", "-q", "main")
        return sha

    def assert_comments(self, fake, *marks):
        """One comment per mark, each naming the owner and linking its run."""
        bodies = [item["body"] for item in fake.comments.get(self.main, [])]
        self.assertEqual(len(bodies), len(marks))
        for body, mark in zip(bodies, marks):
            self.assertTrue(body.startswith(f"@{ci.OWNER} "))
            self.assertIn(f"[Run log](https://github.com/{REPO}/actions/runs/900)", body)
            self.assertTrue(body.endswith(f"<!-- release-sync {mark} -->"))

    def test_tested_merge_reaches_dev_without_a_pull_request(self):
        dev = self.ref("dev")
        fake = self.start()
        head = self.ref("dev")
        self.assertEqual(self.parents(head), [dev, self.main])
        self.assertEqual(fake.dispatched, [head])
        self.assertEqual(fake.statuses[head][0]["context"], "ci-ok (dev)")
        self.assertEqual(fake.comments, {})
        # A later start has nothing left to do.
        self.assertEqual(self.start(FakeGitHub(self)).dispatched, [])
        self.assertEqual(self.ref("dev"), head)

    def test_the_merge_is_reproducible_and_keeps_both_sides(self):
        dev = self.ref("dev")
        head = sync.merge_commit(dev, self.main)
        self.assertEqual(sync.merge_commit(dev, self.main), head)
        names = self.run_git("ls-tree", "--name-only", head).split()
        self.assertEqual(names, ["feature", "file", "release"])

    def test_dev_moved_during_the_checks_prepares_again(self):
        fake = FakeGitHub(self)
        moved = []
        fake.during_run = lambda: moved or moved.append(self.move_dev("late"))
        self.start(fake)
        first, second = fake.dispatched
        self.assertEqual(self.parents(second), [moved[0], self.main])
        self.assertEqual(self.ref("dev"), second)
        self.assertNotEqual(first, second)

    def test_dev_moving_right_before_the_push_keeps_its_commit(self):
        push, moved = sync.push_dev, []

        def racing(sha):
            if not moved:
                moved.append(self.move_dev("race"))
            push(sha)

        with patch.object(sync, "push_dev", racing):
            fake = self.start()
        history = self.run_git("rev-list", self.ref("dev")).split()
        self.assertIn(moved[0], history)
        self.assertIn(self.main, history)
        self.assertEqual(len(fake.dispatched), 2)

    def test_a_dev_that_moves_again_is_left_to_the_next_start(self):
        fake = FakeGitHub(self)
        names = iter(range(99))
        fake.during_run = lambda: self.move_dev(f"late{next(names)}")
        self.start(fake)
        self.assertEqual(len(fake.dispatched), 2)
        self.assertNotIn(self.main, self.run_git("rev-list", self.ref("dev")).split())
        self.assertEqual(fake.comments, {})

    def test_both_rounds_share_one_deadline(self):
        fake = FakeGitHub(self, ["success", "active"])

        def slow():
            if len(fake.dispatched) == 1:
                self.clock += sync.SYNC_DEADLINE - sync.SYNC_POLL
                self.move_dev("late")

        fake.during_run = slow
        self.start(fake)
        self.assertEqual(len(fake.dispatched), 2)
        self.assertLessEqual(self.clock, sync.SYNC_DEADLINE)

    def test_a_refused_push_after_red_checks_is_a_second_problem(self):
        fake = FakeGitHub(self, ["failure"])
        self.start(fake)
        head = fake.dispatched[0]
        self.reject_pushes("dev")
        fake.outcomes = ["success"]
        self.start(fake)
        self.start(fake, "schedule")
        self.assert_comments(fake, f"stopped checks {head}", f"stopped push {head}")
        self.assertEqual(len(fake.dispatched), 3)

    def test_runs_that_never_appear_end_in_one_comment(self):
        for deadline in (sync.SYNC_DEADLINE, 0):
            with self.subTest(deadline=deadline), patch.object(sync, "SYNC_DEADLINE", deadline):
                self.clock = 0
                self.move_dev(f"lost{deadline}")
                fake = FakeGitHub(self, ["lost"])
                self.start(fake)
                self.assertEqual(len(fake.dispatched), 2)
                self.assertLessEqual(self.clock, 2 * sync.SYNC_RUN_APPEAR)
                self.assertIn(f"stopped checks {fake.dispatched[0]}", fake.comments[self.main][-1]["body"])

    def test_prepare_skips_a_stopped_head(self):
        fake = FakeGitHub(self, ["failure"])
        self.start(fake)
        with self.faked(fake, "schedule"):
            self.assertIsNone(sync.prepare(REPO))

    def test_queued_scheduled_jobs_do_not_repeat_a_stopped_head(self):
        fake = FakeGitHub(self, ["failure"])
        with self.faked(fake, "schedule"):
            handed_over = [sync.prepare(REPO), sync.prepare(REPO)]
            for candidate in handed_over:
                sync.finish(REPO, *candidate)
        self.assertEqual(handed_over[0], handed_over[1])
        self.assertEqual(len(fake.dispatched), 2)
        self.assert_comments(fake, f"stopped checks {fake.dispatched[0]}")

    def test_red_checks_get_one_comment_and_scheduled_starts_stay_quiet(self):
        dev = self.ref("dev")
        fake = FakeGitHub(self, ["failure"])
        self.start(fake)
        head = fake.dispatched[0]
        self.assertEqual((self.ref("dev"), len(fake.dispatched), fake.statuses), (dev, 2, {}))
        self.assert_comments(fake, f"stopped checks {head}")
        for _ in range(2):
            self.start(fake, "schedule")
        self.assertEqual(len(fake.dispatched), 2)
        # A manual run tries the stopped merge again, twice, without a second comment.
        self.start(fake)
        self.assertEqual(len(fake.dispatched), 4)
        self.assert_comments(fake, f"stopped checks {head}")
        # A new dev tip is a new candidate.
        self.move_dev("repair")
        self.start(fake, "schedule")
        second = fake.dispatched[-1]
        self.assertEqual(len(fake.dispatched), 6)
        self.assert_comments(fake, f"stopped checks {head}", f"stopped checks {second}")
        fake.outcomes = ["success"]
        self.start(fake)
        self.assertEqual(self.ref("dev"), fake.dispatched[-1])

    def test_only_the_bots_comment_silences_a_scheduled_start(self):
        fake = FakeGitHub(self, ["failure"])
        head = sync.merge_commit(self.ref("dev"), self.main)
        fake.comments[self.main] = [{"body": f"<!-- release-sync stopped checks {head} -->", "user": {"login": "human"}}]
        self.start(fake, "schedule")
        self.assertEqual(len(fake.dispatched), 2)
        self.assertEqual([item["user"]["login"] for item in fake.comments[self.main]], ["human", ci.BOT])

    def test_a_refused_dispatch_stops_the_candidate(self):
        fake = FakeGitHub(self, ["error"])
        self.start(fake)
        self.start(fake, "schedule")
        self.assertEqual(len(fake.dispatched), 2)
        self.assert_comments(fake, f"stopped checks {fake.dispatched[0]}")

    def test_a_comment_that_cannot_be_posted_fails_the_run(self):
        fake = FakeGitHub(self, ["failure"])
        with (
            patch.object(sync, "report_once", side_effect=subprocess.CalledProcessError(1, "gh")),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            self.start(fake)

    def test_a_second_start_resumes_an_active_run(self):
        fake = FakeGitHub(self, ["active"])
        with patch.object(sync, "SYNC_DEADLINE", 0):
            self.start(fake)
        head = fake.dispatched[0]
        self.assertEqual(fake.comments, {})
        with patch.object(ci, "api", fake.api):
            fake.complete(fake.runs[0], "success")
        self.start(fake, "schedule")
        self.assertEqual((self.ref("dev"), fake.dispatched), (head, [head]))

    def test_a_second_start_after_green_checks_only_moves_dev(self):
        fake = FakeGitHub(self)
        with patch.object(sync, "take_merge", side_effect=KeyError("aborted")), self.assertRaises(KeyError):
            self.start(fake)
        self.start(fake)
        self.assertEqual((self.ref("dev"), len(fake.dispatched)), (fake.dispatched[0], 1))

    def test_a_refused_dev_push_gets_one_comment(self):
        self.reject_pushes("dev")
        dev = self.ref("dev")
        fake = FakeGitHub(self)
        self.start(fake)
        self.start(fake, "schedule")
        self.assertEqual((self.ref("dev"), len(fake.dispatched)), (dev, 1))
        self.assert_comments(fake, f"stopped push {fake.dispatched[0]}")
        self.assertIn("refused to move dev", fake.comments[self.main][0]["body"])

    def test_a_refused_branch_push_gets_one_comment(self):
        self.reject_pushes(ci.SYNC_BRANCH)
        fake = self.start()
        self.start(fake, "schedule")
        self.assert_comments(fake, f"push {sync.merge_commit(self.ref('dev'), self.main)}")
        self.assertEqual(fake.dispatched, [])

    def test_a_conflict_gets_one_comment_and_no_run(self):
        dev = self.move_dev("release", "other\n")
        fake = self.start()
        self.start(fake, "schedule")
        self.assert_comments(fake, "conflict")
        self.assertEqual((self.ref("dev"), fake.dispatched), (dev, []))

    def test_a_branch_with_its_own_work_is_left_alone_with_one_comment(self):
        work = self.own_work()
        unrelated = sync.merge_commit(work, self.main)
        for foreign in (work, unrelated):
            with self.subTest(foreign=foreign):
                self.put_branch(foreign)
                fake = self.start()
                self.start(fake, "schedule")
                self.assert_comments(fake, f"branch {foreign}")
                self.assertEqual((self.ref(ci.SYNC_BRANCH), fake.dispatched), (foreign, []))

    def test_an_old_sync_pr_head_that_dev_holds_is_replaced(self):
        # The head of the sync PR was merged into dev, then main and dev moved on.
        old = self.made(self.main, self.main, message="Sync main into dev (#7)")
        dev = self.ref("dev")
        merged = self.made(dev, dev, old, message="Merge pull request #7")
        self.run_git("push", "-q", "origin", f"{merged}:refs/heads/dev")
        self.put_branch(old)
        self.main = self.commit("next release", "release", "2\n")
        self.run_git("push", "-q", "origin", "main")
        self.move_dev("more")
        fake = self.start()
        self.assertEqual((self.ref("dev"), self.ref(ci.SYNC_BRANCH)), (fake.dispatched[0],) * 2)

    def test_a_head_with_content_is_replaced_once_dev_holds_it(self):
        work = self.own_work()
        dev = self.ref("dev")
        self.run_git("push", "-q", "origin", f"{self.made(dev, dev, work)}:refs/heads/dev")
        self.put_branch(work)
        self.main = self.commit("next release", "release", "2\n")
        self.run_git("push", "-q", "origin", "main")
        fake = self.start()
        self.assertEqual((self.ref(ci.SYNC_BRANCH), fake.comments), (fake.dispatched[0], {}))

    def test_an_old_sync_pr_head_that_only_repeats_main_is_replaced(self):
        self.put_branch(self.made(self.main, self.main, message="Sync main into dev (#7)"))
        fake = self.start()
        self.assertEqual((self.ref("dev"), fake.comments), (fake.dispatched[0], {}))

    def test_a_replaced_candidate_ends_quietly(self):
        for outcome, dispatches in (("failure", 1), (None, 0)):
            with self.subTest(outcome=outcome):
                other = self.own_work() if outcome else self.ref(ci.SYNC_BRANCH)
                fake = FakeGitHub(self, [outcome or "success"])
                with self.faked(fake):
                    main, head = self.main, sync.merge_commit(self.ref("dev"), self.main)
                    self.put_branch(head if outcome else other)
                    fake.during_run = lambda: self.put_branch(other)
                    sync.finish(REPO, main, head)
                self.assertEqual((len(fake.dispatched), fake.statuses, fake.comments), (dispatches, {}, {}))

    def test_finish_needs_the_merge_of_exactly_the_requested_main(self):
        head = sync.push_sync_head(REPO, self.main)
        newer = self.commit("newer release", "release", "2\n")
        fake = FakeGitHub(self)
        with patch.object(sync, "github", fake.dispatch), self.assertRaisesRegex(ValueError, "selected main"):
            sync.finish(REPO, newer, head)
        self.assertEqual(fake.dispatched, [])

    def test_only_the_generated_merge_of_main_into_dev_is_a_candidate(self):
        dev = self.ref("dev")
        head = sync.merge_commit(dev, self.main)
        self.assertEqual(sync.verify_head(head), dev)
        reversed_parents = sync.merge_commit(self.main, dev)
        crafted = self.made(dev, dev, self.main)
        unrelated = sync.merge_commit(self.own_work(), self.main)
        for sha in (dev, self.main, crafted, reversed_parents, unrelated):
            with self.subTest(sha=sha), self.assertRaisesRegex(ValueError, "not the generated merge"):
                sync.verify_head(sha)

    def test_git_errors_are_not_negative_results(self):
        with self.assertRaises(subprocess.CalledProcessError):
            sync.is_ancestor("f" * 40, self.main)
        with self.assertRaises(subprocess.CalledProcessError):
            sync.merge_commit("f" * 40, self.main)


class DispatchStateTest(unittest.TestCase):
    HEAD = "c" * 40

    def test_needs_the_receipt_of_the_exact_dispatch_attempt(self):
        url = f"https://github.com/{REPO}/actions/runs/50"
        run = {"id": 50, "run_attempt": 2, "status": "completed", "conclusion": "success", "html_url": url,
               "head_sha": self.HEAD, "head_branch": ci.SYNC_BRANCH, "head_repository": {"full_name": REPO},
               "display_title": sync.SYNC_RUN_TITLE}
        receipt = {"context": "ci-ok (dev)", "state": "success", "description": ci.SYNC_TITLE,
                   "target_url": f"{url}/attempts/2", "creator": {"login": ci.BOT}}
        for runs, statuses, expected in (
            ([], [], (0, "missing")),
            ([{**run, "head_sha": "a" * 40}], [receipt], (0, "missing")),
            ([{**run, "display_title": "Release checks / PR 6 / dev"}], [receipt], (0, "missing")),
            ([{**run, "head_branch": "other"}], [receipt], (0, "missing")),
            ([{**run, "head_repository": {"full_name": "other/repo"}}], [receipt], (0, "missing")),
            ([run], [{**receipt, "creator": {"login": "human"}}], (50, "missing-status")),
            ([run], [{**receipt, "description": "other"}], (50, "missing-status")),
            ([{**run, "status": "in_progress"}], [], (50, "pending")),
            ([{**run, "conclusion": "failure"}], [receipt], (50, "failed")),
            ([run], [], (50, "missing-status")),
            ([run], [{**receipt, "target_url": f"{url}/attempts/1"}], (50, "missing-status")),
            ([run], [{**receipt, "target_url": f"{url}/attempts/1"}, receipt], (50, "published")),
            ([run], [{**receipt, "state": "failure"}, receipt], (50, "missing-status")),
            ([run], [receipt], (50, "published")),
        ):
            with self.subTest(runs=runs, statuses=statuses), patch.object(ci, "paged", side_effect=[runs, statuses]):
                self.assertEqual(sync.dispatch_state(REPO, self.HEAD), expected)
        with patch.object(ci, "paged", side_effect=[[run], []]):
            self.assertEqual(sync.dispatch_state(REPO, self.HEAD, after=50), (50, "missing"))
        for newer in (
            {**run, "id": 51, "status": "in_progress", "conclusion": None},
            {**run, "id": 51, "conclusion": "cancelled"},
        ):
            with self.subTest(newer=newer), patch.object(ci, "paged", side_effect=[[newer, run], [receipt]]):
                self.assertEqual(sync.dispatch_state(REPO, self.HEAD, after=51), (50, "published"))
        cancelled = {**run, "id": 51, "conclusion": "cancelled"}
        active = {**run, "status": "in_progress", "conclusion": None}
        for after in (0, 49, 51):
            with self.subTest(after=after), patch.object(ci, "paged", return_value=[cancelled, active]):
                self.assertEqual(sync.dispatch_state(REPO, self.HEAD, after), (50, "pending"))

    def test_waits_a_bounded_time_for_a_missing_status(self):
        states = [(50, "pending"), (50, "missing-status"), (50, "missing-status"), (51, "failed")]
        with (
            patch.object(sync, "git", return_value="b" * 40),
            patch.object(sync, "dispatch_state", side_effect=states),
            patch.object(sync, "sync_state", return_value="open"),
            patch.object(sync, "sync_branch_tip", return_value=self.HEAD),
            patch.object(sync, "dev_contains", return_value=False),
            patch.object(sync, "github") as gh,
            patch.object(sync, "SYNC_RECEIPT_WAIT", 0),
        ):
            with self.assertRaisesRegex(sync.SyncStopped, "after two attempts"):
                sync.watch_merge(REPO, "a" * 40, self.HEAD, float("inf"))
        gh.assert_called_once()


class FastForwardTest(unittest.TestCase):
    MAIN, OLDER, RELEASED = "a" * 40, "b" * 40, "d" * 40

    def released_pr(self, **updates):
        return {
            "number": 17, "base": {"ref": "main"}, "user": {"login": ci.BOT},
            "head": {"sha": self.RELEASED, "ref": "release/1.2.3", "repo": {"full_name": REPO}},
            "merged_at": "2026-12-21T23:18:47Z", "merge_commit_sha": self.MAIN, **updates,
        }

    def status(self, state="success", creator=ci.BOT):
        return {"context": "ci-ok (dev)", "state": state, "creator": {"login": creator}, "target_url": "url"}

    def prepare(self, *, parents=None, trees=("tree", "tree"), prs=None, verdict="success", up_to_date=True,
                dev_ancestor=True, pushes=(), post_fails=False, contains=(False, False), statuses=(),
                retract_fails=False):
        """Run prepare with the real posting helper. Return its result and the steps.

        A False in `pushes` rejects that push attempt. `statuses` are on main before
        the run. `contains` answers each check of main against dev.
        """
        events, pushes, posted, contains = [], list(pushes), list(statuses), list(contains)

        def git(*args):
            if args[:2] == ("rev-parse", "HEAD"):
                return self.MAIN
            if args[0] == "show":
                return parents if parents is not None else f"{self.OLDER} {self.RELEASED}"
            if args[0] == "rev-parse":
                return trees[0] if args[1] == f"{self.MAIN}^{{tree}}" else trees[1]
            if args[0] == "push":
                self.assertEqual(args, ("push", "origin", f"{self.MAIN}:refs/heads/dev"))
                events.append("push")
                if pushes and not pushes.pop(0):
                    raise subprocess.CalledProcessError(1, "git push")
            return ""

        def is_ancestor(ancestor, tip):
            if (ancestor, tip) == (self.OLDER, self.RELEASED):
                return up_to_date
            self.assertEqual((ancestor, tip), ("FETCH_HEAD", self.MAIN))
            return dev_ancestor

        def head_verdict(repo, pr, sha):
            self.assertEqual(sha, self.RELEASED)
            run = {"html_url": f"https://github.com/{REPO}/actions/runs/9", "run_attempt": 1}
            return verdict, run if verdict == "success" else None

        def api(repo, path, *args):
            fields = dict(item.split("=", 1) for item in args[3::2])
            self.assertEqual((path, fields["context"]), (f"statuses/{self.MAIN}", "ci-ok (dev)"))
            state = fields["state"]
            events.append("status" if state == "success" else state)
            if post_fails if state == "success" else retract_fails:
                raise subprocess.CalledProcessError(1, "gh")
            posted.insert(0, self.status(state))
            return {}

        def paged(repo, path, **query):
            if path == f"commits/{self.MAIN}/statuses":
                return list(posted)
            return [self.released_pr()] if prs is None else prs

        with (
            patch.object(sync, "git", side_effect=git),
            patch.object(ci, "paged", side_effect=paged),
            patch.object(ci, "api", side_effect=api),
            patch.object(ci, "head_verdict", side_effect=head_verdict),
            patch.object(sync, "is_ancestor", side_effect=is_ancestor),
            patch.object(sync, "dev_contains", side_effect=lambda sha: contains.pop(0)),
            patch.object(sync.time, "sleep"), patch.object(ci.time, "sleep"),
            patch.object(sync, "push_sync_head", return_value="c" * 40) as merge,
        ):
            result = sync.prepare(REPO)
        self.assertEqual(merge.called, result is not None)
        return result, events

    MERGE = ("a" * 40, "c" * 40)

    def test_fast_forwards_dev_after_posting_the_status(self):
        self.assertEqual(self.prepare(), (None, ["status", "push"]))

    def test_any_failed_condition_prepares_a_merge_without_a_status(self):
        cases = {
            "dev has own commits": {"dev_ancestor": False},
            "not a merge commit": {"parents": self.OLDER},
            "head behind main": {"up_to_date": False},
            "different tree": {"trees": ("main", "released")},
            "no release PR": {"prs": []},
            "another merge commit": {"prs": [self.released_pr(merge_commit_sha=self.OLDER)]},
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
                self.assertEqual(self.prepare(**case), (self.MERGE, []))

    def test_a_status_or_push_failure_is_bounded_and_prepares_a_merge(self):
        self.assertEqual(self.prepare(post_fails=True), (self.MERGE, ["status"] * ci.STATUS_ATTEMPTS))
        self.assertEqual(self.prepare(pushes=[False]), (None, ["status", "push", "push"]))
        # Dev moved or GitHub refuses the push: both attempts are rejected.
        self.assertEqual(self.prepare(pushes=[False, False]), (self.MERGE, ["status", "push", "push", "failure"]))
        self.assertEqual(self.prepare(pushes=[False, False], contains=(False, True)),
                         (None, ["status", "push", "push"]))

    def test_a_failing_retraction_stops_the_sync(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.prepare(pushes=[False, False], retract_fails=True)

    def test_a_later_run_retracts_the_status_an_interrupted_one_left(self):
        left = self.status()
        self.assertEqual(self.prepare(dev_ancestor=False, statuses=[left]), (self.MERGE, ["failure"]))
        for statuses in ([self.status("failure"), left], [self.status(creator="human")]):
            with self.subTest(statuses=statuses):
                self.assertEqual(self.prepare(dev_ancestor=False, statuses=statuses), (self.MERGE, []))


@unittest.skipUnless(shutil.which("ruby"), "workflow YAML inspection uses Ruby")
class SyncWorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflows = Path(__file__).resolve().parents[2] / ".github/workflows"
        names = ("recover-release-review", "release", "reconcile-release", "prepare-sync", "finish-sync",
                 "release-checks")
        cls.recovery, cls.release, cls.reconcile, cls.prepare, cls.finish, cls.checks = json.loads(
            subprocess.check_output([
                "ruby", "-rpsych", "-rjson", "-e",
                'puts JSON.generate(ARGV.map { |f| Psych.safe_load(File.read(f)) })',
                *(str(workflows / f"{name}.yml") for name in names),
            ], text=True))

    def steps(self, job):
        return [step["run"] for step in job["steps"] if "run" in step]

    def test_scheduled_and_release_jobs_prepare_and_finish_without_a_pull_request(self):
        self.assertIn("schedule", self.recovery["true"])
        jobs = self.recovery["jobs"]
        self.assertEqual(set(jobs), {"recover", "prepare-sync", "recover-sync"})
        self.assertTrue(jobs["recover"]["if"].startswith("github.event_name == 'workflow_run' &&"))
        # The preparing job pushes dev and the sync branch; no job may write pull requests.
        rights = {"actions": "read", "checks": "read", "contents": "write",
                  "pull-requests": "read", "statuses": "write"}
        self.assertEqual(self.prepare["jobs"]["prepare"]["permissions"], rights)
        self.assertEqual(self.release["jobs"]["reconcile"]["permissions"], rights)
        for job in (jobs["prepare-sync"], self.reconcile["jobs"]["sync"]):
            self.assertEqual(job["uses"], "./.github/workflows/prepare-sync.yml")
            self.assertEqual(job["permissions"], rights)
        self.assertEqual(jobs["prepare-sync"]["if"],
                         "github.event_name == 'schedule' && github.ref == 'refs/heads/main'")
        self.assertEqual(jobs["recover-sync"]["needs"], "prepare-sync")
        prepare = self.prepare["jobs"]["prepare"]
        self.assertEqual(prepare["steps"][0]["with"]["ref"], "refs/heads/main")
        self.assertEqual(self.steps(prepare), ['python3 scripts/ci/ci_sync.py prepare --output "$GITHUB_OUTPUT"'])
        finish = self.finish["jobs"]["finish"]
        rights = {"actions": "write", "statuses": "read", "contents": "write"}
        for job in (jobs["recover-sync"], self.release["jobs"]["finish-sync"], finish):
            self.assertEqual(job["permissions"], rights)
        for job in (jobs["recover-sync"], self.release["jobs"]["finish-sync"]):
            self.assertEqual(job["uses"], "./.github/workflows/finish-sync.yml")
            self.assertEqual(set(job["with"]), {"main_sha", "head_sha"})
        # The job pushes dev, so its checkout keeps the token.
        self.assertEqual(finish["steps"][0]["with"], {"ref": "refs/heads/main", "fetch-depth": 0})
        # One lock for every writer of sync/main, with no waiting job dropped.
        lock = {"group": "release-sync-branch", "cancel-in-progress": False, "queue": "max"}
        self.assertEqual((prepare["concurrency"], finish["concurrency"]), (lock, lock))
        grace = 2 * (sync.SYNC_RUN_APPEAR + sync.SYNC_RECEIPT_WAIT)
        self.assertLess(sync.SYNC_DEADLINE + grace, finish["timeout-minutes"] * 60)
        self.assertEqual(self.steps(finish),
                         ['python3 scripts/ci/ci_sync.py finish --sha "$HEAD_SHA" --main-sha "$MAIN_SHA"'])

    def test_a_sync_run_verifies_the_merge_from_history_and_has_no_pull_request(self):
        candidate = self.checks["jobs"]["candidate"]
        steps = {step.get("id"): step for step in candidate["steps"]}
        self.assertEqual((steps["sync"]["if"], steps["resolve"]["if"]),
                         ("inputs.sync_head", "${{ !inputs.sync_head }}"))
        self.assertIn('scripts/ci/ci_sync.py verify-head --sha "$SYNC_HEAD"', steps["sync"]["run"])
        self.assertIn('-z "$PR"', steps["sync"]["run"])
        for name, value in candidate["outputs"].items():
            self.assertEqual(value, f"${{{{ steps.sync.outputs.{name} || steps.resolve.outputs.{name} }}}}")


if __name__ == "__main__":
    unittest.main()
