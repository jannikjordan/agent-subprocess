"""Opt-in live rows for image input on restricted ephemeral Claude Haiku runs.

Set AGENT_SUBPROCESS_LIVE_IMAGE_INPUT to the absolute path of a signed-in
Claude CLI and AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE to a synthetic
workspace. The core and the SDK need a route receipt for the host. Every
still shows a new random number, so an answer proves which stills Claude saw
and in which order.
"""

import asyncio
import base64
import hashlib
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path

from _live_image_fixture import LAUNCHER, codes, jpeg, png
from agent_subprocess import Client, ImageInput, Prompt, RunRequest

CLAUDE = os.environ.get("AGENT_SUBPROCESS_LIVE_IMAGE_INPUT")
QUESTION = (
    "Every attached image shows one four-digit number. "
    "Reply only with the number of each image, in attachment order, separated by single spaces."
)


@unittest.skipUnless(CLAUDE, "requires a signed-in Claude and a route receipt")
class LiveImageInput(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.record = Path(folder.name, "records.jsonl")
        self.launcher = Path(folder.name, "launcher.py")
        self.launcher.write_text(LAUNCHER)

    def start(self, stills, mode="relay", **options):
        client = Client(executables={
            "claude": (sys.executable, str(self.launcher), mode, str(self.record), CLAUDE),
        })
        return client.start(RunRequest(
            "claude", os.environ["AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE"],
            Prompt.text(QUESTION, images=tuple(map(ImageInput.from_bytes, stills))), model="haiku", **options,
        ))

    async def run_stills(self, stills, mode="relay"):
        started = time.monotonic()
        async with self.start(stills, mode) as session:
            result = await session.wait()
        error = result.error and result.error.code
        print(self.id().rsplit(".", 1)[-1], result.status, error, f"{time.monotonic() - started:.1f}s")
        self.assertIsNone(result.image_cleanup_error)
        return result

    def rows(self):
        return [json.loads(line) for line in self.record.read_text().splitlines()] if self.record.exists() else []

    def assert_no_prompt(self):
        rows = self.rows()
        self.assertFalse([row for row in rows if row["shouldQuery"] or row["type"] == "assistant"])
        self.assertFalse([row for row in rows if row["type"] == "result" and (row["num_turns"] or row["tokens"])])
        self.assert_no_residue(rows)

    def assert_no_residue(self, rows):
        """No file or folder may carry the session ID. Only names are read."""
        sessions = {row["session_id"] for row in rows if row["way"] == "out"} - {None}
        roots = {Path(os.environ.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude")), Path(tempfile.gettempdir())}
        if sys.platform != "win32":
            roots.add(Path("/tmp"))
        self.assertEqual([
            os.path.join(folder, name) for root in roots for folder, folders, files in os.walk(root)
            for name in (*folders, *files) if any(session in name for session in sessions)
        ], [])

    async def assert_read(self, count, build, order=None):
        """Haiku can misread a digit, so an answer gets three tries with new
        numbers. The native records have to be right on every try."""
        for _ in range(3):
            numbers = codes(count)
            stills = build(*numbers)
            result = await self.run_stills(stills)
            self.assertEqual(result.status, "succeeded")
            self.assert_native_turn(stills)
            expected = [numbers[index] for index in order or range(count)]
            if result.text.split() == expected:
                return
            print("misread", expected, result.text)
            self.record.unlink()
        self.fail("Claude never read the attached numbers in order.")

    def assert_native_turn(self, stills):
        rows = self.rows()
        sent = [hashlib.sha256(base64.b64encode(still)).hexdigest() for still in stills]
        turns = [(row["way"], row["type"], row["shouldQuery"], row["replay"], row["images"])
                 for row in rows if row["type"] in ("user", "result")]
        self.assertEqual(turns, [
            ("in", "user", False, False, sent), ("out", "user", None, True, sent), ("out", "result", None, False, []),
            ("in", "user", True, False, []), ("out", "user", None, True, []), ("out", "result", None, False, []),
        ])
        held, final = [row for row in rows if row["type"] == "result"]
        self.assertEqual((held["num_turns"], held["tokens"]), (0, 0))
        self.assertGreater(final["num_turns"], 0)
        self.assert_no_residue(rows)

    async def test_one_png(self):
        await self.assert_read(1, lambda code: [png(code, 800, 400)])

    async def test_one_jpeg(self):
        await self.assert_read(1, lambda code: [jpeg(code)])

    async def test_four_stills_with_a_repeated_one_keep_their_order(self):
        await self.assert_read(3, lambda first, second, third: [
            png(first, 800, 400), jpeg(second), png(first, 800, 400), png(third, 800, 400),
        ], order=(0, 1, 0, 2))

    async def test_portrait_still(self):
        await self.assert_read(1, lambda code: [png(code, 1080, 1920)])

    async def test_replays_longer_than_the_usual_record_limit(self):
        # Stored, not compressed: about 1.5 MiB of base64 in one record.
        await self.assert_read(3, lambda *numbers: [png(code, 1000, 380, level=0) for code in numbers])

    async def test_stills_that_claude_converts_are_refused(self):
        for still in (png(codes(1)[0], 2600, 1200), png(codes(1)[0], 1000, 900, level=0)):
            with self.subTest(size=len(still)):
                result = await self.run_stills([still])
                self.assertEqual(result.error.code, "unsupported_input")
                self.assertIn("unchanged", result.error.message)
                self.assert_no_prompt()

    async def test_a_broken_still_never_reaches_claude(self):
        result = await self.run_stills([png(codes(1)[0], 800, 400)[:-40]])
        self.assertEqual(result.error.code, "invalid_request")
        self.assertEqual(self.rows(), [])

    async def test_cancel_during_the_hold_sends_no_prompt(self):
        async with self.start([png(codes(1)[0], 800, 400)], "hold") as session:
            async with asyncio.timeout(60):
                while not any(row["type"] == "result" for row in self.rows()):
                    await asyncio.sleep(0.05)
            await session.cancel()
            result = await session.wait()
        self.assertEqual((result.status, result.error.code), ("cancelled", "cancelled"))
        self.assertIsNone(result.image_cleanup_error)
        self.assert_no_prompt()

    async def test_images_that_are_never_accepted_end_the_run(self):
        result = await self.run_stills([png(codes(1)[0], 800, 400)], "hold")
        self.assertEqual(result.error.code, "unsupported_input")
        self.assert_no_prompt()
