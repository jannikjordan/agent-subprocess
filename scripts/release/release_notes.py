"""Parse changelog fragments and render release notes."""

import re

from release_git import VERSION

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
