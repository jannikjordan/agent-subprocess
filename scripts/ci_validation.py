"""Validate release CI, owner approval and main-to-dev sync."""

import json
import os
import subprocess
import sys
import time
from urllib.parse import urlencode

import package
from release import COMMIT, REPOSITORY, git, github

SUMMARY = __doc__
ACTIONS_APP = 15368
BOT = "github-actions[bot]"
OWNER = "jannikjordan"
SYNC_BRANCH = "sync/main"
SYNC_REF = f"refs/heads/{SYNC_BRANCH}"
FIXTURE_RUNNERS = ("ubuntu-24.04", "windows-2025", "macos-26")
RELEASE_TARGETS = (
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
    "aarch64-pc-windows-msvc",
    "x86_64-pc-windows-msvc",
)


def classifier_flags() -> dict[str, bool]:
    """Accept only the classifier's documented boolean outputs."""
    flags = {name.lower(): os.environ.get(name) for name in ("NODE", "DOTNET", "PACKAGING")}
    for name, value in flags.items():
        if value not in ("true", "false"):
            raise ValueError(f"Classifier flag {name} must be true or false.")
    return {name: value == "true" for name, value in flags.items()}


def required_jobs(base: str, packaging: bool) -> list[str]:
    """Return all required job names as they appear in the Jobs API."""
    if base not in ("dev", "main"):
        raise ValueError(f"Unsupported verdict base {base!r}.")
    expected = [
        f"Offline fixtures ({runner}{suffix})"
        for runner in FIXTURE_RUNNERS
        for suffix in ("", ", Python 3.15")
    ]
    if base == "main" or packaging:
        expected.append("Build artifacts / Python wheels and sdist")
        for target in RELEASE_TARGETS:
            expected.extend((f"Build artifacts / Core ({target})", f"Build artifacts / Smoke ({target})"))
    return expected


def verify_inventory(jobs: list[dict], expected: list[str]) -> None:
    """Require one successful result for every expected job."""
    for name in expected:
        outcomes = [job["conclusion"] for job in jobs if job["name"] == name]
        if outcomes != ["success"]:
            raise ValueError(f"Required job missing, ambiguous or unsuccessful: {name} ({outcomes}).")


def api(repo: str, path: str, *args: str) -> dict | list:
    """Read JSON from the repository API."""
    return json.loads(github("api", *args, f"repos/{repo}/{path}"))


def paged(repo: str, path: str, key: str | None = None, **query: str) -> list[dict]:
    """Collect all response pages, with an optional collection key."""
    params = urlencode({"per_page": 100, **query})
    pages = api(repo, f"{path}?{params}", "--paginate", "--slurp")
    return [item for page in pages for item in (page if key is None else page[key])]


def verify_pr_head(repo: str, number: int, base: str, sha: str) -> None:
    """Check that the PR still matches the suite's candidate."""
    if os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch":
        if sha != os.environ["GITHUB_SHA"]:
            raise ValueError(f"Dispatch tested {os.environ['GITHUB_SHA']}, expected PR head {sha}.")
    live = api(repo, f"pulls/{number}")
    if not matches_head(live, base, sha) or live["state"] != "open":
        raise ValueError(
            f"Stale verdict. Expected {base} at {sha}. "
            f"Live base/head: {live['base']['ref']} at {live['head']['sha']}."
        )


def verify_ci(repo: str, number: int, base: str, sha: str, run_id: int) -> None:
    """Use one inventory result for the legacy gate and the base verdict."""
    verify_pr_head(repo, number, base, sha)
    for dependency in ("CANDIDATE", "FIXTURES", "CLASSIFY"):
        if os.environ.get(dependency) != "success":
            raise ValueError(f"Required dependency {dependency.lower()} did not pass.")
    packaging = classifier_flags()["packaging"]
    artifacts = "success" if base == "main" or packaging else "skipped"
    if os.environ.get("ARTIFACTS") != artifacts:
        raise ValueError(f"Expected Build artifacts to conclude {artifacts}.")
    jobs = paged(repo, f"actions/runs/{run_id}/jobs", "jobs", filter="latest")
    verify_inventory(jobs, required_jobs(base, packaging))


def matches_head(pr: dict, base: str, sha: str) -> bool:
    """Match the destination and exact reviewed or tested SHA."""
    return pr["base"]["ref"] == base and pr["head"]["sha"] == sha


def same_repo(pr: dict, repo: str) -> bool:
    """Handle detached heads without treating them as same-repo PRs."""
    return (pr["head"]["repo"] or {}).get("full_name") == repo


