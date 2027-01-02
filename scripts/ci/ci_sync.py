"""Bring main back into dev after a release, without a pull request."""

import os
import subprocess
import sys
import time
from pathlib import Path

import ci_validation as ci
import package  # found through the path ci_validation adds
from github_release import COMMIT, REPOSITORY, github
from release_git import git

SUMMARY = __doc__
# One budget for the whole finishing job, below its timeout.
SYNC_DEADLINE = 180 * 60
SYNC_RECEIPT_WAIT = 120
# A dispatched run that is not listed by then never started.
SYNC_RUN_APPEAR = 5 * 60
SYNC_POLL = 30
PUSH_RETRY_DELAY = 5
SYNC_RUN_TITLE = "Release checks / PR none / dev / sync"


class SyncStopped(ValueError):
    """Nothing is left to try on a sync merge. `reason` is "checks" or "push"."""

    def __init__(self, reason: str, text: str):
        super().__init__(text)
        self.reason = reason


def is_ancestor(ancestor: str, tip: str) -> bool:
    """Distinguish a negative ancestry test from a failed Git command."""
    result = subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, tip], check=False)
    if result.returncode not in (0, 1):
        result.check_returncode()
    return result.returncode == 0


def dev_tip() -> str:
    """Fetch dev and return its tip, also left in FETCH_HEAD."""
    git("fetch", "origin", "refs/heads/dev")
    return git("rev-parse", "FETCH_HEAD")


def dev_contains(main: str) -> bool:
    """Check current dev history against the snapshot this run must sync."""
    return is_ancestor(main, dev_tip())


def merge_commit(dev: str, main: str) -> str | None:
    """Create the reproducible merge of main into this dev tip, or None on a conflict."""
    merged = subprocess.run(
        ["git", "merge-tree", "--write-tree", dev, main], check=False, capture_output=True, encoding="utf-8",
    )
    # Exit 1 also reports some errors; only a conflict prints the tree it got to.
    if merged.returncode == 1 and merged.stdout.strip():
        return None
    merged.check_returncode()
    stamp = git("show", "-s", "--format=%cI", main)
    identity = os.environ.copy()
    for role in ("AUTHOR", "COMMITTER"):
        identity.update({
            f"GIT_{role}_NAME": ci.BOT,
            f"GIT_{role}_EMAIL": f"{ci.BOT}@users.noreply.github.com",
            f"GIT_{role}_DATE": stamp,
        })
    return subprocess.check_output(
        ["git", "-c", "commit.gpgsign=false", "commit-tree", merged.stdout.split()[0],
         "-p", dev, "-p", main, "-m", ci.SYNC_TITLE],
        env=identity, encoding="utf-8",
    ).strip()


def sync_parent(head: str, main: str) -> str | None:
    """Return the dev parent of a generated merge of main history, else None."""
    parents = git("show", "-s", "--format=%P", head).split()
    if len(parents) != 2 or not is_ancestor(parents[1], main) or merge_commit(*parents) != head:
        return None
    return parents[0]


def verify_head(sha: str) -> str:
    """Check the dispatched sync candidate and return its dev parent."""
    git("fetch", "origin", "refs/heads/main")
    main = git("rev-parse", "FETCH_HEAD")
    parent = sync_parent(sha, main)
    if parent is None or not is_ancestor(parent, dev_tip()):
        raise ValueError(f"{sha} is not the generated merge of main into dev.")
    return parent


def same_tree(first: str, second: str) -> bool:
    """Compare the content of two commits."""
    return git("rev-parse", f"{first}^{{tree}}") == git("rev-parse", f"{second}^{{tree}}")


def release_evidence(repo: str, main: str) -> tuple[int, str]:
    """Prove that the release already tested main's tree.

    Return the release PR number and the link of its verdict's run.
    """
    parents = git("show", "-s", "--format=%P", main).split()
    if len(parents) != 2:
        raise ValueError("The selected main commit is not a release merge.")
    before, released = parents
    # A PR run tests the head merged into the main tip of its time. Main only
    # moves forward, so a head containing the last tip was tested as its own tree.
    if not is_ancestor(before, released):
        raise ValueError("The released head was not up to date with main.")
    if not same_tree(main, released):
        raise ValueError("Main's tree differs from the released head's tree.")
    merged = [
        pr for pr in ci.paged(repo, f"commits/{released}/pulls")
        if pr["merged_at"] and pr["merge_commit_sha"] == main and ci.matches_head(pr, "main", released)
        and ci.same_repo(pr, repo) and pr["head"]["ref"].startswith("release/")
    ]
    if len(merged) != 1:
        raise ValueError(f"No single release PR merged {released} as {main}.")
    number = merged[0]["number"]
    state, run = ci.head_verdict(repo, merged[0], released)
    if state != "success":
        raise ValueError(f"{ci.status_context('main')} of release PR #{number} is {state}.")
    return number, ci.status_target(run)


