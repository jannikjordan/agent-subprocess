"""Build the changelog and publish a release from the pinned main snapshot."""

import argparse
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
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
UPSTREAM = "jannikjordan/agent-subprocess"
UPGRADE_NOTES = "Upgrade notes"
# Fragment group and heading, in release order.
NOTE_GROUPS = {
    "upgrade": UPGRADE_NOTES, "added": "Added", "fixed": "Fixed", "changed": "Changed",
    "security": "Security", "maintenance": "Maintenance",
}
MISSING_UPGRADE_NOTES = (
    "No upgrade notes. Add docs/changes/<slug>.upgrade.md with one instruction for each change a "
    "consuming project must make, or with 'No changes needed in consuming projects.'"
)
FRAGMENT_NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*\.([a-z]+)\.md")
# Where a revision keeps the changelog fragments: today's folder, then the one before the move.
FRAGMENT_FOLDERS = ("docs/changes/", "changes/")
# Written into released sections, so it keeps its first wording.
FRAGMENT_MARKER = "<!-- Generated from changes/ -->"
CHANGELOG_SECTION = re.compile(r"^## +([^\r\n]+)(?:\r?\n|$)", re.MULTILINE)
NOTE_SECTIONS = re.compile(r"^### +([^\n]+)\n", re.MULTILINE)
ATX_HEADING = re.compile(r"#{1,6}(?:[ \t]|$)")
BULLET = re.compile(r" {0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]+|$)")
FENCE = re.compile(r" {0,3}(`{3,}|~{3,})(.*)")
LINK_TARGET = r'<[^<>\n]+>|(?:[^()\s<>]|\([^()\s]*\))+'
LINK_TITLE = r'''"[^"]*"|'[^']*'|\([^()]*\)'''
LABEL_TEXT = r"(?:\\.|[^\[\]\\\n]|\[(?:\\.|[^\[\]\\\n])*\])+"
REFERENCE = re.compile(
    rf"^ {{0,3}}\[({LABEL_TEXT})\]:[ \t]*(?:\n[ \t]*)?"
    rf"({LINK_TARGET})(?:[ \t]+({LINK_TITLE}))?[ \t]*$",
    re.MULTILINE,
)
NOTE_LIMIT = 140
NOTE_ABBREVIATION = re.compile(r"(?:\b(?:e\.g|i\.e|etc|vs)|\.\.)\.$", re.IGNORECASE)
# Skip punctuation inside inline Markdown when looking for sentence endings.
NOTE_TOKENS = re.compile(
    r"(?<!`)(?P<ticks>`+)(?!`).+?(?<!`)(?P=ticks)(?!`)"
    rf"|(?P<label>\[{LABEL_TEXT}\])(?:\([ \t]*(?P<target>{LINK_TARGET})"
    rf"(?:[ \t]+(?P<title>{LINK_TITLE}))?[ \t]*\)|\[(?P<ref>[^\]]*)\])?"
    r"|(?P<end>[.!?](?=\s|$))"
)
# The account that creates releases with the workflow token.
RELEASE_AUTHOR = "github-actions[bot]"
RECOVERY = "See 'Recover a failed release' in docs/maintain/release-recovery.md."


def git(*args: str) -> str:
    """Run Git against the workflow checkout."""
    return git_raw(*args).strip()


def git_raw(*args: str) -> str:
    """Read Git output without stripping file contents."""
    return subprocess.check_output(["git", *args]).decode("utf-8")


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


def markdown_without_fences(markdown: str) -> str:
    """Mask fenced blocks while preserving original offsets and newlines."""
    lines = []
    fence = ""
    for line in markdown.splitlines(keepends=True):
        match = FENCE.fullmatch(line.rstrip("\r\n"))
        if fence or match:
            lines.append(re.sub(r"[^\r\n]", " ", line))
        else:
            lines.append(line)
        if fence:
            if match and match[1].startswith(fence) and not match[2].strip():
                fence = ""
        elif match:
            fence = match[1]
    return "".join(lines)


def note_bullets(body: str) -> list[str]:
    """Read top-level changelog bullets and their paragraph continuations."""
    bullets: list[str] = []
    active = False
    for line in body.splitlines():
        marker = BULLET.match(line)
        if marker and not line.startswith(("  ", "\t")):
            bullets.append(line[marker.end():].strip())
            active = bool(bullets[-1])
        elif (
            not line.strip() or BULLET.match(line.lstrip())
            or ATX_HEADING.match(line.lstrip()) or line.lstrip().startswith(">")
        ):
            active = False
        elif active:
            bullets[-1] += " " + line.strip()
    return [bullet for bullet in bullets if bullet]


