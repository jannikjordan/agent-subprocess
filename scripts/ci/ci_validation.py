"""Validate release CI, publish bot PR statuses, check owner approval and sync main to dev."""

import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import package  # noqa: E402
from release import COMMIT, REPOSITORY, git, github  # noqa: E402

SUMMARY = __doc__
ACTIONS_APP = 15368
BOT = "github-actions[bot]"
OWNER = "jannikjordan"
SYNC_BRANCH = "sync/main"
SYNC_REF = f"refs/heads/{SYNC_BRANCH}"
STAGING_BASE = "ci/bot-pr-base"
SYNC_RUN_WAIT = 95 * 60
SYNC_RECEIPT_WAIT = 120
SYNC_POLL = 30
STATUS_ATTEMPTS = 3
STATUS_RETRY_DELAY = 5
PUSH_RETRY_DELAY = 5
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


def verify_ci(repo: str, number: int, base: str, sha: str, run_id: int) -> None:
    """Require the full CI inventory for the live PR candidate."""
    verify_pr_head(repo, number, base, sha)
    for dependency in ("CANDIDATE", "CORE", "FIXTURES", "CLASSIFY"):
        if os.environ.get(dependency) != "success":
            raise ValueError(f"Required dependency {dependency.lower()} did not pass.")
    packaging = classifier_flags()["packaging"] or bool(os.environ.get("SYNC_HEAD"))
    artifacts = "success" if base == "main" or packaging else "skipped"
    if os.environ.get("ARTIFACTS") != artifacts:
        raise ValueError(f"Expected Build artifacts to conclude {artifacts}.")
    jobs = paged(repo, f"actions/runs/{run_id}/jobs", "jobs", filter="latest")
    verify_inventory(jobs, required_jobs(base, packaging))
    verify_pr_head(repo, number, base, sha)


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
    """Post the required status of a bot PR from its own dispatched run.

    GitHub does not count the checks of a dispatched run toward a PR.
    """
    ref = os.environ["GITHUB_REF"]
    branch = ref.removeprefix("refs/heads/")
    release = base == "main" and ref.startswith("refs/heads/release/")
    sync = base == "dev" and ref == SYNC_REF and os.environ.get("SYNC_HEAD") == sha and state == "success"
    if not (release or sync) or os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch":
        raise ValueError(f"A run on {ref} cannot post {state} for {status_context(base)}.")
    if sha != os.environ["GITHUB_SHA"]:
        raise ValueError(f"Dispatch tested {os.environ['GITHUB_SHA']}, expected PR head {sha}.")
    pr = api(repo, f"pulls/{number}")
    # A maintainer's release PR gets its required check from its own PR event.
    if release and pr["user"]["login"] != BOT:
        print(f"PR #{number} is not a bot release PR. No status is needed.")
        return
    if not (
        matches_head(pr, base, sha) and pr["state"] == "open" and not pr["draft"]
        and same_repo(pr, repo) and pr["head"]["ref"] == branch and pr["user"]["login"] == BOT
    ):
        raise ValueError(f"PR #{number} is not the open bot PR from {branch} into {base} at {sha}.")
    server = os.environ["GITHUB_SERVER_URL"]
    target = status_target({
        "html_url": f"{server}/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}",
        "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
    })
    post_status(repo, sha, base, state, f"{'Release' if release else 'Sync'} PR #{number}", target)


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


def is_sync_pr(pr: dict, repo: str, *, base: str | None = "dev") -> bool:
    """Recognize the bot's own sync PR, optionally requiring its destination."""
    return (
        same_repo(pr, repo) and pr["head"]["ref"] == SYNC_BRANCH
        and pr["user"]["login"] == BOT and (base is None or pr["base"]["ref"] == base)
    )


