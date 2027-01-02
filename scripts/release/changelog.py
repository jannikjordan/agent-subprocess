"""Collect and validate pending changelog fragments."""

import stat
import sys
import tempfile
from pathlib import Path

import release_git
from release_git import package_version, version_key
from release_notes import (
    FRAGMENT_FOLDERS, MISSING_UPGRADE_NOTES, changelog_lf, fragment_body,
    has_upgrade_notes, version_changelog, without_added_upgrade_notes,
)


def build_changelog(root: Path, *, dry_run: bool) -> str:
    """Preview pending fragments or consume them into the next version."""
    directory = root / FRAGMENT_FOLDERS[0]
    if directory.is_symlink():
        raise ValueError("docs/changes/ must be a regular directory.")
    paths = sorted(directory.iterdir()) if directory.exists() else []
    fragments = {}
    for path in paths:
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"Invalid changelog fragment: {path.name}.")
        fragments[path.name] = path.read_text(encoding="utf-8")
    body = fragment_body(fragments)
    if not body:
        raise ValueError("No changelog fragments in docs/changes/.")
    if dry_run:
        if not has_upgrade_notes(body):
            print(f"Warning: {MISSING_UPGRADE_NOTES}", file=sys.stderr)
        return f"## Unreleased\n\n{body}\n"

    version = package_version((root / "src/sdks/python/pyproject.toml").read_text(encoding="utf-8"))
    changelog = root / "CHANGELOG.md"
    updated, section = version_changelog(changelog.read_bytes().decode("utf-8"), version, body)
    # Replace the changelog before removing any fragment so every summary survives.
    with tempfile.TemporaryDirectory(dir=root) as scratch:
        staged = Path(scratch) / changelog.name
        staged.write_bytes(updated.encode("utf-8"))
        staged.chmod(stat.S_IMODE(changelog.stat().st_mode))
        staged.replace(changelog)
    for path in paths:
        path.unlink()
    return section


def fragment_blobs(revision: str) -> dict[str, str]:
    """Find regular fragment blobs in the given committed tree."""
    blobs = {}
    # Without the trailing slash, a file or symlink in place of a folder is listed too, and refused below.
    paths = [folder.rstrip("/") for folder in FRAGMENT_FOLDERS]
    for entry in release_git.git("ls-tree", "-r", "-z", revision, "--", *paths).split("\0"):
        if not entry:
            continue
        metadata, path = entry.split("\t", 1)
        mode, _, object_id = metadata.split()
        folder = next((name for name in FRAGMENT_FOLDERS if path.startswith(name)), None)
        if folder is None or mode not in {"100644", "100755"}:
            raise ValueError(f"Invalid changelog fragment: {path}.")
        name = path.removeprefix(folder)
        if name in blobs:
            raise ValueError(f"Changelog fragment {name} exists in both folders.")
        blobs[name] = object_id
    return blobs


def committed_fragment_body(blobs: dict[str, str]) -> str:
    """Render fragments from committed bytes, independent of the checkout."""
    return fragment_body({name: release_git.git_raw("cat-file", "blob", oid) for name, oid in blobs.items()})


def check_changelog(
    base: str, head: str, release_source: str, *, base_branch: str, head_branch: str
) -> None:
    """Protect the changelog and fragments outside releases and verify collection."""
    baseline = release_git.git("merge-base", base, head)
    remaining = fragment_blobs(head)
    previous, current = release_git.revision_version(baseline), release_git.revision_version(head)
    if previous == current:
        removed = fragment_blobs(baseline).keys() - remaining.keys()
        if removed:
            raise ValueError(f"Only a release can remove fragments: {', '.join(sorted(removed))}.")
        previous_log = changelog_lf(release_git.git_raw("show", f"{baseline}:CHANGELOG.md"))
        current_log = changelog_lf(release_git.git_raw("show", f"{head}:CHANGELOG.md"))
        if without_added_upgrade_notes(previous_log, current_log) != previous_log:
            raise ValueError(
                "Keep CHANGELOG.md byte-identical apart from CRLF. Add release notes in docs/changes/."
                " Only a released section without upgrade notes can get them later."
            )
        committed_fragment_body(remaining)
        return
    if base_branch != "main" or not head_branch.startswith("release/") or head_branch == "release/":
        raise ValueError("Only a release/* branch targeting main can collect changelog fragments.")
    if version_key(current) <= version_key(release_git.revision_version(base)):
        raise ValueError("A release must increase the package version.")

    source = release_git.git("merge-base", release_source, head)
    if remaining:
        raise ValueError(f"Release {current} still has changelog fragments in docs/changes/.")
    expected, _ = version_changelog(
        release_git.git_raw("show", f"{source}:CHANGELOG.md"),
        current,
        committed_fragment_body(fragment_blobs(source)),
    )
    if changelog_lf(release_git.git_raw("show", f"{head}:CHANGELOG.md")) != expected:
        raise ValueError(f"Release {current} must collect every source fragment into CHANGELOG.md.")