def note_summary(
    bullet: str, tree_url: str, references: dict[str, tuple[str, str]], *, shorten: bool
) -> str:
    """Resolve links and shorten entries from older changelogs."""
    summary = " ".join(line.strip() for line in bullet.splitlines())
    if shorten:
        for token in NOTE_TOKENS.finditer(summary):
            if token.group("end"):
                summary = summary[:token.end()]
                break

    def resolve_link(token: re.Match[str]) -> str:
        label = token.group("label")
        if label is None:
            return token[0]
        target, title = token.group("target"), token.group("title")
        if target is None:
            key = " ".join((token.group("ref") or label[1:-1]).casefold().split())
            if key not in references:
                return token[0]
            target, title = references[key]
        wrapped = target.startswith("<")
        path = target[1:-1] if wrapped else target
        if not re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*:|/", path):
            path = f"CHANGELOG.md{path}" if path.startswith("#") else path
            path = f"{tree_url}/{path}"
        destination = f"<{path}>" if wrapped else path
        return f"{label}({destination}{' ' + title if title else ''})"

    return NOTE_TOKENS.sub(resolve_link, summary)


def grouped_bullets(groups: dict[str, list[str]]) -> str:
    """Render populated groups in release order."""
    return "\n\n".join(
        f"### {group}\n\n" + "\n".join(f"- {summary}" for summary in groups[group])
        for group in NOTE_GROUPS.values()
        if groups.get(group)
    )


def visible_note_token(token: re.Match[str]) -> str:
    """Count link labels and inline code without their Markdown delimiters."""
    if token.group("ticks"):
        return token[0][len(token["ticks"]):-len(token["ticks"])]
    if token.group("label") and token.group("target"):
        return token["label"][1:-1].replace("`", "")
    return token[0]


def fragment_body(fragments: dict[str, str]) -> str:
    """Validate fragment names and contents, then render the pending changes."""
    groups: dict[str, list[str]] = {group: [] for group in NOTE_GROUPS.values()}
    for filename, text in sorted(fragments.items()):
        name = FRAGMENT_NAME.fullmatch(filename)
        if not name:
            raise ValueError(f"Invalid changelog fragment: {filename}.")
        group = NOTE_GROUPS.get(name[1])
        if group is None:
            raise ValueError(f"Unknown changelog group in {filename}.")
        lines = text.splitlines()
        if len(lines) != 1 or not lines[0].strip():
            raise ValueError(f"{filename} must contain one nonempty line.")
        line = lines[0].strip()
        if BULLET.match(line):
            raise ValueError(f"{filename} must start with text, without a list marker.")
        visible_line = re.sub(r"\*\*([^*]+)\*\*", r"\1", line)
        length = len(NOTE_TOKENS.sub(visible_note_token, visible_line))
        if length > NOTE_LIMIT:
            raise ValueError(f"{filename} has {length} visible characters; limit is {NOTE_LIMIT}.")
        ends = [
            token for token in NOTE_TOKENS.finditer(line)
            if token.group("end") and not NOTE_ABBREVIATION.search(line[:token.end()])
        ]
        if len(ends) >= 2:
            tail = NOTE_TOKENS.sub(
                lambda token: "" if token.group("target") else token[0], line[ends[1].end():]
            )
            # Links and issue references may follow the second sentence.
            if re.sub(r"#\d+", "", tail).strip(" ,.()"):
                raise ValueError(f"{filename} must contain at most two sentences.")
        groups[group].append(line)
    return grouped_bullets(groups)


def has_upgrade_notes(body: str) -> bool:
    """Whether rendered fragments open with the upgrade notes."""
    return body.startswith(f"### {UPGRADE_NOTES}\n")


def changelog_lf(changelog: str) -> str:
    """Canonicalize CRLF without changing any other whitespace."""
    return changelog.replace("\r\n", "\n")


def version_changelog(previous: str, version: str, body: str) -> tuple[str, str]:
    """Insert a generated version section before the release history."""
    if not body:
        raise ValueError("No changelog fragments in docs/changes/.")
    previous = changelog_lf(previous)
    sections = list(CHANGELOG_SECTION.finditer(markdown_without_fences(previous)))
    if any(heading[1].strip() == version for heading in sections):
        raise ValueError(f"CHANGELOG.md already has a section for {version}.")
    if any(heading[1].strip() == "Unreleased" for heading in sections):
        raise ValueError("Move the Unreleased section to fragments before cutting a release.")
    if not has_upgrade_notes(body):
        raise ValueError(MISSING_UPGRADE_NOTES)
    start = sections[0].start() if sections else len(previous)
    section = f"## {version}\n\n{FRAGMENT_MARKER}\n\n{body}\n"
    return f"{previous[:start].rstrip()}\n\n{section}\n{previous[start:]}", section