def sync_commit(main: str, number: int) -> str:
    """Create the reproducible same-tree child for this main snapshot and PR."""
    stamp = git("show", "-s", "--format=%cI", main)
    identity = os.environ.copy()
    for role in ("AUTHOR", "COMMITTER"):
        identity.update({
            f"GIT_{role}_NAME": BOT,
            f"GIT_{role}_EMAIL": f"{BOT}@users.noreply.github.com",
            f"GIT_{role}_DATE": stamp,
        })
    return subprocess.check_output(
        ["git", "-c", "commit.gpgsign=false", "commit-tree", f"{main}^{{tree}}", "-p", main,
         "-m", f"Sync main into dev (#{number})"],
        env=identity, encoding="utf-8",
    ).strip()


def sync_ref_is_owned(repo: str, old: str, main: str, pr: dict | None) -> bool:
    """Accept main ancestry or a generated child tied to its bot PR."""
    if not old:
        return True
    git("fetch", "--no-write-fetch-head", "origin", old)
    if is_ancestor(old, main):
        return True
    parent_line, _, subject = git("show", "-s", "--format=%P%n%s", old).partition("\n")
    parents = parent_line.split()
    generated = re.fullmatch(r"Sync main into dev \(#([1-9][0-9]*)\)", subject)
    if len(parents) != 1 or generated is None or not is_ancestor(parents[0], main):
        return False
    number = int(generated[1])
    if sync_commit(parents[0], number) != old:
        return False
    if pr is not None:
        return pr["number"] == number and pr["head"]["sha"] == old
    historical = api(repo, f"pulls/{number}")
    # A closed PR can vouch for the reserved ref even if it was retargeted.
    # The ref can have advanced to a new child while the older head merged.
    return (is_sync_pr(historical, repo, base=None) and historical["state"] == "closed"
            and (historical["head"]["sha"] == old or historical["merged"]))


def sync_pr_state(pr: dict, repo: str, main: str, head: str) -> str:
    """Distinguish a usable sync PR from an older PR merged during the run."""
    if not is_sync_pr(pr, repo):
        raise ValueError(f"The sync PR's owner, base or source changed. Expected dev, found {pr['base']['ref']}.")
    if pr["merged"]:
        return "done" if dev_contains(main) else "retry"
    # A later fast-forward of dev closes the PR it made unnecessary.
    if pr["state"] != "open" and dev_contains(main):
        return "done"
    if pr["state"] != "open" or pr["head"]["sha"] != head:
        raise ValueError("The live sync PR no longer targets the selected sync commit.")
    if pr.get("draft"):
        raise ValueError("The live sync PR is still a draft.")
    return "open"


def sync_dispatch_state(repo: str, number: int, head: str, after: int = 0) -> tuple[int, str]:
    """Prefer a verified success or an active run for the exact candidate."""
    runs = paged(repo, "actions/workflows/release-checks.yml/runs", "workflow_runs",
                 event="workflow_dispatch", branch=SYNC_BRANCH, head_sha=head)
    matching = [run for run in runs if (
        run["head_sha"] == head and run["head_branch"] == SYNC_BRANCH
        and (run.get("head_repository") or {}).get("full_name") == repo
        and run["display_title"] == f"Release checks / PR {number} / dev / sync"
    )]
    matching.sort(key=lambda run: run["id"], reverse=True)
    successful = [run for run in matching if run["status"] == "completed" and run["conclusion"] == "success"]
    if successful:
        statuses = paged(repo, f"commits/{head}/statuses")
        receipts = [item for item in statuses if item["context"] == status_context("dev")]
        verified = [
            item for item in receipts if item["state"] == "success" and item["description"] == f"Sync PR #{number}"
            and (item.get("creator") or {}).get("login") == BOT
        ]
        if receipts and verified and receipts[0] == verified[0]:
            targets = {status["target_url"] for status in verified}
            for run in successful:
                if status_target(run) in targets:
                    return run["id"], "published"

    active = next((run for run in matching if run["status"] != "completed"), None)
    if active is not None:
        # A retry can still be active even if a newer dispatch was cancelled.
        return active["id"], "pending"
    latest = next((run for run in matching if run["id"] > after), None)
    if latest is None:
        return after, "missing"
    return latest["id"], "missing-status" if latest["conclusion"] == "success" else "failed"


