"""Check repository Markdown links, including links shipped in the wheel."""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[2]
MAIN = "https://github.com/jannikjordan/agent-subprocess/blob/main/"
LINK = re.compile(
    r'(?:\]\(\s*|^\s*\[[^]]+\]:\s*)(?:<([^>]+)>|([^\s)]+))'
    r'|(?:src|href)=["\']([^"\']+)["\']'
)



# Released sections are never edited, so their links keep the paths of that time.
RELEASED_LINKS = {"examples/python/assistant_sidebar/README.md": "docs/examples/python/assistant_sidebar/README.md"}


def prose(path):
    """Yield lines outside fenced code blocks."""
    fence = None
    for line in path.read_text(encoding="utf-8").splitlines():
        match = re.match(r"^\s*(`{3,}|~{3,})(.*)$", line)
        if match:
            marker, rest = match.groups()
            if fence is None:
                fence = marker
            elif marker[0] == fence[0] and len(marker) >= len(fence) and not rest.strip():
                fence = None
            continue
        if fence is None:
            yield line


def anchors(path):
    """Collect generated heading IDs and explicit HTML anchors."""
    found = set()
    seen = {}
    for line in prose(path):
        match = re.match(r"^\s{0,3}#{1,6}\s+(.+?)\s*#*\s*$", line)
        if match:
            heading = re.sub(r"\[([^]]+)\]\([^)]*\)", r"\1", match[1])
            slug = re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-")
            count = seen.get(slug, 0)
            seen[slug] = count + 1
            found.add(f"{slug}-{count}" if count else slug)
        found.update(re.findall(r'<a\b[^>]*\b(?:id|name)=["\']([^"\']+)["\']', line))
    return found


def broken_links(root, files):
    """Return missing paths and Markdown fragments."""
    failures = []
    for path in files:
        # Release fragments write their links from the repository root (docs/maintain/release.md).
        base = root if path.parent == root / "docs" / "changes" else path.parent
        for line in prose(path):
            for match in LINK.finditer(line):
                link = next(value for value in match.groups() if value is not None)
                if path == root / "CHANGELOG.md":
                    for old, new in RELEASED_LINKS.items():
                        link = new + link[len(old):] if link.startswith(old) else link
                url = urlsplit(link)
                if link.startswith(MAIN):
                    target = root / unquote(urlsplit(link[len(MAIN):]).path)
                elif url.scheme or url.netloc:
                    continue
                elif not url.path:
                    target = path
                elif url.path.startswith("/"):
                    target = root / unquote(url.path[1:])
                else:
                    target = base / unquote(url.path)
                if not target.exists():
                    failures.append(f"{path.relative_to(root).as_posix()}: missing file {link}")
                elif url.fragment and target.suffix == ".md":
                    if unquote(url.fragment) not in anchors(target):
                        failures.append(f"{path.relative_to(root).as_posix()}: missing anchor {link}")
    return failures


class DocsLinksTests(unittest.TestCase):
    def test_repository_links(self):
        names = subprocess.check_output(
            ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "*.md"],
            cwd=ROOT, text=True,
        ).split("\0")
        files = [ROOT / name for name in set(names) if name and (ROOT / name).is_file()]
        self.assertEqual(broken_links(ROOT, sorted(files)), [])

    def test_broken_file_and_anchor(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            page = root / "page.md"
            page.write_text("# A heading\n[valid](#a-heading)\n"
                            "[bad file](missing.md)\n[bad anchor](#missing)\n"
                            "```md\n[ignored](no-file.md)\n```\n", encoding="utf-8")
            self.assertEqual(broken_links(root, [page]), [
                "page.md: missing file missing.md",
                "page.md: missing anchor #missing",
            ])

    def test_fragment_links_start_at_the_repository_root(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "docs" / "changes").mkdir(parents=True)
            (root / "page.md").write_text("# A heading\n", encoding="utf-8")
            fragment = root / "docs" / "changes" / "1.added.md"
            fragment.write_text("[valid](page.md#a-heading) [bad](../page.md)\n", encoding="utf-8")
            self.assertEqual(broken_links(root, [fragment]), ["docs/changes/1.added.md: missing file ../page.md"])


if __name__ == "__main__":
    unittest.main()
