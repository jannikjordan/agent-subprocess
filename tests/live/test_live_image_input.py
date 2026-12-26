"""Opt-in live rows for image input on restricted ephemeral runs.

Set AGENT_SUBPROCESS_LIVE_IMAGE_INPUT to the absolute path of a signed-in
Claude CLI, AGENT_SUBPROCESS_LIVE_IMAGE_INPUT_CODEX to that of a signed-in
Codex CLI, or both, and AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE to a synthetic
workspace. The core and the SDK need a route receipt for the host. Every
still shows a new random code, so an answer proves which stills the model
saw and in which order. Claude rows use Haiku, except that
AGENT_SUBPROCESS_LIVE_IMAGE_MODELS can name the models of the PNG and JPEG
rows. Codex runs gpt-6-luna at low effort.

Two Codex rows change the user's config.toml and restore it. They need
AGENT_SUBPROCESS_LIVE_CODEX_CONFIG=1, which is for lab hosts only. The managed
hook row needs AGENT_SUBPROCESS_LIVE_MANAGED_HOOK, the path of the file that a
prompt-submit hook in the system requirements.toml writes.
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
import uuid
from pathlib import Path

from _live_image_fixture import LAUNCHER, CodexConfig, codes, color_names, digits, find_traces, jpeg, payload_needles, png, squares
from agent_subprocess import Client, ImageInput, Prompt, RunRequest

CLAUDE = os.environ.get("AGENT_SUBPROCESS_LIVE_IMAGE_INPUT")
CODEX = os.environ.get("AGENT_SUBPROCESS_LIVE_IMAGE_INPUT_CODEX")
# Comma list of selectors. `default` passes no model, `haiku-id` Haiku's full ID.
CLAUDE_MODELS = os.environ.get("AGENT_SUBPROCESS_LIVE_IMAGE_MODELS") or "haiku"
CODEX_CONFIG = os.environ.get("AGENT_SUBPROCESS_LIVE_CODEX_CONFIG") == "1"
MANAGED_HOOK = os.environ.get("AGENT_SUBPROCESS_LIVE_MANAGED_HOOK")
LONG_QUESTION = (
    "Write every whole number from 1 to 1500 in English words, one per line, in order. "
    "Do not skip, group or abbreviate any of them, and write nothing else."
)


class ImageRows:
    """The rows that both providers share."""

    provider: str
    cli: str | None
    options: dict
    home: Path
    # How a still shows its code, the question about it and the words of a right answer.
    draw: staticmethod
    question: str
    words: staticmethod
    # Three stills of this size fill the byte limit when they are stored uncompressed.
    large: tuple[int, int]
    # Pixels per cell of a JPEG, in blocks of eight.
    jpeg_scale = 2
    # Part of the message when the images are not accepted in time.
    expired = ""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.record = self.folder / "records.jsonl"
        self.launcher = self.folder / "launcher.py"
        self.launcher.write_text(LAUNCHER)

    def png(self, code, width=800, height=400, **options):
        return png(self.draw(code), width, height, **options)

    def jpeg(self, code):
        return jpeg(self.draw(code), self.jpeg_scale)

    def start(self, stills, mode="relay", question=None, **options):
        client = Client(executables={
            self.provider: (sys.executable, str(self.launcher), mode, str(self.record), self.cli),
        })
        return client.start(RunRequest(
            self.provider, os.environ["AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE"],
            Prompt.text(question or self.question, images=tuple(map(ImageInput.from_bytes, stills))), **{**self.options, **options},
        ))

    async def run_stills(self, stills, mode="relay", **options):
        print("sent", *(hashlib.sha256(still).hexdigest() for still in stills))
        started = time.monotonic()
        async with self.start(stills, mode, **options) as session:
            result = await session.wait()
        error = result.error and result.error.code
        print(self.id().rsplit(".", 1)[-1], result.status, error, result.actual_model,
              f"{time.monotonic() - started:.1f}s")
        self.assertIsNone(result.image_cleanup_error)
        return result

    def rows(self):
        return [json.loads(line) for line in self.record.read_text().splitlines()] if self.record.exists() else []

    def accepted(self, row):
        """Whether the record is the one that the launcher keeps back in a hold."""
        raise NotImplementedError

    def assert_no_prompt(self):
        raise NotImplementedError

    def assert_native_turn(self, stills):
        raise NotImplementedError

    def roots(self):
        """The provider's folder and the temporary folders."""
        roots = {self.home, Path(tempfile.gettempdir())}
        if sys.platform != "win32":
            roots.add(Path("/tmp"))
        return roots

    def assert_no_residue(self, rows):
        """No file or folder may carry the session ID. Only names are read."""
        sessions = {row.get("session_id") for row in rows if row["way"] == "out"} - {None}
        self.assertEqual([
            os.path.join(folder, name) for root in self.roots() for folder, folders, files in os.walk(root)
            for name in (*folders, *files) if any(session in name for session in sessions)
        ], [])

    async def assert_read(self, count, build, order=None, mode="relay", **options):
        """The model can misread a still, so an answer gets three tries with new
        codes. The native records have to be right on every try."""
        for _ in range(3):
            shown = codes(count)
            stills = build(*shown)
            result = await self.run_stills(stills, mode, **options)
            self.assertEqual(result.status, "succeeded")
            self.assertTrue(result.actual_model)
            self.assert_native_turn(stills)
            expected = [word for index in order or range(count) for word in self.words(shown[index])]
            if result.text.split() == expected:
                return
            print("misread", expected, result.text)
            self.record.unlink()
        self.fail("The model never read the attached stills in order.")

    async def assert_four_read(self):
        await self.assert_read(3, lambda first, second, third: [
            self.png(first), self.jpeg(second), self.png(first), self.png(third),
        ], order=(0, 1, 0, 2))

    async def test_one_png(self):
        await self.assert_read(1, lambda code: [self.png(code)])

    async def test_one_jpeg(self):
        await self.assert_read(1, lambda code: [self.jpeg(code)])

    async def test_four_stills_with_a_repeated_one_keep_their_order(self):
        await self.assert_four_read()

    async def test_portrait_still(self):
        await self.assert_read(1, lambda code: [self.png(code, 1080, 1920)])

    async def test_replays_longer_than_the_usual_record_limit(self):
        # Stored, not compressed: about 1.5 MiB of base64 in one record.
        await self.assert_read(3, lambda *shown: [self.png(code, *self.large, level=0) for code in shown])

    async def test_a_broken_still_never_reaches_the_cli(self):
        result = await self.run_stills([self.png(codes(1)[0])[:-40]])
        self.assertEqual(result.error.code, "invalid_request")
        self.assertEqual(self.rows(), [])

    async def test_cancel_during_the_hold_sends_no_prompt(self):
        async with self.start([self.png(codes(1)[0])], "hold") as session:
            async with asyncio.timeout(60):
                while not any(map(self.accepted, self.rows())):
                    await asyncio.sleep(0.05)
            await session.cancel()
            result = await session.wait()
        self.assertEqual((result.status, result.error.code), ("cancelled", "cancelled"))
        self.assertIsNone(result.image_cleanup_error)
        self.assert_no_prompt()

    async def test_images_that_are_never_accepted_end_the_run(self):
        result = await self.run_stills([self.png(codes(1)[0])], "hold")
        self.assertEqual(result.error.code, "unsupported_input")
        self.assertIn(self.expired, result.error.message)
        self.assertTrue(any(map(self.accepted, self.rows())))
        self.assert_no_prompt()