def update_sync_pr(repo: str, main: str) -> tuple[int, str, str]:
    """Lease-update the reserved branch and find or open its bot PR."""
    owner = repo.split("/")[0]
    prs = paged(repo, "pulls", state="open", head=f"{owner}:{SYNC_BRANCH}")
    pr = prs[0] if prs else None
    if pr is not None and (len(prs) != 1 or not (
        is_sync_pr(pr, repo) or (pr.get("draft") and is_sync_pr(pr, repo, base=STAGING_BASE))
    )):
        raise ValueError(f"A conflicting PR uses {SYNC_BRANCH}.")
    refs = git("ls-remote", "--refs", "origin", SYNC_REF).splitlines()
    old = next((sha for sha, ref in (line.split("\t") for line in refs) if ref == SYNC_REF), "")
    if pr is not None and pr["head"]["sha"] != old:
        live = api(repo, f"pulls/{pr['number']}")
        if is_sync_pr(live, repo) and live["merged"]:
            return pr["number"], sync_commit(main, pr["number"]), pr["head"]["sha"]
        raise ValueError("The sync branch changed while finding its PR.")
    if not sync_ref_is_owned(repo, old, main, pr):
        raise ValueError(f"Refusing to overwrite {SYNC_BRANCH} without main history or a matching bot PR.")
    head = sync_commit(main, pr["number"]) if pr is not None else ""
    if (pr is None or old != head) and not git("ls-remote", "--refs", "origin", f"refs/heads/{STAGING_BASE}"):
        raise ValueError(f"Create the required staging branch {STAGING_BASE} before preparing a sync PR.")
    if pr is None:
        # Start at a known commit until GitHub assigns the PR number. A retry
        # between creation and the child push can still recognize this ref.
        if old != main:
            git("push", f"--force-with-lease={SYNC_REF}:{old}", "origin", f"{main}:{SYNC_REF}")
        old = main
        pr = api(
            repo, "pulls", "--method", "POST", "-f", f"base={STAGING_BASE}", "-F", "draft=true",
            "-f", f"head={SYNC_BRANCH}",
            "-f", "title=Sync main into dev", "-f", "body=Bring main history back into dev.",
        )
        if not (is_sync_pr(pr, repo, base=STAGING_BASE) and pr.get("draft")
                and matches_head(pr, STAGING_BASE, main)):
            raise ValueError("The new sync PR does not match the selected main snapshot.")
    number = pr["number"]
    head = head or sync_commit(main, number)
    path = f"pulls/{number}"
    try:
        if old != head:
            if pr["base"]["ref"] == "dev":
                # GitHub must see the synchronize event on the staging base.
                if not pr.get("draft"):
                    github("pr", "ready", str(number), "--repo", repo, "--undo")
                pr = api(repo, path)
                if not (is_sync_pr(pr, repo) and matches_head(pr, "dev", old) and pr.get("draft")
                        and pr["state"] == "open"):
                    raise ValueError("The sync PR changed while converting it to draft.")
                if pr["auto_merge"] is not None:
                    github("pr", "merge", str(number), "--repo", repo, "--disable-auto")
                pr = api(repo, path, "--method", "PATCH", "-f", f"base={STAGING_BASE}")
                if not (is_sync_pr(pr, repo, base=STAGING_BASE) and matches_head(pr, STAGING_BASE, old)
                        and pr.get("draft") and pr["state"] == "open"):
                    raise ValueError("The sync PR changed while staging it.")
            git("push", f"--force-with-lease={SYNC_REF}:{old}", "origin", f"{head}:{SYNC_REF}")
        if pr["base"]["ref"] == STAGING_BASE:
            pr = api(repo, path, "--method", "PATCH", "-f", "base=dev")
            if not (is_sync_pr(pr, repo) and pr.get("draft") and pr["state"] == "open"):
                raise ValueError("The sync PR changed while targeting dev.")
        if pr.get("draft"):
            github("pr", "ready", str(number), "--repo", repo)
    except subprocess.CalledProcessError:
        live = api(repo, path)
        if not (is_sync_pr(live, repo) and live["merged"]):
            raise
    return number, head, old


