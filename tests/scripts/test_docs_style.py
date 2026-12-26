"""Limit prose density on reader-facing documentation pages."""

import re
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FOLDERS = ("guides", "reference", "protocol", "architecture", "maintain")
WORD_LIMIT = 45
SENTENCE_LIMIT = 3
CELL_LIMIT = 25


def blocks(text):
    """Yield paragraphs, individual list items and table cells outside code."""
    text = re.sub(r"```.*?```", "\n\n", text, flags=re.S)
    text = re.sub(r"<[^>]+>", "", text)
    text = re.sub(r"^#{1,6} .*$", "\n", text, flags=re.M)
    # Isolate table rows even when they touch prose without a blank line.
    text = re.sub(r"(?m)^([ \t]*\|.*)$", r"\n\1\n", text)
    for part in re.split(r"\n\s*\n", text):
        if part.lstrip().startswith("|"):
            for cell in part.strip().strip("|").split("|"):
                yield "cell", cell
        else:
            for item in re.split(r"\n(?=\s*(?:[-*]|\d+\.)\s)", part):
                yield "text", item


def dense_blocks(path):
    """Describe each block exceeding the writing guide limits."""
    failures = []
    for kind, raw in blocks(path.read_text(encoding="utf-8")):
        plain = re.sub(r"\[([^]]*)\]\([^)]*\)", r"\1", raw)
        text = " ".join(plain.split())
        words = len(text.split())
        sentences = len(re.findall(r"[.!?](?=\s+[A-Z`]|$)", text))
        if kind == "cell":
            dense = words > CELL_LIMIT
        else:
            dense = words > WORD_LIMIT or sentences > SENTENCE_LIMIT
        if dense:
            failures.append(f"{path}: {words} words, {sentences} sentences: {text[:100]}")
    return failures


class DocsStyleTests(unittest.TestCase):
    def test_repository_density(self):
        pages = [
            ROOT / "README.md",
            ROOT / "VISION.md",
            ROOT / "docs/README.md",
            ROOT / "src/sdks/python/README.md",
        ]
        pages.extend((ROOT / "docs/examples/python").glob("*/README.md"))
        for folder in FOLDERS:
            pages.extend((ROOT / "docs" / folder).rglob("*.md"))
        self.assertEqual([failure for page in sorted(pages) for failure in dense_blocks(page)], [])

    def test_dense_paragraph(self):
        with tempfile.TemporaryDirectory() as directory:
            page = Path(directory) / "dense.md"
            page.write_text("# Example\n" + "word " * 46 + "\n", encoding="utf-8")
            self.assertEqual(len(failures := dense_blocks(page)), 1)
            self.assertIn(f"{page}: 46 words", failures[0])
            self.assertIn("word word", failures[0])
            page.write_text("Intro\n| " + "word " * 26 + "|\n", encoding="utf-8")
            self.assertEqual(len(failures := dense_blocks(page)), 1)
            self.assertIn(f"{page}: 26 words", failures[0])


if __name__ == "__main__":
    unittest.main()
