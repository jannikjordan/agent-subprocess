"""Prepare and publish a verified release through GitHub."""

import json
import os
import re
import subprocess
from pathlib import Path

import release_git
from asset_catalog import asset_names, sha256
from changelog import committed_fragment_body, fragment_blobs
from release_git import VERSION, package_version, version_key
from release_notes import FRAGMENT_MARKER, release_notes

COMMIT = re.compile(r"[0-9a-f]{40}")
REPOSITORY = re.compile(r"[A-Za-z0-9-]+/[A-Za-z0-9_.-]+")
UPSTREAM = "jannikjordan/agent-subprocess"

# The account that creates releases with the workflow token.
RELEASE_AUTHOR = "github-actions[bot]"
RECOVERY = "See 'Recover a failed release' in docs/maintain/release-recovery.md."


def release_metadata(main_sha: str, repository: str) -> dict[str, str] | None:
    """Select an unpublished version from the pinned main checkout."""
    current = package_version(release_git.git("show", f"{main_sha}:src/sdks/python/pyproject.toml"))
    tags = github(
        "api",
        f"repos/{repository}/releases?per_page=100",
        "--paginate",
        "--jq",
        ".[] | select(.draft == false) | .tag_name",
    ).split("\n")
    published = [tag[1:] for tag in tags if tag.startswith("v") and VERSION.fullmatch(tag[1:])]
    if published:
        highest = max(published, key=version_key)
        if current == highest:
            print(f"v{current} is already published.")
            return None
        if version_key(current) < version_key(highest):
            raise ValueError(f"Main version {current} is below published version {highest}.")
    notes = release_notes(release_git.git("show", f"{main_sha}:CHANGELOG.md"), current, repository, main_sha)
    return {"tag": f"v{current}", "commit": main_sha, "notes": notes}


def rehearsal_metadata() -> dict[str, str]:
    """Return metadata for a dry run of the checked-out commit.

    Prefer pending fragments, then the version entry or a legacy Unreleased section.
    """
    version = release_git.revision_version("HEAD")
    commit = release_git.git("rev-parse", "HEAD")
    repository = os.environ.get("GITHUB_REPOSITORY", UPSTREAM)
    if not REPOSITORY.fullmatch(repository):
        raise ValueError("The event repository name is invalid.")
    pending = committed_fragment_body(fragment_blobs(commit))
    if pending:
        notes = release_notes(
            f"## Unreleased\n\n{FRAGMENT_MARKER}\n\n{pending}",
            "Unreleased", repository, commit, link_changelog=False,
        )
        return {"tag": f"v{version}", "commit": commit, "notes": notes}
    changelog = release_git.git("show", "HEAD:CHANGELOG.md")
    try:
        notes = release_notes(changelog, version, repository, commit)
    except ValueError:
        notes = release_notes(changelog, "Unreleased", repository, commit)
    return {"tag": f"v{version}", "commit": commit, "notes": notes}


def current_metadata(dry_run: bool, main_sha: str | None) -> dict[str, str] | None:
    """Validate the release workflow's pinned checkout or rehearse locally."""
    if dry_run:
        return rehearsal_metadata()
    event = os.environ.get("GITHUB_EVENT_NAME")
    if event == "workflow_dispatch" and (
        os.environ.get("GITHUB_WORKFLOW") != "Release"
        or os.environ.get("GITHUB_REF") != "refs/heads/main"
    ):
        raise ValueError("Direct Publish release dispatches are dry runs.")
    if event not in {"push", "pull_request_review", "workflow_dispatch"}:
        raise ValueError("Publication requires a Release workflow event.")
    if not main_sha or not COMMIT.fullmatch(main_sha) or main_sha != release_git.git("rev-parse", "HEAD"):
        raise ValueError("The checkout must match the pinned main commit.")
    repository = os.environ["GITHUB_REPOSITORY"]
    if not REPOSITORY.fullmatch(repository):
        raise ValueError("The event repository name is invalid.")
    return release_metadata(main_sha, repository)