def report_sync_conflict(repo: str, number: int) -> None:
    """Leave a single comment on a conflicting sync PR."""
    marker = "<!-- release-sync-conflict -->"
    comments = paged(repo, f"issues/{number}/comments")
    if not any(comment["user"]["login"] == BOT and marker in comment["body"] for comment in comments):
        github(
            "pr", "comment", str(number), "--repo", repo, "--body",
            f"@{OWNER} sync/main conflicts with dev. Resolve it in a reviewed integration PR.\n\n{marker}",
        )


def sync_mergeability(repo: str, number: int, main: str, head: str, previous: str) -> tuple[dict, str]:
    """Wait for GitHub to publish the prepared head, readiness and mergeability."""
    for attempt in range(10):
        pr = api(repo, f"pulls/{number}")
        previous_visible = (pr["head"]["sha"] == previous != head and pr["state"] == "open"
                            and not pr["merged"] and is_sync_pr(pr, repo))
        draft_visible = (pr.get("draft") and pr["state"] == "open" and not pr["merged"]
                         and pr["head"]["sha"] == head and is_sync_pr(pr, repo))
        if not previous_visible and not draft_visible:
            state = sync_pr_state(pr, repo, main, head)
            if state != "open" or pr["mergeable"] is not None:
                return pr, state
        if attempt != 9:
            time.sleep(3)
    if previous_visible:
        raise ValueError("GitHub still reports the previous sync PR head.")
    if draft_visible:
        raise ValueError("GitHub still reports the sync PR as a draft.")
    raise ValueError("GitHub has not calculated mergeability for the sync commit.")


def merge_sync_pr(repo: str, number: int, main: str, head: str, pr: dict) -> str:
    """Merge the tested head now and verify the destination again."""
    path = f"pulls/{number}"
    if pr["auto_merge"] is not None:
        github("pr", "merge", str(number), "--repo", repo, "--disable-auto")
    pr = api(repo, path)
    state = sync_pr_state(pr, repo, main, head)
    if state != "open":
        return state
    if pr["auto_merge"] is not None:
        raise ValueError("A sync auto-merge request is still armed.")
    # The merge endpoint pins the head but has no destination precondition.
    # Check the PR again even if GitHub rejects the request.
    try:
        result = api(repo, f"{path}/merge", "--method", "PUT", "-f", f"sha={head}", "-f", "merge_method=merge")
    except subprocess.CalledProcessError:
        state = sync_pr_state(api(repo, path), repo, main, head)
        if state == "open":
            raise
        return state
    state = sync_pr_state(api(repo, path), repo, main, head)
    if result["merged"] is not True or state == "open":
        raise ValueError(f"GitHub did not confirm the merge of sync PR #{number}.")
    return state


