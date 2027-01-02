"""Validate release CI, publish the required commit statuses and check owner approval."""

import json
import os
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402
from github_release import COMMIT, REPOSITORY, github  # noqa: E402

SUMMARY = __doc__
ACTIONS_APP = 15368
BOT = "github-actions[bot]"
OWNER = "jannikjordan"
SYNC_BRANCH = "sync/main"
SYNC_REF = f"refs/heads/{SYNC_BRANCH}"
SYNC_TITLE = "Sync main into dev"
STATUS_ATTEMPTS = 3
STATUS_RETRY_DELAY = 5
MISSING_STATUS = "missing the commit status of its dispatched run"
UNCOUNTED_VERDICT = (
    "from a dispatched run alone, which GitHub does not count (close and reopen the PR for a PR run)"
)
TEST_RUNNERS = ("ubuntu-24.04", "windows-2025", "macos-26")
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
    expected = [f"Core tests ({runner})" for runner in TEST_RUNNERS]
    expected += [
        f"Fixtures ({runner}, Python {python})" for runner in TEST_RUNNERS for python in ("3.11", "3.15")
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


def verify_sync_head(repo: str, sha: str) -> None:
    """Check that the reserved branch still holds the dispatched sync candidate."""
    live = api(repo, f"git/ref/heads/{SYNC_BRANCH}")["object"]["sha"]
    if not sha == os.environ["GITHUB_SHA"] == live:
        raise ValueError(f"Stale verdict. Dispatch tested {os.environ['GITHUB_SHA']}, "
                         f"expected {sha}, {SYNC_BRANCH} is at {live}.")


def verify_ci(repo: str, number: int, base: str, sha: str, run_id: int) -> None:
    """Require the full CI inventory for the live PR or sync candidate."""
    sync = bool(os.environ.get("SYNC_HEAD"))

    def verify_candidate() -> None:
        if sync:
            verify_sync_head(repo, sha)
        else:
            verify_pr_head(repo, number, base, sha)

    verify_candidate()
    for dependency in ("CANDIDATE", "CORE", "FIXTURES", "CLASSIFY"):
        if os.environ.get(dependency) != "success":
            raise ValueError(f"Required dependency {dependency.lower()} did not pass.")
    packaging = classifier_flags()["packaging"] or sync
    artifacts = "success" if base == "main" or packaging else "skipped"
    if os.environ.get("ARTIFACTS") != artifacts:
        raise ValueError(f"Expected Build artifacts to conclude {artifacts}.")
    jobs = paged(repo, f"actions/runs/{run_id}/jobs", "jobs", filter="latest")
    verify_inventory(jobs, required_jobs(base, packaging))
    verify_candidate()


def status_context(base: str) -> str:
    """Name the required check, shared with its commit status."""
    return f"ci-ok ({base})"


def status_target(run: dict) -> str:
    """Link a status to the run attempt that produced its verdict."""
    url = run["html_url"].split("/attempts/")[0]
    return f"{url}/attempts/{run['run_attempt']}"


def post_status(repo: str, sha: str, base: str, state: str, description: str, target: str) -> None:
    """Post a required commit status, retrying a bounded number of times."""
    for attempt in range(1, STATUS_ATTEMPTS + 1):
        try:
            api(
                repo, f"statuses/{sha}", "--method", "POST",
                "-f", f"context={status_context(base)}", "-f", f"state={state}",
                "-f", f"description={description}", "-f", f"target_url={target}",
            )
            return
        except subprocess.CalledProcessError:
            if attempt == STATUS_ATTEMPTS:
                raise
            time.sleep(STATUS_RETRY_DELAY)


def publish_status(repo: str, number: int, base: str, sha: str, state: str) -> None:
    """Post the required status of a bot PR or sync merge from its own dispatched run.

    GitHub does not count the checks of a dispatched run toward a branch.
    """
    ref = os.environ["GITHUB_REF"]
    branch = ref.removeprefix("refs/heads/")
    release = base == "main" and ref.startswith("refs/heads/release/")
    sync = base == "dev" and ref == SYNC_REF and os.environ.get("SYNC_HEAD") == sha and state == "success"
    if not (release or sync) or os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch":
        raise ValueError(f"A run on {ref} cannot post {state} for {status_context(base)}.")
    if sha != os.environ["GITHUB_SHA"]:
        raise ValueError(f"Dispatch tested {os.environ['GITHUB_SHA']}, expected head {sha}.")
    if sync:
        verify_sync_head(repo, sha)
        description = SYNC_TITLE
    else:
        pr = api(repo, f"pulls/{number}")
        # A maintainer's release PR gets its required check from its own PR event.
        if pr["user"]["login"] != BOT:
            print(f"PR #{number} is not a bot release PR. No status is needed.")
            return
        if not (
            matches_head(pr, base, sha) and pr["state"] == "open" and not pr["draft"]
            and same_repo(pr, repo) and pr["head"]["ref"] == branch
        ):
            raise ValueError(f"PR #{number} is not the open bot PR from {branch} into {base} at {sha}.")
        description = f"Release PR #{number}"
    server = os.environ["GITHUB_SERVER_URL"]
    target = status_target({
        "html_url": f"{server}/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}",
        "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
    })
    post_status(repo, sha, base, state, description, target)


def matches_head(pr: dict, base: str, sha: str) -> bool:
    """Match the destination and exact reviewed or tested SHA."""
    return pr["base"]["ref"] == base and pr["head"]["sha"] == sha


def same_repo(pr: dict, repo: str) -> bool:
    """Handle detached heads without treating them as same-repo PRs."""
    return (pr["head"]["repo"] or {}).get("full_name") == repo


def relevant_runs(repo: str, pr: dict) -> list[dict]:
    """Find Release checks runs for the same PR, SHA and main base."""
    number, head = pr["number"], pr["head"]
    title_prefix = "Release checks / PR "
    title = f"{title_prefix}{number} / main"
    bot_release = (pr.get("user") or {}).get("login") == BOT and head["ref"].startswith("release/")
    runs = paged(repo, "actions/workflows/release-checks.yml/runs", "workflow_runs", head_sha=head["sha"])
    matching = []
    for run in runs:
        if (
            run["event"] not in ("pull_request", "workflow_dispatch")
            or (bot_release and run["event"] == "pull_request" and (run.get("actor") or {}).get("login") == BOT)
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
    verdicts = [job for job in jobs if job["name"] == status_context("main")]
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
        or check["check_suite"]["id"] != run["check_suite_id"] or check["name"] != status_context("main")
    ):
        return "invalid"
    return check["conclusion"] or "pending"


def verdict_state(repo: str, runs: list[dict], sha: str) -> tuple[str, dict | None]:
    """Use the newest relevant start, retaining the cancelled-rerun exception.

    Also return the run attempt that supplied the verdict, if one did.
    """
    if any(run["status"] != "completed" for run in runs):
        return "pending", None
    candidates = [(run, None) for run in runs]
    while candidates:
        candidates.sort(
            key=lambda item: (item[0].get("run_started_at") or item[0]["created_at"], item[0]["id"])
        )
        run, verdict = candidates.pop()
        if verdict is None:
            verdict = attempt_verdict(repo, run, sha)
        if verdict is not None:
            return verdict, run
        if run["conclusion"] != "cancelled":
            return "missing", None
        # Only a rerun with evidence from a prior attempt can fall back.
        while run["run_attempt"] > 1:
            run = api(repo, attempt_path({**run, "run_attempt": run["run_attempt"] - 1}))
            verdict = attempt_verdict(repo, run, sha)
            if verdict is not None:
                candidates.append((run, verdict))
                break
            if run["conclusion"] != "cancelled":
                return "missing", None
        else:
            return "cancelled", None
    return "pending", None


def required_status_state(repo: str, sha: str, run: dict) -> str:
    """Check that GitHub's commit status does not contradict a green verdict."""
    statuses = paged(repo, f"commits/{sha}/statuses")
    # The API lists the newest status first.
    latest = next((item for item in statuses if item["context"] == status_context("main")), None)
    if run["event"] == "workflow_dispatch":
        published = latest is not None and (
            latest["state"] == "success" and latest["target_url"] == status_target(run)
            and (latest.get("creator") or {}).get("login") == BOT
        )
        return "success" if published else MISSING_STATUS
    if latest is None or latest["state"] == "success":
        return "success"
    return f"blocked by a {latest['state']} commit status (run Open release PR again for fresh checks)"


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

    return head_verdict(repo, pr, sha)[0]


def head_verdict(repo: str, pr: dict, sha: str) -> tuple[str, dict | None]:
    """Read the main verdict GitHub accepts for a PR head, with the run that supplied it."""
    runs = relevant_runs(repo, pr)
    state, run = verdict_state(repo, runs, sha)
    if state != "success":
        return state, None
    if (pr.get("user") or {}).get("login") == BOT:
        state = required_status_state(repo, sha, run)
    elif not any(item["event"] == "pull_request" for item in runs):
        # Only bot release PRs get a status: a retargeted Dependabot PR has nothing GitHub counts.
        state = UNCOUNTED_VERDICT
    if relevant_runs(repo, pr) != runs:
        return "pending", None
    return state, run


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
        if state not in ("pending", MISSING_STATUS):
            raise ValueError(f"ci-ok (main) is {state} for the approved head.")
        time.sleep(30)
    raise ValueError(f"Timed out waiting for ci-ok (main) on the approved head. Last state: {state}.")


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
            check["context"] == status_context("main") and check["integration_id"] == ACTIONS_APP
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


class ArgumentParser(package.ArgumentParser):
    """Use the repository's shared script help format."""

    summary = SUMMARY


def main() -> int:
    """Run one release CI validation action."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("classifier")
    for name in ("verify-ci", "publish-status", "wait", "merge"):
        command = commands.add_parser(name)
        # A sync checks run has no PR and passes an empty value.
        command.add_argument("--pr", required=True, type=lambda value: int(value or 0))
        command.add_argument("--sha", required=True)
        if name in ("verify-ci", "publish-status"):
            command.add_argument("--base", required=True)
            if name == "publish-status":
                command.add_argument("--state", required=True, choices=("pending", "success", "failure"))
        else:
            command.add_argument("--review", required=True, type=int)
    args = parser.parse_args()
    try:
        if args.command == "classifier":
            classifier_flags()
            return 0
        repo = os.environ["GITHUB_REPOSITORY"]
        if not REPOSITORY.fullmatch(repo):
            raise ValueError("Invalid repository name.")
        sync = args.command in ("verify-ci", "publish-status") and bool(os.environ.get("SYNC_HEAD"))
        if (args.pr < 1 and not sync) or not COMMIT.fullmatch(args.sha):
            raise ValueError("Invalid PR number or head SHA.")
        if args.command == "verify-ci":
            verify_ci(repo, args.pr, args.base, args.sha, int(os.environ["GITHUB_RUN_ID"]))
        elif args.command == "publish-status":
            publish_status(repo, args.pr, args.base, args.sha, args.state)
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