def released_groups(changelog: str) -> dict[str, list[tuple[str, int, int]]]:
    """Locate the note groups of every version section as heading, start and end."""
    masked = markdown_without_fences(changelog)
    sections = list(CHANGELOG_SECTION.finditer(masked))
    ends = [section.start() for section in sections[1:]] + [len(masked)]
    versions = {}
    for section, end in zip(sections, ends, strict=True):
        if not VERSION.fullmatch(section[1].strip()):
            continue
        groups = list(NOTE_SECTIONS.finditer(masked, section.end(), end))
        starts = [group.start() for group in groups] + [end]
        versions[section[1].strip()] = [
            (group[1].strip(), start, stop)
            for group, start, stop in zip(groups, starts, starts[1:], strict=False)
        ]
    return versions


def without_added_upgrade_notes(previous: str, current: str) -> str:
    """Drop upgrade notes that `current` adds as the first group of a released section.

    Only a list in the generated form counts, in a section that had no upgrade notes.
    """
    before = released_groups(previous)
    # Later sections first, so the earlier offsets stay valid.
    for version, groups in reversed(released_groups(current).items()):
        known = before.get(version)
        if known is None or not groups or any(group[0] == UPGRADE_NOTES for group in known):
            continue
        _, start, end = groups[0]
        text = current[start:end]
        if text == grouped_bullets({UPGRADE_NOTES: note_bullets(text)}) + "\n\n":
            current = current[:start] + current[end:]
    return current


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


def release_notes(
    changelog: str, version: str, repository: str, commit: str, *, link_changelog: bool = True
) -> str:
    """Generate notes from the matching changelog section at the pinned commit."""
    changelog = markdown_without_fences(changelog_lf(changelog))
    references: dict[str, tuple[str, str]] = {}
    for label, target, title in REFERENCE.findall(changelog):
        references.setdefault(" ".join(label.casefold().split()), (target, title))
    sections = CHANGELOG_SECTION.split(REFERENCE.sub("", changelog))
    entries = [
        notes.strip()
        for heading, notes in zip(sections[1::2], sections[2::2], strict=True)
        if heading.strip() == version
    ]
    if len(entries) != 1 or not entries[0]:
        raise ValueError(
            f"CHANGELOG.md needs exactly one nonempty '## {version}' entry."
        )
    tree_url = f"https://github.com/{repository}/blob/{commit}"
    groups: dict[str, list[str]] = {group: [] for group in NOTE_GROUPS.values()}
    shorten = not entries[0].startswith(FRAGMENT_MARKER + "\n")
    preamble, *sections = NOTE_SECTIONS.split(entries[0])
    headings = ["Changed", *sections[::2]]
    bodies = [preamble, *sections[1::2]]
    for heading, body in zip(headings, bodies, strict=True):
        heading = heading.strip()
        group = heading if heading in groups else "Changed"
        if heading == "Documentation":
            group = "Maintenance"
        if heading == "Verification":
            continue
        groups[group].extend(
            note_summary(bullet, tree_url, references, shorten=shorten)
            for bullet in note_bullets(body)
        )
    body = grouped_bullets(groups)
    if not body:
        raise ValueError(f"CHANGELOG.md entry '## {version}' needs a change bullet.")
    if not link_changelog:
        return body + "\n"
    anchor = version.lower().replace(".", "")
    return f"{body}\n\n[Full changelog]({tree_url}/CHANGELOG.md#{anchor})\n"


def version_key(version: str) -> tuple[int, ...]:
    """Compare stable versions by their numeric components."""
    return tuple(map(int, version.split(".")))


def fragment_blobs(revision: str) -> dict[str, str]:
    """Find regular fragment blobs in the given committed tree."""
    blobs = {}
    # Without the trailing slash, a file or symlink in place of a folder is listed too, and refused below.
    paths = [folder.rstrip("/") for folder in FRAGMENT_FOLDERS]
    for entry in git("ls-tree", "-r", "-z", revision, "--", *paths).split("\0"):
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
    return fragment_body({name: git_raw("cat-file", "blob", oid) for name, oid in blobs.items()})