def wait_for_sync_status(repo: str, number: int, main: str, head: str) -> str:
    """Watch an exact dispatch and automatically replace it once if it fails."""
    path = f"pulls/{number}"
    run_id, verdict = sync_dispatch_state(repo, number, head)
    for attempt in range(2):
        after = 0
        deadline = time.monotonic() + SYNC_RUN_WAIT
        if attempt or verdict == "missing":
            state = sync_pr_state(api(repo, path), repo, main, head)
            if state != "open":
                return state
            after = run_id
            print(f"Dispatching sync checks for PR #{number} at {head} (attempt {attempt + 1}/2).", flush=True)
            github(
                "workflow", "run", "release-checks.yml", "--repo", repo, "--ref", SYNC_BRANCH,
                "-f", f"pr={number}", "-f", "base=dev", "-f", f"sync_head={head}",
            )
        receipt_deadline = None
        while True:
            observed, verdict = sync_dispatch_state(repo, number, head, after)
            run_id = max(run_id, observed)
            pr = api(repo, path)
            state = sync_pr_state(pr, repo, main, head)
            if state != "open":
                return state
            if pr["mergeable"] is False:
                report_sync_conflict(repo, number)
                return "conflict"
            if verdict == "published":
                return merge_sync_pr(repo, number, main, head, pr)
            now = time.monotonic()
            if verdict == "missing-status":
                receipt_deadline = receipt_deadline or (now + SYNC_RECEIPT_WAIT)
            else:
                receipt_deadline = None
            if verdict == "failed" or (receipt_deadline is not None and now >= receipt_deadline):
                break
            if now >= deadline:
                raise ValueError(f"Sync checks for PR #{number} at {head} are overdue ({verdict}). "
                                 "Any active run can finish. Scheduled recovery will resume observation.")
            time.sleep(SYNC_POLL)
    raise ValueError(f"Sync PR #{number} at {head} did not publish ci-ok (dev) after two attempts ({verdict}).")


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
    if git("rev-parse", f"{main}^{{tree}}") != git("rev-parse", f"{released}^{{tree}}"):
        raise ValueError("Main's tree differs from the released head's tree.")
    merged = [
        pr for pr in paged(repo, f"commits/{released}/pulls")
        if pr["merged_at"] and pr["merge_commit_sha"] == main and matches_head(pr, "main", released)
        and same_repo(pr, repo) and pr["head"]["ref"].startswith("release/")
    ]
    if len(merged) != 1:
        raise ValueError(f"No single release PR merged {released} as {main}.")
    number = merged[0]["number"]
    state, run = head_verdict(repo, merged[0], released)
    if state != "success":
        raise ValueError(f"{status_context('main')} of release PR #{number} is {state}.")
    return number, status_target(run)