def latest_verdict(repo: str, sha: str, base: str) -> dict | None:
    """Find the most recent Actions verdict at the exact head."""
    checks = paged(
        repo, f"commits/{sha}/check-runs", "check_runs",
        check_name=f"ci-ok ({base})", app_id=str(ACTIONS_APP), filter="all",
    )
    return max(checks, key=lambda check: check["id"], default=None)


def relevant_runs(repo: str, pr: dict) -> list[dict]:
    """Find Release checks runs for the same PR, SHA and main base."""
    number, head = pr["number"], pr["head"]
    title_prefix = "Release checks / PR "
    title = f"{title_prefix}{number} / main"
    runs = paged(repo, "actions/workflows/release-checks.yml/runs", "workflow_runs", head_sha=head["sha"])
    matching = []
    for run in runs:
        if (
            run["event"] not in ("pull_request", "workflow_dispatch")
            or (run.get("head_repository") or {}).get("full_name") != repo
            or run["head_sha"] != head["sha"] or run["head_branch"] != head["ref"]
        ):
            continue
        named = run["display_title"] == title
        links = run.get("pull_requests") or []
        linked = any(
            item["number"] == number and matches_head(item, "main", head["sha"])
            for item in links
        )
        legacy = len(links) == 1 and not run["display_title"].startswith(title_prefix)
        if (named and (not links or linked)) or (legacy and linked):
            matching.append(run)
    return matching


def attempt_path(run: dict) -> str:
    """Address the immutable attempt number even if the run is rerun."""
    return f"actions/runs/{run['id']}/attempts/{run['run_attempt']}"


def attempt_verdict(repo: str, run: dict, sha: str) -> str | None:
    """Read the verdict check for this attempt alone."""
    jobs = paged(repo, f"{attempt_path(run)}/jobs", "jobs")
    verdicts = [job for job in jobs if job["name"] == "ci-ok (main)"]
    if not verdicts:
        return None
    if len(verdicts) != 1:
        return "ambiguous"
    check_id = (verdicts[0]["check_run_url"] or "").rsplit("/", 1)[-1]
    if not check_id.isdecimal():
        return "invalid"
    check = api(repo, f"check-runs/{check_id}")
    if (
        (check["app"] or {}).get("id") != ACTIONS_APP or check["head_sha"] != sha
        or check["check_suite"]["id"] != run["check_suite_id"] or check["name"] != "ci-ok (main)"
    ):
        return "invalid"
    return check["conclusion"] or "pending"


def verdict_state(repo: str, runs: list[dict], sha: str) -> str:
    """Use the newest relevant start, retaining the cancelled-rerun exception."""
    if any(run["status"] != "completed" for run in runs):
        return "pending"
    candidates = [(run, None) for run in runs]
    while candidates:
        candidates.sort(
            key=lambda item: (item[0].get("run_started_at") or item[0]["created_at"], item[0]["id"])
        )
        run, verdict = candidates.pop()
        if verdict is None:
            verdict = attempt_verdict(repo, run, sha)
        if verdict is not None:
            return verdict
        if run["conclusion"] != "cancelled":
            return "missing"
        # Only a rerun with evidence from a prior attempt can fall back.
        while run["run_attempt"] > 1:
            run = api(repo, attempt_path({**run, "run_attempt": run["run_attempt"] - 1}))
            verdict = attempt_verdict(repo, run, sha)
            if verdict is not None:
                candidates.append((run, verdict))
                break
            if run["conclusion"] != "cancelled":
                return "missing"
        else:
            return "cancelled"
    return "pending"


def release_pr(repo: str, number: int, sha: str) -> dict:
    """Read the live PR and enforce the release destination and head."""
    pr = api(repo, f"pulls/{number}")
    author = pr["user"]["login"]
    release_author = author == "dependabot[bot]" or (
        author == BOT and pr["head"]["ref"].startswith("release/")
    )
    if not (matches_head(pr, "main", sha) and same_repo(pr, repo) and release_author):
        raise ValueError("PR base or head changed. Review the current head.")
    if not pr["merged"] and (pr["state"] != "open" or pr["draft"]):
        raise ValueError("The PR is closed or still a draft.")
    return pr