@unittest.skipUnless(CLAUDE, "requires a signed-in Claude and a route receipt")
class ClaudeImageInput(ImageRows, unittest.IsolatedAsyncioTestCase):
    provider, cli, options = "claude", CLAUDE, {"model": "haiku"}
    draw, words, large = staticmethod(digits), staticmethod(str.split), (1000, 380)
    question = (
        "Every attached image shows one four-digit number. "
        "Reply only with the number of each image, in attachment order, separated by single spaces."
    )
    home = Path(os.environ.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude"))

    def accepted(self, row):
        return row["type"] == "result"

    def assert_no_prompt(self):
        rows = self.rows()
        self.assertFalse([row for row in rows if row["shouldQuery"] or row["type"] == "assistant"])
        self.assertFalse([row for row in rows if row["type"] == "result" and (row["num_turns"] or row["tokens"])])
        self.assert_no_residue(rows)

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

    async def haiku_id(self):
        client = Client(executables={"claude": (self.cli,), "codex": (str(self.folder / "missing-codex"),)})
        _, info = await client.list_providers(operation="run", include_models=True)
        self.assertIsNotNone(info.models, info.model_catalog_error)
        haiku = next(model for model in info.models if model.model == "haiku")
        self.assertNotEqual(haiku.id, "haiku", "The CLI must resolve Haiku's full ID.")
        return haiku.id

    async def assert_models_read(self, build):
        selectors = [selector.strip() for selector in CLAUDE_MODELS.split(",")]
        self.assertTrue(all(selectors), f"AGENT_SUBPROCESS_LIVE_IMAGE_MODELS has an empty selector: {CLAUDE_MODELS!r}")
        models = {"default": None}
        if "haiku-id" in selectors:
            models["haiku-id"] = await self.haiku_id()
        for selector in selectors:
            model = models.get(selector, selector)
            with self.subTest(model=model):
                print("requested model", model)
                self.record.unlink(missing_ok=True)
                await self.assert_read(1, build, model=model)

    async def test_one_png(self):
        await self.assert_models_read(lambda code: [self.png(code)])

    async def test_one_jpeg(self):
        await self.assert_models_read(lambda code: [self.jpeg(code)])

    async def test_stills_that_claude_converts_are_refused(self):
        for still in (self.png(codes(1)[0], 2600, 1200), self.png(codes(1)[0], 1000, 900, level=0)):
            with self.subTest(size=len(still)):
                result = await self.run_stills([still])
                self.assertEqual(result.error.code, "unsupported_input")
                self.assertIn("unchanged", result.error.message)
                self.assert_no_prompt()


@unittest.skipUnless(CODEX, "requires a signed-in Codex and a route receipt")
class CodexImageInput(ImageRows, unittest.IsolatedAsyncioTestCase):
    provider, cli, options = "codex", CODEX, {"model": "gpt-6-luna", "effort": "low"}
    draw, words, large = staticmethod(squares), staticmethod(color_names), (360, 360)
    # 1024x512. gpt-6-luna misread the same picture at 512x256, as a PNG too.
    jpeg_scale = 4
    question = (
        "Every attached image shows four colored squares in a row. Reply only with one line per image, "
        "in attachment order, including identical ones: its four colors from left to right, "
        "as lowercase words separated by single spaces."
    )
    expired = "did not confirm the images in time"
    # Restricted runs do not forward CODEX_HOME.
    home = Path.home() / ".codex"
    STARTUP = ["initialize", "initialized", "account/read", "config/read", "model/list",
               "thread/start", "thread/inject_items"]

    def setUp(self):
        super().setUp()
        self.addCleanup(self.assert_config, self.config_digest())

    def config_digest(self):
        return hashlib.sha256((self.home / "config.toml").read_bytes()).hexdigest()

    def assert_config(self, before):
        self.assertEqual(self.config_digest(), before)

    def accepted(self, row):
        return row["type"] == "rawResponseItem/completed" and "parts" in row

    def assert_sent(self, *methods):
        """The model list can have several pages. Everything else is sent once."""
        sent = [row["type"] for row in self.rows() if row["way"] == "in"]
        self.assertEqual([method for index, method in enumerate(sent)
                          if method != "model/list" or sent[index - 1] != method], [*self.STARTUP, *methods])

    def assert_no_prompt(self):
        self.assert_sent()
        self.assertFalse([row for row in self.rows() if row["type"].startswith("turn/")])
        self.assert_folder_removed()
        self.assert_no_residue(self.rows())

    def assert_folder_removed(self):
        [folder] = {row["folder"] for row in self.rows()}
        self.assertNotEqual(Path(folder), Path(os.environ["AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE"]).resolve())
        self.assertFalse(os.path.exists(folder))

    def assert_native_turn(self, stills, isolated=True):
        self.assert_sent("turn/start")
        rows = self.rows()

        def only(kind):
            [row] = [row for row in rows if row["type"] == kind]
            return row

        start = only("thread/start")
        self.assertEqual((start["model"], start["effort"]), ("gpt-6-luna", "low"))
        self.assertEqual(only("reply thread/start")["isolated"], isolated or None)
        [kept] = filter(self.accepted, rows)
        self.assertEqual(kept["parts"], ["input_image"] * len(stills))
        self.assertLess(kept["size"], 2_000_000)
        sent = [hashlib.sha256(base64.b64encode(still)).hexdigest() for still in stills]
        self.assertEqual(only("thread/inject_items")["images"], sent)
        signals = [rows.index(kept), rows.index(only("reply thread/inject_items"))]
        self.assertGreater(rows.index(only("turn/start")), max(signals))
        items = {row["item"] for row in rows if row["type"] in ("item/started", "item/completed")}
        self.assertLessEqual(items, {"userMessage", "reasoning", "agentMessage", "hookPrompt"})
        acceptance = max(rows[index]["at"] for index in signals)
        turn = only("turn/completed")["at"] - only("turn/start")["at"]
        print(f"  accepted after {acceptance:.2f}s, {'event' if signals[0] < signals[1] else 'reply'} first, "
              f"record {kept['size']} bytes, unchanged {kept['images'] == sent}, turn {turn:.1f}s, items {sorted(items)}")
        self.assertLess(acceptance, 10, "Revisit the 30 second limit.")
        self.assert_folder_removed()
        if isolated:
            self.assert_no_residue(rows)
        return turn

    async def test_still_over_2048_pixels(self):
        # Proves that Codex keeps it, not that it stays unscaled.
        await self.assert_read(1, lambda code: [self.png(code, 2600, 1200)])

    async def test_images_that_are_never_accepted_end_the_run(self):
        started = time.monotonic()
        await super().test_images_that_are_never_accepted_end_the_run()
        self.assertGreater(time.monotonic() - started, 30)

    async def test_omitted_model_and_effort_come_from_the_catalog(self):
        await self.assert_read(1, lambda code: [self.png(code)], mode="default", model=None, effort=None)

    async def test_a_turn_can_outlast_the_acceptance_limit(self):
        still = self.png(codes(1)[0])
        result = await self.run_stills([still], question=LONG_QUESTION, deadline_seconds=300)
        self.assertEqual(result.status, "succeeded")
        self.assertGreater(self.assert_native_turn([still]), 60)

    async def test_nothing_of_the_run_stays_on_disk(self):
        since = time.time() - 2
        instructions, prompt = (f"trace{uuid.uuid4().hex}" for _ in range(2))
        still = self.png(codes(1)[0], 800, 800, noise=64)
        result = await self.run_stills([still], f"mark-{instructions}", question=f"{self.question} Ignore {prompt}.")
        self.assertEqual(result.status, "succeeded")
        self.assert_native_turn([still])
        rows = self.rows()
        content = {"image": payload_needles(still), "prompt": [prompt.encode()], "instructions": [instructions.encode()]}
        needles = {**content, "thread ID": [row["session_id"].encode() for row in rows if row.get("session_id")][:1],
                   "item ID": [row["item_id"].encode() for row in rows if row.get("item_id")][:1]}
        # The records name both IDs. A planted file shows that the search works.
        self.record.unlink()
        planted = self.folder / "planted"
        planted.write_bytes(b"".join(group[-1] for group in needles.values()))
        found, unreadable = await asyncio.to_thread(
            find_traces, {root.resolve() for root in self.roots()}, needles, since)
        planted = planted.resolve()
        for kind, paths in found.items():
            self.assertIn(planted, paths, kind)
            paths.remove(planted)
            print(f"  {kind}: {sorted(path.name for path in paths)}")
        print(f"  unreadable files: {len(unreadable)}")
        self.assertFalse([path for path in unreadable if self.home.resolve() in path.parents])
        self.assertEqual({kind: found[kind] for kind in content}, {kind: set() for kind in content})
        for path in found["thread ID"] | found["item ID"]:
            self.assertEqual(path.parent, self.home.resolve())
            self.assertRegex(path.name, r"^(logs|state)_\d+\.sqlite(-wal|-shm)?$")

    async def run_canary(self, mode):
        """One answered run, and the markers that it left."""
        still = self.png(codes(1)[0])
        result = await self.run_stills([still], mode)
        self.assertEqual(result.status, "succeeded")
        self.assertTrue(result.text)
        self.assert_native_turn([still], isolated=mode == "canary")
        await asyncio.sleep(3)
        markers = {path.name.removeprefix("marker-") for path in self.folder.glob("marker-*")}
        print(f"  {mode} markers {sorted(markers)}")
        for name in markers:
            (self.folder / f"marker-{name}").unlink()
        self.record.unlink()
        return markers

    async def assert_canary(self, expected):
        # The control comes first: without its markers the other run proves nothing.
        self.assertEqual(await self.run_canary("control"), expected)
        self.assertEqual(await self.run_canary("canary"), set())

    async def test_no_mcp_server_or_notify_command_runs(self):
        await self.assert_canary({"mcp", "notify"})

    def edit_config(self):
        config = CodexConfig(self.cli, self.home)
        self.addCleanup(config.restore)
        return config

    @unittest.skipUnless(CODEX_CONFIG, "changes config.toml, for lab hosts only")
    async def test_no_trusted_user_hook_runs(self):
        # This form of a command means the same in every shell that Codex uses.
        hooks = {event: f'echo 1 > "{self.folder / f"marker-{event}"}"'
                 for event in ("SessionStart", "UserPromptSubmit", "Stop")}
        self.assertEqual(self.edit_config().trust_hooks(hooks), ["trusted"] * 3)
        await self.assert_canary({"mcp", "notify", *hooks})

    @unittest.skipUnless(CODEX_CONFIG, "changes config.toml, for lab hosts only")
    async def test_user_settings_cannot_inflate_or_compact_the_images(self):
        self.edit_config().set({
            "features.unified_image_budget": False, "model_auto_compact_token_limit": 100,
            "model_post_turn_compact_threshold_percent": 1,
        })
        await self.assert_four_read()

    @unittest.skipUnless(MANAGED_HOOK, "requires a managed hook")
    async def test_a_managed_hook_runs_and_the_run_is_answered(self):
        marker = Path(MANAGED_HOOK)
        marker.unlink(missing_ok=True)
        await self.assert_read(1, lambda code: [self.png(code)])
        self.assertTrue(marker.exists())