def push_dev(sha: str) -> None:
    """Fast-forward dev. A plain push: GitHub rejects it if dev moved meanwhile."""
    push = ("push", "origin", f"{sha}:refs/heads/dev")
    try:
        git(*push)
    except subprocess.CalledProcessError:
        # The new status may not be visible to branch protection yet.
        time.sleep(PUSH_RETRY_DELAY)
        git(*push)


def fast_forward_dev(repo: str, main: str) -> bool:
    """Move dev to a main commit the release already tested.

    Expects dev's tip in FETCH_HEAD. Return False when a merge commit is needed.
    """
    try:
        if not is_ancestor("FETCH_HEAD", main):
            raise ValueError("Dev has commits that main lacks.")
        number, target = release_evidence(repo, main)
        ci.post_status(repo, main, "dev", "success", f"Release PR #{number}", target)
        push_dev(main)
    except (ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Syncing dev through a merge commit. {error}", flush=True)
        return False
    print(f"Fast-forwarded dev to {main} on the verdict of release PR #{number}.", flush=True)
    return True


def retract_dev_status(repo: str, main: str) -> None:
    """Turn a ci-ok (dev) success red on a main commit dev did not take.

    It would otherwise vouch for that commit after dev has diverged.
    """
    latest = next((item for item in ci.paged(repo, f"commits/{main}/statuses")
                   if item["context"] == ci.status_context("dev")), None)
    if latest and latest["state"] == "success" and (latest.get("creator") or {}).get("login") == ci.BOT:
        ci.post_status(repo, main, "dev", "failure", "Dev was not fast-forwarded to this commit",
                       latest["target_url"])


def run_url() -> str:
    """Link the workflow run that is speaking."""
    server, repo, run = (os.environ[name] for name in ("GITHUB_SERVER_URL", "GITHUB_REPOSITORY", "GITHUB_RUN_ID"))
    return f"{server}/{repo}/actions/runs/{run}"


def has_report(repo: str, main: str, *marks: str) -> bool:
    """Find the bot's own comment about one of these problems. Nobody else's comment counts."""
    return any(item["user"]["login"] == ci.BOT and f"<!-- release-sync {mark} -->" in item["body"]
               for item in ci.paged(repo, f"commits/{main}/comments") for mark in marks)


def left_alone(repo: str, main: str, head: str) -> bool:
    """Tell whether a scheduled start must skip a head that already stopped."""
    stopped = (f"stopped checks {head}", f"stopped push {head}")
    if os.environ["GITHUB_EVENT_NAME"] != "schedule" or not has_report(repo, main, *stopped):
        return False
    print(f"Sync already stopped at {head}. A new dev or main tip, or a manual run, starts again.")
    return True


def report_once(repo: str, main: str, mark: str, text: str) -> None:
    """Notify the owner of a problem with one comment on the main commit."""
    print(f"::warning::{text}", flush=True)
    if has_report(repo, main, mark):
        return
    body = f"@{ci.OWNER} {text} [Run log]({run_url()})\n\n<!-- release-sync {mark} -->"
    ci.api(repo, f"commits/{main}/comments", "--method", "POST", "-f", f"body={body}")


def sync_branch_tip() -> str:
    """Read the reserved branch, empty if it does not exist."""
    refs = git("ls-remote", "--refs", "origin", ci.SYNC_REF).splitlines()
    return next((sha for sha, ref in (line.split("\t") for line in refs) if ref == ci.SYNC_REF), "")


def replaceable(old: str, main: str) -> bool:
    """Accept a head without work of its own: held by main or dev, or made from them."""
    git("fetch", "--no-write-fetch-head", "origin", old)
    if is_ancestor(old, main) or is_ancestor(old, dev_tip()):
        return True
    parents = git("show", "-s", "--format=%P", old).split()
    if len(parents) == 1:
        # The head of an earlier sync PR only repeats a main commit.
        return is_ancestor(parents[0], main) and same_tree(old, parents[0])
    parent = sync_parent(old, main)
    return parent is not None and is_ancestor(parent, dev_tip())


def push_sync_head(repo: str, main: str) -> str | None:
    """Put the merge of main into the live dev tip on the reserved branch.

    Return None when there is nothing to check: a problem the owner already
    knows about once, or a head that a scheduled start must leave alone.
    """
    head = merge_commit(dev_tip(), main)
    if head is None:
        report_once(repo, main, "conflict", "main conflicts with dev, so dev did not take this release. "
                    "Merge main into dev in a reviewed PR.")
        return None
    if left_alone(repo, main, head):
        return None
    old = sync_branch_tip()
    if old == head:
        return head
    if old and not replaceable(old, main):
        report_once(repo, main, f"branch {old}", f"{ci.SYNC_BRANCH} holds {old}, which sync does not overwrite. "
                    "Delete the branch once its commits are not needed.")
        return None
    try:
        # Each merge replaces the last one, so only the lease protects this bot branch.
        git("push", f"--force-with-lease={ci.SYNC_REF}:{old}", "origin", f"{head}:{ci.SYNC_REF}")
    except subprocess.CalledProcessError:
        report_once(repo, main, f"push {head}", f"The merge {head} could not be pushed to {ci.SYNC_BRANCH}. "
                    "If it persists, merge main into dev in a reviewed PR.")
        return None
    return head


def prepare(repo: str) -> tuple[str, str] | None:
    """Fast-forward dev, or return main and the merge commit that needs checks."""
    main = git("rev-parse", "HEAD")
    if dev_contains(main):
        return None
    git("merge-base", main, "FETCH_HEAD")
    # A push can succeed although its response was lost.
    if fast_forward_dev(repo, main) or dev_contains(main):
        return None
    # Also covers a run that stopped between the status and the push.
    retract_dev_status(repo, main)
    head = push_sync_head(repo, main)
    return None if head is None else (main, head)


def dispatch_state(repo: str, head: str, after: int = 0) -> tuple[int, str]:
    """Prefer a verified success or an active run for the exact candidate."""
    runs = ci.paged(repo, "actions/workflows/release-checks.yml/runs", "workflow_runs",
                    event="workflow_dispatch", branch=ci.SYNC_BRANCH, head_sha=head)
    matching = [run for run in runs if (
        run["head_sha"] == head and run["head_branch"] == ci.SYNC_BRANCH
        and (run.get("head_repository") or {}).get("full_name") == repo
        and run["display_title"] == SYNC_RUN_TITLE
    )]
    matching.sort(key=lambda run: run["id"], reverse=True)
    successful = [run for run in matching if run["status"] == "completed" and run["conclusion"] == "success"]
    if successful:
        statuses = ci.paged(repo, f"commits/{head}/statuses")
        receipts = [item for item in statuses if item["context"] == ci.status_context("dev")]
        verified = [
            item for item in receipts if item["state"] == "success" and item["description"] == ci.SYNC_TITLE
            and (item.get("creator") or {}).get("login") == ci.BOT
        ]
        if receipts and verified and receipts[0] == verified[0]:
            targets = {status["target_url"] for status in verified}
            for run in successful:
                if ci.status_target(run) in targets:
                    return run["id"], "published"

    active = next((run for run in matching if run["status"] != "completed"), None)
    if active is not None:
        # A retry can still be active even if a newer dispatch was cancelled.
        return active["id"], "pending"
    latest = next((run for run in matching if run["id"] > after), None)
    if latest is None:
        return after, "missing"
    return latest["id"], "missing-status" if latest["conclusion"] == "success" else "failed"


def sync_state(main: str, parent: str) -> str:
    """Tell whether dev took main, still is the merge's parent, or moved on."""
    if dev_contains(main):
        return "done"
    return "open" if git("rev-parse", "FETCH_HEAD") == parent else "moved"


def take_merge(main: str, head: str, parent: str) -> str:
    """Fast-forward dev to the tested merge, only from its own first parent."""
    state = sync_state(main, parent)
    if state != "open":
        return state
    try:
        push_dev(head)
    except subprocess.CalledProcessError:
        state = sync_state(main, parent)
        if state == "open":
            raise SyncStopped("push", f"GitHub refused to move dev to the tested merge {head}. "
                              "The push output in the run log names the rule.") from None
        return state
    print(f"Fast-forwarded dev to the tested merge {head}.", flush=True)
    return "done"


def standing(main: str, head: str, parent: str) -> str:
    """Tell whether this candidate is still worth checking."""
    state = sync_state(main, parent)
    return "replaced" if state == "open" and sync_branch_tip() != head else state


def watch_merge(repo: str, main: str, head: str, deadline: float) -> str:
    """Watch an exact dispatch, replace it once if it fails, then move dev.

    Return "done", "moved", "replaced" or "overdue". Raise once both attempts are used up.
    """
    parent = git("rev-parse", f"{head}^1")
    run_id, verdict = dispatch_state(repo, head)
    for attempt in range(2):
        after = 0
        if attempt or verdict in ("missing", "failed"):
            state = standing(main, head, parent)
            if state != "open":
                return state
            after = run_id
            print(f"Dispatching sync checks at {head} (attempt {attempt + 1}/2).", flush=True)
            try:
                github(
                    "workflow", "run", "release-checks.yml", "--repo", repo, "--ref", ci.SYNC_BRANCH,
                    "-f", "base=dev", "-f", f"sync_head={head}",
                )
            except subprocess.CalledProcessError as error:
                print(f"The dispatch failed. {error}", flush=True)
                verdict = "failed"
                continue
        waiting_for, expires = None, 0.0
        while True:
            observed, verdict = dispatch_state(repo, head, after)
            run_id = max(run_id, observed)
            if verdict == "published":
                return take_merge(main, head, parent)
            if dev_contains(main):
                return "done"
            now = time.monotonic()
            # A run or status that stays away fails the attempt; only an active run may outlast the deadline.
            grace = {"missing": SYNC_RUN_APPEAR, "missing-status": SYNC_RECEIPT_WAIT}.get(verdict)
            if verdict != waiting_for:
                waiting_for, expires = verdict, now + (grace or 0)
            if verdict == "failed" or (grace is not None and now >= expires):
                break
            if verdict == "pending" and now >= deadline:
                return "overdue"
            time.sleep(SYNC_POLL)
    state = standing(main, head, parent)
    if state != "open":
        return state
    raise SyncStopped("checks", f"Sync merge {head} did not publish ci-ok (dev) after two attempts ({verdict}).")


def check_merge(repo: str, main: str, head: str, deadline: float) -> str:
    """Watch one merge and report it when nothing is left to try on it."""
    try:
        return watch_merge(repo, main, head, deadline)
    except SyncStopped as error:
        report_once(repo, main, f"stopped {error.reason} {head}",
                    f"{error} Scheduled recovery leaves this merge alone.")
        return "stopped"


def finish(repo: str, main: str, head: str) -> None:
    """Bring the tested merge into dev, preparing it once more if dev moved on."""
    deadline = time.monotonic() + SYNC_DEADLINE
    # Another preparation may have replaced the branch since the checkout.
    git("fetch", "--no-write-fetch-head", "origin", head)
    if (not is_ancestor(main, "HEAD") or sync_parent(head, main) is None
            or git("rev-parse", f"{head}^2") != main):
        raise ValueError("The sync head is not the generated merge of the selected main snapshot.")
    # An earlier job in the queue may have given up on this very head.
    if left_alone(repo, main, head):
        return
    outcome = check_merge(repo, main, head, deadline)
    if outcome == "moved":
        print("Dev moved on. Preparing the merge again.", flush=True)
        head = push_sync_head(repo, main)
        if head is None:
            return
        outcome = check_merge(repo, main, head, deadline)
    if outcome not in ("done", "stopped"):
        print(f"Leaving the merge to a later start: it is {outcome}.", flush=True)


def write_outputs(path: Path, **values: str) -> None:
    """Append step outputs for the workflow."""
    with path.open("a", encoding="utf-8") as output:
        output.writelines(f"{name}={value}\n" for name, value in values.items())


class ArgumentParser(package.ArgumentParser):
    """Use the repository's shared script help format."""

    summary = SUMMARY


def main() -> int:
    """Run one step of the main to dev synchronization."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    preparing = commands.add_parser("prepare", help="fast-forward dev, or push the merge that needs checks")
    preparing.add_argument("--output", type=Path, required=True)
    checking = commands.add_parser("verify-head", help="check the candidate of a sync checks run")
    checking.add_argument("--sha", required=True)
    checking.add_argument("--output", type=Path, required=True)
    finishing = commands.add_parser("finish", help="wait for the checks and move dev")
    finishing.add_argument("--sha", required=True)
    finishing.add_argument("--main-sha", required=True)
    args = parser.parse_args()
    try:
        if any(not COMMIT.fullmatch(getattr(args, name)) for name in ("sha", "main_sha") if hasattr(args, name)):
            raise ValueError("Invalid commit SHA.")
        if args.command == "verify-head":
            parent = verify_head(args.sha)
            write_outputs(args.output, base="dev", base_sha=parent, head_sha=args.sha, head_branch=ci.SYNC_BRANCH)
            return 0
        repo = os.environ["GITHUB_REPOSITORY"]
        if not REPOSITORY.fullmatch(repo):
            raise ValueError("Invalid repository name.")
        if args.command == "finish":
            finish(repo, args.main_sha, args.sha)
        elif (candidate := prepare(repo)) is not None:
            write_outputs(args.output, main_sha=candidate[0], head_sha=candidate[1])
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"Sync of main into dev failed. {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