def check_changelog(
    base: str, head: str, release_source: str, *, base_branch: str, head_branch: str
) -> None:
    """Protect the changelog and fragments outside releases and verify collection."""
    baseline = git("merge-base", base, head)
    remaining = fragment_blobs(head)
    previous, current = revision_version(baseline), revision_version(head)
    if previous == current:
        removed = fragment_blobs(baseline).keys() - remaining.keys()
        if removed:
            raise ValueError(f"Only a release can remove fragments: {', '.join(sorted(removed))}.")
        previous_log = changelog_lf(git_raw("show", f"{baseline}:CHANGELOG.md"))
        current_log = changelog_lf(git_raw("show", f"{head}:CHANGELOG.md"))
        if without_added_upgrade_notes(previous_log, current_log) != previous_log:
            raise ValueError(
                "Keep CHANGELOG.md byte-identical apart from CRLF. Add release notes in docs/changes/."
                " Only a released section without upgrade notes can get them later."
            )
        committed_fragment_body(remaining)
        return
    if base_branch != "main" or not head_branch.startswith("release/") or head_branch == "release/":
        raise ValueError("Only a release/* branch targeting main can collect changelog fragments.")
    if version_key(current) <= version_key(revision_version(base)):
        raise ValueError("A release must increase the package version.")

    source = git("merge-base", release_source, head)
    if remaining:
        raise ValueError(f"Release {current} still has changelog fragments in docs/changes/.")
    expected, _ = version_changelog(
        git_raw("show", f"{source}:CHANGELOG.md"),
        current,
        committed_fragment_body(fragment_blobs(source)),
    )
    if changelog_lf(git_raw("show", f"{head}:CHANGELOG.md")) != expected:
        raise ValueError(f"Release {current} must collect every source fragment into CHANGELOG.md.")


def release_metadata(main_sha: str, repository: str) -> dict[str, str] | None:
    """Select an unpublished version from the pinned main checkout."""
    current = package_version(git("show", f"{main_sha}:src/sdks/python/pyproject.toml"))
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
    notes = release_notes(git("show", f"{main_sha}:CHANGELOG.md"), current, repository, main_sha)
    return {"tag": f"v{current}", "commit": main_sha, "notes": notes}


def rehearsal_metadata() -> dict[str, str]:
    """Return metadata for a dry run of the checked-out commit.

    Prefer pending fragments, then the version entry or a legacy Unreleased section.
    """
    version = revision_version("HEAD")
    commit = git("rev-parse", "HEAD")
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
    changelog = git("show", "HEAD:CHANGELOG.md")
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
    if not main_sha or not COMMIT.fullmatch(main_sha) or main_sha != git("rev-parse", "HEAD"):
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


class ArgumentParser(package.ArgumentParser):
    """The shared help format with this script's summary."""

    summary = SUMMARY


def main() -> int:
    """Prepare or publish the source release and return a CLI exit code."""
    parser = ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    changelog_parser = commands.add_parser("changelog", help="collect changelog fragments")
    changelog_parser.add_argument("--dry-run", action="store_true")
    check_parser = commands.add_parser("check-changelog", help="validate a PR's fragment changes")
    check_parser.add_argument("--base", required=True)
    check_parser.add_argument("--head", required=True)
    check_parser.add_argument("--release-source", required=True)
    check_parser.add_argument("--base-branch", required=True)
    check_parser.add_argument("--head-branch", required=True)
    prepare_parser = commands.add_parser("prepare", help="select the version and notes")
    prepare_parser.add_argument("--plan", type=Path, required=True)
    prepare_parser.add_argument("--output", type=Path, required=True)
    prepare_parser.add_argument("--main-sha")
    prepare_parser.add_argument("--dry-run", action="store_true")
    publish_parser = commands.add_parser(
        "publish", help="publish a previously prepared release"
    )
    publish_parser.add_argument("--plan", type=Path, required=True)
    publish_parser.add_argument("--assets", type=Path, required=True)
    publish_parser.add_argument("--main-sha")
    publish_parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    try:
        if args.command == "changelog":
            print(build_changelog(Path.cwd(), dry_run=args.dry_run), end="")
        elif args.command == "check-changelog":
            check_changelog(
                args.base, args.head, args.release_source,
                base_branch=args.base_branch, head_branch=args.head_branch,
            )
        elif args.command == "prepare":
            prepare(args.plan, args.output, main_sha=args.main_sha, dry_run=args.dry_run)
        else:
            publish(args.plan, args.assets, main_sha=args.main_sha, dry_run=args.dry_run)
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
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace", newline="\n")
    sys.exit(main())
