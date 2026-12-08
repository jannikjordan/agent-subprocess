"""Prepare and publish the release for an approved main push."""

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

# Asset names are defined once, where the assets are built.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package  # noqa: E402
from package import asset_names, sha256  # noqa: E402

SUMMARY = __doc__
VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")
COMMIT = re.compile(r"[0-9a-f]{40}")
REPOSITORY = re.compile(r"[A-Za-z0-9-]+/[A-Za-z0-9_.-]+")
# The account that creates releases with the workflow token.
RELEASE_AUTHOR = "github-actions[bot]"
RECOVERY = "See 'Recover a failed release' in docs/versioning.md."


def git(*args: str) -> str:
    """Run Git against the workflow checkout."""
    return subprocess.check_output(["git", *args], encoding="utf-8").strip()


def main_push() -> tuple[str, str]:
    """Validate the event and checkout before reading release metadata."""
    if os.environ.get("GITHUB_EVENT_NAME") != "push":
        raise ValueError("Release automation requires a GitHub push event.")
    event = json.loads(
        Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8")
    )
    if (
        not isinstance(event, dict)
        or event.get("ref") != "refs/heads/main"
        or os.environ.get("GITHUB_REF") != "refs/heads/main"
        or any(
            event.get(flag) is not False for flag in ("created", "deleted", "forced")
        )
    ):
        raise ValueError("Release automation requires an ordinary update to main.")

    before, after = event.get("before"), event.get("after")
    if any(
        not isinstance(sha, str) or not COMMIT.fullmatch(sha) or sha == "0" * 40
        for sha in (before, after)
    ):
        raise ValueError("The push must specify two commit SHAs.")
    if after != os.environ.get("GITHUB_SHA") or after != git("rev-parse", "HEAD"):
        raise ValueError("The checkout must match the pushed commit.")
    git("merge-base", "--is-ancestor", before, after)
    return before, after


def revision_version(revision: str) -> str:
    """Read the package version as `revision` lays it out.

    The metadata moved to the Python SDK in 0.4.0. Only a revision without that
    file falls back to the root file, so a malformed new file never does.
    """
    for path in package.METADATA_PATHS:
        if git("ls-tree", "--full-tree", "--name-only", revision, "--", path):
            return package_version(git("show", f"{revision}:{path}"))
    raise ValueError(f"{revision} has no package metadata.")


def package_version(metadata: str) -> str:
    """Read a stable three-part version from TOML package metadata."""
    version = tomllib.loads(metadata)["project"]["version"]
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise ValueError("The package version must be a stable X.Y.Z version.")
    return version


def release_notes(changelog: str, version: str) -> str:
    """Select one nonempty changelog entry matching the package version."""
    sections = re.split(r"^## +([^\n]+)(?:\n|$)", changelog, flags=re.MULTILINE)
    entries = [
        notes.strip()
        for heading, notes in zip(sections[1::2], sections[2::2], strict=True)
        if heading.strip() == version
    ]
    if len(entries) != 1 or not entries[0]:
        raise ValueError(
            f"CHANGELOG.md needs exactly one nonempty '## {version}' entry."
        )
    return entries[0] + "\n"


def release_metadata() -> dict[str, str] | None:
    """Return release metadata only when the pushed version advances."""
    before, after = main_push()
    previous = revision_version(before)
    current = revision_version(after)
    if current == previous:
        return None
    if tuple(map(int, current.split("."))) < tuple(map(int, previous.split("."))):
        raise ValueError("The package version must advance on main.")
    notes = release_notes(git("show", f"{after}:CHANGELOG.md"), current)
    return {"tag": f"v{current}", "commit": after, "notes": notes}


def rehearsal_metadata() -> dict[str, str]:
    """Return metadata for a dry run of the checked-out commit.

    Uses the version's changelog entry, or `Unreleased` before one exists.
    """
    version = revision_version("HEAD")
    changelog = git("show", "HEAD:CHANGELOG.md")
    try:
        notes = release_notes(changelog, version)
    except ValueError:
        notes = release_notes(changelog, "Unreleased")
    return {"tag": f"v{version}", "commit": git("rev-parse", "HEAD"), "notes": notes}