def approval_state(repo: str, number: int, sha: str, review_id: int) -> str:
    """Verify that the owner approval and CI still apply to this head."""
    pr = release_pr(repo, number, sha)
    if pr["merged"]:
        return "merged"
    decisive = [
        review for review in paged(repo, f"pulls/{number}/reviews")
        if review["user"]["login"] == OWNER
        and review["state"] in ("APPROVED", "CHANGES_REQUESTED", "DISMISSED")
    ]
    latest = max(decisive, key=lambda review: review["id"], default={})
    if (
        latest.get("id"), latest.get("state"), latest.get("author_association"), latest.get("commit_id")
    ) != (review_id, "APPROVED", "OWNER", sha):
        raise ValueError("The approval is no longer effective for this head.")

    runs = relevant_runs(repo, pr)
    state = verdict_state(repo, runs, sha)
    if state == "success" and relevant_runs(repo, pr) != runs:
        return "pending"
    return state


def wait_for_approval(repo: str, number: int, sha: str, review_id: int) -> None:
    """Poll without holding the merge and reconciliation lock."""
    deadline = time.monotonic() + 45 * 60
    while time.monotonic() < deadline:
        state = approval_state(repo, number, sha, review_id)
        if state == "merged":
            print("Approved head already merged into main.")
            return
        if state == "success":
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
                output.write("merge=true\n")
            return
        if state != "pending":
            raise ValueError(f"ci-ok (main) concluded {state} for the approved head.")
        time.sleep(30)
    raise ValueError("Timed out waiting for ci-ok (main) on the approved head.")


def merge_approved(repo: str, number: int, sha: str, review_id: int) -> None:
    """Revalidate all merge evidence while holding the PR merge lock."""
    rules = paged(repo, "rules/branches/main")
    reviews = [rule["parameters"] for rule in rules if rule["type"] == "pull_request"]
    checks = [rule["parameters"] for rule in rules if rule["type"] == "required_status_checks"]
    if not any(
        item["required_approving_review_count"] >= 1
        and item["require_code_owner_review"] and item["dismiss_stale_reviews_on_push"]
        for item in reviews
    ) or not any(
        item["strict_required_status_checks_policy"]
        and any(
            check["context"] == "ci-ok (main)" and check["integration_id"] == ACTIONS_APP
            for check in item["required_status_checks"]
        )
        for item in checks
    ):
        raise ValueError("Main's code owner and strict CI rules must be active before automatic merges.")

    state = approval_state(repo, number, sha, review_id)
    if state == "merged":
        return
    if state != "success":
        raise ValueError(f"ci-ok (main) is {state}. Wait for the active suite and rerun Release.")
    if not release_pr(repo, number, sha)["merged"]:
        print(github("pr", "merge", str(number), "--repo", repo, "--merge", "--match-head-commit", sha))


def is_ancestor(ancestor: str, tip: str) -> bool:
    """Distinguish a negative ancestry test from a failed Git command."""
    result = subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, tip], check=False)
    if result.returncode not in (0, 1):
        result.check_returncode()
    return result.returncode == 0


def dev_contains(main: str) -> bool:
    """Check current dev history against the snapshot this run must sync."""
    git("fetch", "origin", "refs/heads/dev")
    return is_ancestor(main, "FETCH_HEAD")


def is_sync_pr(pr: dict, repo: str) -> bool:
    """Recognize the bot's own sync PR independently of its state."""
    return (
        same_repo(pr, repo) and pr["head"]["ref"] == SYNC_BRANCH
        and pr["base"]["ref"] == "dev" and pr["user"]["login"] == BOT
    )


def sync_ref_is_owned(old: str, bot_head: str | None, main: str) -> bool:
    """Allow a new ref, a ref on main history or the current bot PR head."""
    return not old or old == bot_head or is_ancestor(old, main)


def sync_pr_state(pr: dict, repo: str, main: str) -> str:
    """Distinguish a usable sync PR from an older PR merged during the run."""
    if not is_sync_pr(pr, repo):
        raise ValueError("The sync PR's owner, base or source changed.")
    if pr["merged"]:
        return "done" if dev_contains(main) else "retry"
    if pr["state"] != "open" or pr["head"]["sha"] != main:
        raise ValueError("The live sync PR no longer targets the selected main snapshot.")
    return "open"


def sync_needs_dispatch(check: dict | None, sha: str) -> bool:
    """Treat an armed merge as independent of actual CI evidence."""
    return check is None or check.get("head_sha") != sha or check.get("conclusion") == "skipped"