def fast_forward_dev(repo: str, main: str) -> bool:
    """Move dev to a main commit the release already tested, without a sync PR.

    Expects dev's tip in FETCH_HEAD. Return False when a sync PR is needed.
    """
    try:
        if not is_ancestor("FETCH_HEAD", main):
            raise ValueError("Dev has commits that main lacks.")
        number, target = release_evidence(repo, main)
        post_status(repo, main, "dev", "success", f"Release PR #{number}", target)
        # A plain push: GitHub rejects it if dev moved meanwhile.
        push = ("push", "origin", f"{main}:refs/heads/dev")
        try:
            git(*push)
        except subprocess.CalledProcessError:
            # The new status may not be visible to branch protection yet.
            time.sleep(PUSH_RETRY_DELAY)
            git(*push)
    except (ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Syncing dev through a pull request. {error}", flush=True)
        return False
    print(f"Fast-forwarded dev to {main} on the verdict of release PR #{number}.", flush=True)
    return True


def retract_dev_status(repo: str, main: str) -> None:
    """Turn a ci-ok (dev) success red on a main commit dev did not take.

    It would otherwise vouch for that commit after dev has diverged.
    """
    latest = next((item for item in paged(repo, f"commits/{main}/statuses")
                   if item["context"] == status_context("dev")), None)
    if latest and latest["state"] == "success" and (latest.get("creator") or {}).get("login") == BOT:
        post_status(repo, main, "dev", "failure", "Dev was not fast-forwarded to this commit",
                    latest["target_url"])


def close_obsolete_sync_prs(repo: str) -> None:
    """Close an open sync PR whose main snapshot dev already contains. Never fails."""
    try:
        head = f"{repo.split('/')[0]}:{SYNC_BRANCH}"
        for pr in paged(repo, "pulls", state="open", head=head):
            if not is_sync_pr(pr, repo, base=None):
                continue
            # A generated sync head is the child of its main snapshot.
            sha = pr["head"]["sha"]
            parents = api(repo, f"git/commits/{sha}")["parents"]
            if dev_contains(parents[0]["sha"] if len(parents) == 1 else sha):
                github("pr", "close", str(pr["number"]), "--repo", repo,
                       "--comment", "Dev already contains this main commit. This sync is not needed.")
    except (ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Could not close an obsolete sync PR. {error}", flush=True)


def sync_dev(repo: str) -> tuple[str, int, str] | None:
    """Sync dev under the shared lock: fast-forward it, or hand off the exact commits of a sync PR."""
    main = git("rev-parse", "HEAD")
    if dev_contains(main):
        close_obsolete_sync_prs(repo)
        return
    git("merge-base", main, "FETCH_HEAD")
    # A push can succeed although its response was lost.
    if fast_forward_dev(repo, main) or dev_contains(main):
        close_obsolete_sync_prs(repo)
        return
    # Also covers a run that stopped between the status and the push.
    retract_dev_status(repo, main)
    for _ in range(2):
        number, head, previous = update_sync_pr(repo, main)
        pr, state = sync_mergeability(repo, number, main, head, previous)
        if state == "retry":
            continue
        if state == "done":
            return
        if pr["mergeable"] is False:
            report_sync_conflict(repo, number)
            return
        return main, number, head
    raise ValueError("Older sync heads merged during reconciliation. Dev still needs the selected main snapshot.")


class ArgumentParser(package.ArgumentParser):
    """Use the repository's shared script help format."""

    summary = SUMMARY


def main() -> int:
    """Run one release CI validation or synchronization action."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("classifier")
    for name in ("verify-ci", "publish-status", "wait", "merge"):
        command = commands.add_parser(name)
        command.add_argument("--pr", required=True, type=int)
        command.add_argument("--sha", required=True)
        if name in ("verify-ci", "publish-status"):
            command.add_argument("--base", required=True)
            if name == "publish-status":
                command.add_argument("--state", required=True, choices=("pending", "success", "failure"))
        else:
            command.add_argument("--review", required=True, type=int)
    prepare = commands.add_parser("sync-dev")
    prepare.add_argument("--output", type=Path, required=True)
    observe = commands.add_parser("finish-sync")
    observe.add_argument("--pr", type=int, required=True)
    observe.add_argument("--sha", required=True)
    observe.add_argument("--main-sha", required=True)
    args = parser.parse_args()
    try:
        if args.command == "classifier":
            classifier_flags()
            return 0
        repo = os.environ["GITHUB_REPOSITORY"]
        if not REPOSITORY.fullmatch(repo):
            raise ValueError("Invalid repository name.")
        if args.command == "sync-dev":
            candidate = sync_dev(repo)
            if candidate is not None:
                main_sha, number, head = candidate
                with args.output.open("a", encoding="utf-8") as output:
                    output.write(f"main_sha={main_sha}\npr={number}\nhead_sha={head}\n")
            return 0
        if args.pr < 1 or not COMMIT.fullmatch(args.sha):
            raise ValueError("Invalid PR number or head SHA.")
        if args.command == "finish-sync":
            if not COMMIT.fullmatch(args.main_sha) or not is_ancestor(args.main_sha, "HEAD"):
                raise ValueError("The selected sync snapshot is outside checked-out main history.")
            if sync_commit(args.main_sha, args.pr) != args.sha:
                raise ValueError("The sync PR head is not the generated child of the selected main snapshot.")
            if wait_for_sync_status(repo, args.pr, args.main_sha, args.sha) == "retry":
                raise ValueError(f"An older head merged for sync PR #{args.pr}. Scheduled recovery will prepare a new PR.")
        elif args.command == "verify-ci":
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