def current_metadata(dry_run: bool) -> dict[str, str] | None:
    """Select release metadata for this run: a main push or a manual dry run."""
    if os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch":
        if not dry_run:
            raise ValueError("Manual runs are dry runs; a version bump on main publishes.")
        return rehearsal_metadata()
    return release_metadata()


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


def prepare(plan: Path, output: Path, *, dry_run: bool = False) -> None:
    """Write the tag and notes for a version bump, without GitHub credentials."""
    metadata = current_metadata(dry_run)
    if metadata is not None:
        plan.write_text(json.dumps(metadata), encoding="utf-8")
    with output.open("a", encoding="utf-8") as stream:
        stream.write(f"publish={'true' if metadata is not None else 'false'}\n")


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


def find_releases(repository: str, tag: str) -> list[dict]:
    """List the published and draft releases that name the tag."""
    output = github(
        "api",
        f"repos/{repository}/releases?per_page=100",
        "--paginate",
        "--jq",
        f'.[] | select(.tag_name == "{tag}")'
        " | {id, draft, name, body, author: .author.login}",
    )
    return json_lines(output)


def write_release(repository: str, method: str, path: str, fields: dict) -> dict:
    """Create or update a release from a JSON body."""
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
    output = github(
        "api",
        f"repos/{repository}/releases/{release_id}/assets?per_page=100",
        "--paginate",
        "--jq",
        ".[] | {id, name, state, digest}",
    )
    return json_lines(output)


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


def publish(plan: Path, assets: Path, *, dry_run: bool = False) -> None:
    """Publish the tag, notes and assets through a draft that can be resumed.

    The release becomes public only after every remote asset matches the
    verified bundle, and a published asset is never replaced.
    """
    metadata = current_metadata(dry_run)
    if metadata is None or metadata != json.loads(plan.read_text(encoding="utf-8")):
        raise ValueError("The prepared release must match the pushed metadata.")
    tag, commit, notes = metadata["tag"], metadata["commit"], metadata["notes"]
    files = verified_assets(assets, tag.removeprefix("v"))
    if dry_run:
        print(f"Would publish {tag} at {commit} with:")
        print("\n".join(f"  {path.name}" for path in files))
        return

    repository = os.environ["GITHUB_REPOSITORY"]
    if not REPOSITORY.fullmatch(repository):
        raise ValueError("The event repository name is invalid.")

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

    if target is None:
        github(
            "api",
            "--method",
            "POST",
            f"repos/{repository}/git/refs",
            "-f",
            f"ref=refs/tags/{tag}",
            "-f",
            f"sha={commit}",
        )
    if tag_target(repository, tag) != commit:
        raise ValueError(f"Tag {tag} does not point to the pushed commit.")

    if release is None:
        fields = {
            "tag_name": tag,
            "name": tag,
            "body": draft_body(notes, commit),
            "draft": True,
        }
        release = write_release(repository, "POST", "releases", fields)
    complete_assets(repository, tag, release, files)
    if not release["draft"]:
        print(f"{tag} is already published.")
        return
    published = write_release(
        repository,
        "PATCH",
        f"releases/{release['id']}",
        {"tag_name": tag, "body": notes, "draft": False},
    )
    print(published["html_url"])


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main() -> int:
    """Prepare or publish the source release and return a CLI exit code."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    prepare_parser = commands.add_parser("prepare", help="select the version and notes")
    prepare_parser.add_argument("--plan", type=Path, required=True)
    prepare_parser.add_argument("--output", type=Path, required=True)
    prepare_parser.add_argument("--dry-run", action="store_true")
    publish_parser = commands.add_parser(
        "publish", help="publish a previously prepared release"
    )
    publish_parser.add_argument("--plan", type=Path, required=True)
    publish_parser.add_argument("--assets", type=Path, required=True)
    publish_parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    try:
        if args.command == "prepare":
            prepare(args.plan, args.output, dry_run=args.dry_run)
        else:
            publish(args.plan, args.assets, dry_run=args.dry_run)
    except (OSError, KeyError, TypeError, ValueError) as error:
        print(f"Release failed. {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(
            f"Release failed. {error.cmd[0]} exited with status {error.returncode}.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