def verified_assets(directory: Path, version: str) -> dict[Path, str]:
    """Check the complete asset set of `version` against SHA256SUMS.

    Returns every file to attach with the digest the release must show for it.
    """
    sums = directory / "SHA256SUMS"
    listed = {}
    for line in sums.read_text(encoding="utf-8").splitlines():
        digest, name = line.split("  ", 1)
        if name in listed:
            raise ValueError(f"SHA256SUMS lists {name!r} twice.")
        listed[name] = digest
    expected = asset_names(version)
    present = {path.name for path in directory.iterdir()} - {"SHA256SUMS"}
    if set(listed) != expected or present != expected:
        wrong = sorted((expected ^ set(listed)) | (expected ^ present))
        raise ValueError(
            f"The assets and SHA256SUMS must be exactly the {version} release set;"
            f" check {', '.join(wrong)}."
        )
    for name, digest in listed.items():
        if sha256(directory / name) != digest:
            raise ValueError(f"{name} does not match SHA256SUMS.")
    verified = {directory / name: listed[name] for name in sorted(listed)}
    return {**verified, sums: sha256(sums)}


def prepare(
    plan: Path, output: Path, *, main_sha: str | None = None, dry_run: bool = False
) -> None:
    """Write the tag and notes for a version that needs publication."""
    metadata = current_metadata(dry_run, main_sha)
    if metadata is not None:
        plan.write_text(json.dumps(metadata), encoding="utf-8", newline="\n")
    with output.open("a", encoding="utf-8", newline="\n") as stream:
        stream.write(f"publish={'true' if metadata is not None else 'false'}\n")
        if metadata is not None:
            stream.write(f"sha={metadata['commit']}\n")


def github(*args: str, stdin: str | None = None) -> str:
    """Use the workflow token already supplied to GitHub CLI."""
    return subprocess.check_output(["gh", *args], input=stdin, encoding="utf-8").strip()


def tag_target(repository: str, tag: str) -> str | None:
    """Resolve the exact remote tag to a commit, including annotated tags."""
    refs = json.loads(github("api", f"repos/{repository}/git/matching-refs/tags/{tag}"))
    for ref in refs:
        if ref["ref"] == f"refs/tags/{tag}":
            obj = ref["object"]
            for _ in range(16):
                kind, sha = obj["type"], obj["sha"]
                if kind == "commit" and COMMIT.fullmatch(sha):
                    return sha
                if kind != "tag" or not COMMIT.fullmatch(sha):
                    break
                obj = json.loads(github("api", f"repos/{repository}/git/tags/{sha}"))[
                    "object"
                ]
            raise ValueError(f"Could not resolve {tag} to a commit.")
    return None


def json_lines(output: str) -> list[dict]:
    """Decode the one-object-per-line output of `gh api --jq`.

    Only a newline ends a record: JSON strings may hold other separators,
    such as U+0085, that `str.splitlines` would split on.
    """
    return [json.loads(line) for line in output.split("\n") if line]


def list_objects(repository: str, path: str, query: str) -> list[dict]:
    """List every page of a repository listing as the objects `query` selects."""
    url = f"repos/{repository}/{path}?per_page=100"
    return json_lines(github("api", url, "--paginate", "--jq", query))


def find_releases(repository: str, tag: str) -> list[dict]:
    """List the published and draft releases that name the tag."""
    query = f'.[] | select(.tag_name == "{tag}")'
    query += " | {id, draft, name, body, author: .author.login}"
    return list_objects(repository, "releases", query)


def write_object(repository: str, method: str, path: str, fields: dict) -> dict:
    """Create or update a repository object from a JSON body."""
    reply = github(
        "api",
        "--method",
        method,
        f"repos/{repository}/{path}",
        "--input",
        "-",
        stdin=json.dumps(fields),
    )
    return json.loads(reply)


def create_tag(repository: str, tag: str, commit: str) -> str | None:
    """Create the tag; return its commit from the answer, as a read right after may lag."""
    ref = f"refs/tags/{tag}"
    made = write_object(repository, "POST", "git/refs", {"ref": ref, "sha": commit})
    if (made["ref"], made["object"]["type"]) != (ref, "commit"):
        return None
    return made["object"]["sha"]


def draft_body(notes: str, commit: str) -> str:
    """The notes plus a marker naming the workflow and commit of a draft."""
    return f"{notes}\n<!-- publish-release draft for commit {commit} -->\n"


def check_draft(release: dict, tag: str, expected_body: str) -> None:
    """Resume only a draft that this workflow created for this commit."""
    body = (release["body"] or "").replace("\r\n", "\n").strip()
    if (
        release["author"] != RELEASE_AUTHOR
        or release["name"] != tag
        or body != expected_body.strip()
    ):
        raise ValueError(
            f"Draft release {release['id']} for {tag} was not created by this"
            f" workflow for this commit. {RECOVERY}"
        )


