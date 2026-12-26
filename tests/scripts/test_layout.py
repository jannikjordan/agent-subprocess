"""The repository root holds only the folders and files of the decided layout."""

import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROOT_ENTRIES = {
    ".github", "docs", "scripts", "src", "tests",
    ".gitattributes", ".gitignore", "AGENTS.md", "CHANGELOG.md", "CLAUDE.md", "LICENSE", "README.md", "VISION.md",
}


class LayoutTest(unittest.TestCase):
    def test_no_tracked_file_sits_at_an_old_place(self):
        tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT, encoding="utf-8")
        entries = {name.split("/")[0] for name in tracked.split("\0") if name}
        self.assertEqual(sorted(entries - ROOT_ENTRIES), [], "move these into the folders of docs/architecture/design.md")


if __name__ == "__main__":
    unittest.main()