def update_sync_pr(repo: str, main: str) -> int:
    """Lease-update the reserved branch and find or open its bot PR."""
    owner = repo.split("/")[0]
    prs = paged(repo, "pulls", state="open", head=f"{owner}:{SYNC_BRANCH}")
    if prs and (len(prs) != 1 or not is_sync_pr(prs[0], repo)):
        raise ValueError(f"A conflicting PR uses {SYNC_BRANCH}.")
    pr = prs[0] if prs else None
    refs = git("ls-remote", "--refs", "origin", SYNC_REF).splitlines()
    old = next((sha for sha, ref in (line.split("\t") for line in refs) if ref == SYNC_REF), "")
    if not sync_ref_is_owned(old, pr["head"]["sha"] if pr else None, main):
        raise ValueError(f"Refusing to overwrite {SYNC_BRANCH} without main history or a matching bot PR.")
    if old != main:
        git("push", f"--force-with-lease={SYNC_REF}:{old}", "origin", f"{main}:{SYNC_REF}")
    if pr is not None:
        return pr["number"]
    return api(
        repo, "pulls", "--method", "POST", "-f", "base=dev", "-f", f"head={SYNC_BRANCH}",
        "-f", "title=Sync main into dev", "-f", "body=Bring main history back into dev.",
    )["number"]


def report_sync_conflict(repo: str, number: int) -> None:
    """Leave a single comment on a conflicting sync PR."""
    marker = "<!-- release-sync-conflict -->"
    comments = paged(repo, f"issues/{number}/comments")
    if not any(comment["user"]["login"] == BOT and marker in comment["body"] for comment in comments):
        github(
            "pr", "comment", str(number), "--repo", repo, "--body",
            f"@{OWNER} sync/main conflicts with dev. Resolve it in a reviewed integration PR.\n\n{marker}",
        )


def sync_dev(repo: str) -> None:
    """Reconcile the pinned main snapshot back into dev."""
    main = git("rev-parse", "HEAD")
    if dev_contains(main):
        return
    git("merge-base", main, "FETCH_HEAD")
    for _ in range(2):
        number = update_sync_pr(repo, main)
        path = f"pulls/{number}"
        for attempt in range(10):
            pr = api(repo, path)
            if pr["merged"] or pr["mergeable"] is not None or attempt == 9:
                break
            time.sleep(3)
        state = sync_pr_state(pr, repo, main)
        if state == "retry":
            continue
        if state == "done":
            return
        if pr["mergeable"] is False:
            report_sync_conflict(repo, number)
            return
        if pr["mergeable"] is None:
            raise ValueError("GitHub has not calculated mergeability.")

        if sync_needs_dispatch(latest_verdict(repo, main, "dev"), main):
            github(
                "workflow", "run", "release-checks.yml", "--repo", repo, "--ref", SYNC_BRANCH,
                "-f", f"pr={number}", "-f", "base=dev",
            )
        pr = api(repo, path)
        state = sync_pr_state(pr, repo, main)
        if state == "retry":
            continue
        if state == "open" and pr["auto_merge"] is None:
            print(github("pr", "merge", str(number), "--repo", repo, "--auto", "--merge", "--match-head-commit", main))
        return
    raise ValueError("Older sync heads merged during reconciliation. Dev still needs the selected main snapshot.")


class ArgumentParser(package.ArgumentParser):
    """Use the repository's shared script help format."""

    summary = SUMMARY


def main() -> int:
    """Run one release CI validation or synchronization action."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("classifier")
    for name in ("verify-ci", "verify-pr", "wait", "merge"):
        command = commands.add_parser(name)
        command.add_argument("--pr", required=True, type=int)
        command.add_argument("--sha", required=True)
        if name in ("verify-ci", "verify-pr"):
            command.add_argument("--base", required=True)
        else:
            command.add_argument("--review", required=True, type=int)
    commands.add_parser("sync-dev")
    args = parser.parse_args()
    try:
        if args.command == "classifier":
            classifier_flags()
            return 0
        repo = os.environ["GITHUB_REPOSITORY"]
        if not REPOSITORY.fullmatch(repo):
            raise ValueError("Invalid repository name.")
        if args.command == "sync-dev":
            sync_dev(repo)
            return 0
        if args.pr < 1 or not COMMIT.fullmatch(args.sha):
            raise ValueError("Invalid PR number or head SHA.")
        if args.command == "verify-pr":
            verify_pr_head(repo, args.pr, args.base, args.sha)
        elif args.command == "verify-ci":
            verify_ci(repo, args.pr, args.base, args.sha, int(os.environ["GITHUB_RUN_ID"]))
        else:
            if args.review < 1:
                raise ValueError("Invalid review ID.")
            action = wait_for_approval if args.command == "wait" else merge_approved
            action(repo, args.pr, args.sha, args.review)
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"Release CI failed. {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