def remote_assets(repository: str, release_id: int) -> list[dict]:
    """List the assets of one release with their upload state and digest."""
    path = f"releases/{release_id}/assets"
    return list_objects(repository, path, ".[] | {id, name, state, digest}")


def compare_assets(
    remote: list[dict], files: dict[Path, str]
) -> tuple[list[Path], list[dict]]:
    """Return the missing files and the unfinished uploads of a release.

    Fails when a finished remote asset is not byte for byte one of `files`,
    so a release never mixes the files of two builds.
    """
    expected = {path.name: f"sha256:{digest}" for path, digest in files.items()}
    unfinished, finished = [], set()
    for asset in remote:
        name = asset["name"]
        if name not in expected:
            raise ValueError(f"The release has an unexpected asset {name}. {RECOVERY}")
        if asset["state"] != "uploaded":
            unfinished.append(asset)
        elif asset["digest"] != expected[name]:
            raise ValueError(
                f"The release asset {name} differs from this build. {RECOVERY}"
            )
        else:
            finished.add(name)
    return [path for path in files if path.name not in finished], unfinished


def complete_assets(
    repository: str, tag: str, release: dict, files: dict[Path, str]
) -> None:
    """Upload what a release lacks, then verify its complete remote set."""

    def check() -> tuple[list[Path], list[dict]]:
        return compare_assets(remote_assets(repository, release["id"]), files)

    missing, unfinished = check()
    if unfinished and not release["draft"]:
        names = ", ".join(asset["name"] for asset in unfinished)
        raise ValueError(
            f"The published release has unfinished uploads: {names}. {RECOVERY}"
        )
    for asset in unfinished:
        # An interrupted upload leaves an empty asset that blocks its name.
        github(
            "api",
            "--method",
            "DELETE",
            f"repos/{repository}/releases/assets/{asset['id']}",
        )
    if missing:
        github("release", "upload", tag, "--repo", repository, *map(str, missing))
    missing, unfinished = check()
    if missing or unfinished:
        names = ", ".join(path.name for path in missing)
        raise ValueError(f"The release is still incomplete: {names}. {RECOVERY}")


def publish(
    plan: Path, assets: Path, *, main_sha: str | None = None, dry_run: bool = False
) -> None:
    """Publish the tag, notes and assets through a draft that can be resumed.

    The release becomes public only after every remote asset matches the
    verified bundle, and a published asset is never replaced.
    """
    metadata = current_metadata(dry_run, main_sha)
    if metadata is None:
        return
    if metadata != json.loads(plan.read_text(encoding="utf-8")):
        raise ValueError("The prepared release must match the pinned metadata.")
    tag, commit, notes = metadata["tag"], metadata["commit"], metadata["notes"]
    files = verified_assets(assets, tag.removeprefix("v"))
    if dry_run:
        print(f"Would publish {tag} at {commit} with:")
        print("\n".join(f"  {path.name}" for path in files))
        print(f"\n{notes}", end="")
        return

    repository = os.environ["GITHUB_REPOSITORY"]
    target = tag_target(repository, tag)
    if target is not None and target != commit:
        raise ValueError(f"Tag {tag} already points to a different commit.")

    releases = find_releases(repository, tag)
    if len(releases) > 1:
        raise ValueError(f"Several releases exist for {tag}. {RECOVERY}")
    release = releases[0] if releases else None
    if release is not None:
        # The workflow tags before it drafts, so its releases have the tag.
        if target != commit:
            raise ValueError(
                f"A release for {tag} exists without its tag at this commit. {RECOVERY}"
            )
        if release["draft"]:
            check_draft(release, tag, draft_body(notes, commit))

    # An older tag is read again: it may have moved while the releases were listed.
    lookup = tag_target(repository, tag) if target else create_tag(repository, tag, commit)
    if lookup != commit:
        raise ValueError(f"Tag {tag} does not point to the pinned commit.")

    # A tag GitHub does not see yet must never fall back to the default branch.
    pinned = {"tag_name": tag, "target_commitish": commit}
    if release is None:
        fields = {
            **pinned,
            "name": tag,
            "body": draft_body(notes, commit),
            "draft": True,
        }
        release = write_object(repository, "POST", "releases", fields)
    complete_assets(repository, tag, release, files)
    if not release["draft"]:
        print(f"{tag} is already published.")
        return
    published = write_object(
        repository,
        "PATCH",
        f"releases/{release['id']}",
        {**pinned, "body": notes, "draft": False},
    )
    print(published["html_url"])
