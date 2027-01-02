"""`delete_chat()` and `archive_chat()` of Claude Code through the core.

The core starts no CLI for them: every chat here is a few files of the test's
own in a temporary account folder, so these tests run on all three systems.
"""

import asyncio
import contextlib
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import needs_debug_core, real_core
from _scenarios import workspace_directory
from agent_subprocess import Client

if sys.platform == "win32":
    import msvcrt
else:
    import fcntl

CHAT = "00000000-0000-4000-8000-0000000000a1"
OTHER = "00000000-0000-4000-8000-0000000000b1"
MISSING = "00000000-0000-4000-8000-000000000999"
CLAIMS = (".agent-subprocess" if sys.platform == "linux" else "agent-subprocess", "claims")
EARLY, MARKED, LATE = "2026-01-01T00:00:00.000Z", "2026-06-01T00:00:00+00:00", "2026-07-01T00:00:00.000Z"
FUTURE = "2099-01-01T00:00:00.000Z"


def link_folder(link, target):
    """A link to a folder: on Windows a junction, which needs no privilege."""
    if sys.platform == "win32":
        subprocess.run(["cmd", "/c", "mklink", "/J", str(link), str(target)], check=True, capture_output=True)
    else:
        link.symlink_to(target, target_is_directory=True)


def prompt(text, at, **more):
    return {"type": "user", "timestamp": at, "message": {"role": "user", "content": text}, **more}


class ClaudeChatCase(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home, self.work = self.root / "home", self.root / "work"
        for folder in (self.home, self.work):
            folder.mkdir(mode=0o700)
        self.enterContext(patch.dict(os.environ, {
            "HOME": str(self.root), "CLAUDE_CONFIG_DIR": str(self.home),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        self.client = Client()

    @property
    def folder(self):
        return re.sub("[^A-Za-z0-9]", "-", str(self.work))

    def file(self, relative, text="{}\n"):
        path = self.home / relative
        for parent in reversed(path.relative_to(self.home).parents):
            (self.home / parent).mkdir(mode=0o700, exist_ok=True)
        path.write_text(text, "utf-8")
        path.chmod(0o600)
        return path

    def transcript(self, chat=CHAT, cwd=None, session=None, records=(), folder=None):
        head = {"type": "queue-operation", "sessionId": session or chat}
        first = prompt("hello", EARLY, sessionId=session or chat, cwd=str(cwd or self.work))
        text = "".join(json.dumps(record) + "\n" for record in (head, first, *records))
        return self.file(f"projects/{folder or self.folder}/{chat}.jsonl", text)

    def chat(self, chat=CHAT):
        """A chat with a sub-agent, an edited file and what else carries its ID."""
        self.transcript(chat)
        project = f"projects/{self.folder}"
        for name in (f"{project}/{chat}/subagents/agent-1.jsonl", f"{project}/{chat}/tool-results/a.txt",
                     f"{project}/{chat}.jsonl.superseded-rc-1", f"{project}/{chat}.superseded-1/b",
                     f"file-history/{chat}/starter.json", f"session-env/{chat}/starter"):
            self.file(name)

    def carrying(self, chat=CHAT, home=None):
        home = home or self.home
        return sorted(path.relative_to(home).as_posix() for path in home.rglob(f"*{chat}*"))

    def ignores_case(self):
        return (self.root / "WORK").exists()

    def tree(self, home=None):
        """Every file and folder of the account folder, each file with its content."""
        home = home or self.home
        return {path.relative_to(home).as_posix(): None if path.is_dir() else path.read_bytes()
                for path in home.rglob("*")}

    def notes(self):
        return sorted((self.home / "state" / "deleted-transcripts").glob("*"))

    def note_names(self):
        keys = (f"{self.folder}/{CHAT}.jsonl", f"{CHAT}.jsonl")
        return sorted(hashlib.sha256(key.lower().encode()).hexdigest() for key in keys)

    def markers(self):
        return list(self.root.joinpath(*CLAIMS).glob("*.deleting"))

    def claim_file(self, chat, suffix):
        info = os.stat(self.home)
        key = b"claude\0" + struct.pack("<QQ", info.st_dev, info.st_ino) + chat.encode()
        folder = self.root.joinpath(*CLAIMS)
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        folder.parent.chmod(0o700)
        return folder / f"{hashlib.sha256(key).hexdigest()}.{suffix}"

    async def delete(self, chat=CHAT, cwd=None, client=None, **more):
        return await (client or self.client).delete_chat("claude", chat, cwd=cwd or self.work, **more)

    async def archive(self, chat=CHAT, cwd=None):
        return await self.client.archive_chat("claude", chat, cwd=cwd or self.work)

    def assert_failed(self, result, code, words=""):
        self.assertEqual(result.outcome, "error", result)
        self.assertEqual(result.error.code, code, result)
        self.assertIn(words, result.error.message)

    async def assert_untouched(self, code="unsupported_setting", words="", **more):
        before = self.tree()
        self.assert_failed(await self.delete(**more), code, words)
        self.assertEqual(self.tree(), before)
        self.assertEqual((self.notes(), self.markers()), ([], []))

    @contextlib.asynccontextmanager
    async def held(self, gate_name, call=None, **more):
        """A delete, or `call`, that waits at a point of the core until the block has ended."""
        gate = self.root / gate_name
        gate.mkdir()
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"{gate_name}:{gate}"}):
            running = asyncio.create_task(call() if call else self.delete(client=Client(), **more))
            while not (gate / "exited").exists() and not running.done():
                await asyncio.sleep(0.05)
            self.assertTrue((gate / "exited").exists(), "the delete never reached the point")
            try:
                yield running
            finally:
                (gate / "resume").touch()


class ClaudeDeleteTest(ClaudeChatCase):
    async def test_delete_takes_every_name_of_the_chat_and_nothing_else(self):
        self.chat()
        self.chat(OTHER)
        kept = self.carrying(OTHER)
        result = await self.delete()
        self.assertEqual((result.outcome, result.error), ("deleted", None))
        self.assertEqual(self.carrying(), [])
        self.assertEqual(self.carrying(OTHER), kept)
        self.assertEqual(([note.name for note in self.notes()], self.markers()), (self.note_names(), []))
        self.assertEqual((await self.delete()).outcome, "not_found")

    async def test_an_unknown_id_is_not_found_also_without_any_chat(self):
        self.assertEqual((await self.delete(MISSING)).outcome, "not_found")
        self.chat()
        self.assertEqual((await self.delete(MISSING)).outcome, "not_found")
        self.assertEqual(self.notes(), [])

    async def test_records_of_another_folder_or_chat_are_refused(self):
        other = self.root / "other"
        other.mkdir()
        self.chat()
        await self.assert_untouched("permission_denied", "different working directory", cwd=other)
        self.transcript(session=OTHER)
        await self.assert_untouched(words="transcript")
        self.file(f"projects/{self.folder}/{CHAT}.jsonl", json.dumps({"type": "x", "sessionId": CHAT}) + "\n")
        await self.assert_untouched(words="transcript")
        (self.home / f"projects/{self.folder}/{CHAT}.jsonl").unlink()
        await self.assert_untouched(words="transcript")

    async def test_the_records_may_name_the_folder_through_a_link_or_in_another_case(self):
        link = self.root / "linked-work"
        link_folder(link, self.work)
        spellings = [("link in the records", {"cwd": link}, {}), ("link in the call", {}, {"cwd": link})]
        if self.ignores_case():
            spellings.append(("case", {"cwd": self.root / "WORK"}, {}))
        for name, records, call in spellings:
            with self.subTest(name):
                self.transcript(**records)
                result = await self.delete(**call)
                self.assertEqual(result.outcome, "deleted", result)

    async def test_leftovers_without_a_transcript_are_not_absence(self):
        for name in (f"file-history/{CHAT}/starter.json", f"session-env/{CHAT}/starter"):
            with self.subTest(name):
                await self.asyncSetUp()
                self.file(name)
                await self.assert_untouched(words="transcript")

    async def test_another_spelling_and_other_copies_stay(self):
        self.transcript()
        project = f"projects/{self.folder}"
        kept = [self.file(f"{project}/{CHAT}.superseded-old/a"), self.file(f"{project}/{CHAT}.superseded-2"),
                self.file(f"{project}/{CHAT}.jsonl.superseded-rc/a")]
        if sys.platform == "linux":
            kept += [self.file(f"{project}/{CHAT.upper()}.jsonl"), self.file(f"file-history/{CHAT.upper()}/a")]
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual([path for path in kept if not path.exists()], [])

    async def test_a_chat_in_two_project_folders_is_refused(self):
        self.chat()
        self.file(f"projects/-elsewhere/{CHAT}/subagents/agent-1.jsonl")
        await self.assert_untouched(words="More than one project folder")

    async def test_a_chat_in_use_by_this_library_is_busy(self):
        self.chat()
        with self.claim_file(CHAT, "lock").open("a+b") as lock:
            if sys.platform == "win32":
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                os.chmod(lock.name, 0o600)
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            await self.assert_untouched("session_busy")
            if sys.platform == "win32":
                lock.seek(0)
                msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)

    async def test_a_link_or_a_shared_file_below_the_folders_is_refused(self):
        def move_history(outside, inside):
            history = self.home / f"file-history/{CHAT}"
            history.rename(outside / "history")
            link_folder(history, outside / "history")

        for name, spoil in (
            ("folder link", lambda outside, inside: link_folder(inside / "linked", outside)),
            ("history link", move_history),
            ("hard link", lambda outside, inside: os.link(inside / "tool-results/a.txt", outside / "second")),
        ):
            with self.subTest(name):
                await self.asyncSetUp()
                outside = self.root / "outside"
                outside.mkdir()
                (outside / "kept").write_text("kept", "utf-8")
                inside = self.home / f"projects/{self.folder}/{CHAT}"
                self.chat()
                spoil(outside, inside)
                await self.assert_untouched(words="vouch")
                self.assertTrue((outside / "kept").exists())

    async def test_a_linked_project_folder_is_never_entered(self):
        self.transcript()
        project = self.home / "projects" / self.folder
        project.rename(self.root / "moved")
        link_folder(project, self.root / "moved")
        await self.assert_untouched(words="vouch")
        # One that does not hold the chat is no reason to refuse.
        self.assertEqual((await self.delete(MISSING)).outcome, "not_found")

    @unittest.skipIf(sys.platform == "win32", "modes are Unix's")
    async def test_a_file_or_folder_that_others_can_write_is_refused(self):
        self.chat()
        project = self.home / "projects" / self.folder
        for path, mode in ((project / f"{CHAT}.jsonl", 0o606), (project / CHAT / "subagents", 0o707),
                           (project, 0o707)):
            with self.subTest(path=path.name):
                before = path.stat().st_mode
                path.chmod(mode)
                await self.assert_untouched(words="vouch")
                path.chmod(before)

    async def test_the_folders_of_chats_may_be_links_as_shared_accounts_have_them(self):
        self.chat()
        shared = self.root / "shared"
        shared.mkdir(mode=0o700)
        for name in ("projects", "file-history", "session-env"):
            (self.home / name).rename(shared / name)
            link_folder(self.home / name, shared / name)
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual(self.carrying(home=shared), [])

    @unittest.skipIf(sys.platform == "win32", "modes are Unix's")
    async def test_a_linked_folder_that_others_can_write_is_refused(self):
        self.chat()
        shared = self.root / "shared"
        shared.mkdir(mode=0o700)
        (self.home / "projects").rename(shared / "projects")
        link_folder(self.home / "projects", shared / "projects")
        (shared / "projects").chmod(0o707)
        self.assert_failed(await self.delete(), "unsupported_setting", "vouch")
        self.assertTrue((shared / "projects" / self.folder / f"{CHAT}.jsonl").exists())


@needs_debug_core
class ClaudeInterruptedDeleteTest(ClaudeChatCase):
    def lone_file(self):
        """A chat whose first file to go is the one of its sub-agent."""
        self.transcript()
        return self.file(f"projects/{self.folder}/{CHAT}/subagents/agent-1.jsonl")

    @contextlib.contextmanager
    def unremovable(self, path):
        if sys.platform == "win32":
            with path.open("rb"):
                yield
        else:
            path.parent.chmod(0o500)
            try:
                yield
            finally:
                path.parent.chmod(0o700)

    async def test_a_failure_before_the_first_delete_leaves_no_note_and_no_record(self):
        path = self.lone_file()
        before = self.tree()
        with self.unremovable(path):
            self.assert_failed(await self.delete(), "provider_error", "not completely deleted")
        self.assertEqual({name: text for name, text in self.tree().items() if not name.startswith("state")}, before)
        self.assertEqual((self.notes(), self.markers()), ([], []))
        self.assertEqual((await self.delete()).outcome, "deleted")

    async def test_a_note_that_was_there_stays_with_its_time_and_does_not_stop_a_delete(self):
        path = self.lone_file()
        note = self.file(f"state/deleted-transcripts/{self.note_names()[0]}", "")
        os.utime(note, (1_000_000, 1_000_000))
        with self.unremovable(path):
            self.assert_failed(await self.delete(), "provider_error")
        self.assertEqual([found.name for found in self.notes()], [note.name])
        self.assertEqual(note.stat().st_mtime, 1_000_000)
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual(len(self.notes()), 2)

    async def test_a_transcript_that_changes_during_the_call_stops_it(self):
        self.chat()
        transcript = self.home / f"projects/{self.folder}/{CHAT}.jsonl"
        async with self.held("chat-checked") as running:
            with transcript.open("a", encoding="utf-8") as stream:
                stream.write("{}\n")
            before = self.tree()
        self.assert_failed(await running, "session_busy", "changed")
        self.assertEqual(self.tree(), before)
        self.assertEqual((self.notes(), self.markers()), ([], []))

    async def test_a_deadline_before_the_first_delete_changes_nothing(self):
        self.chat()
        before = self.tree()
        async with self.held("chat-checked", deadline_seconds=3) as running:
            await asyncio.sleep(3.5)
        self.assert_failed(await running, "timeout")
        await asyncio.sleep(1)
        self.assertEqual(self.tree(), before)
        self.assertEqual((self.notes(), self.markers()), ([], []))

    async def half_deleted(self):
        """A delete that its deadline ended between two files."""
        self.chat()
        async with self.held("chat-removing", deadline_seconds=3) as running:
            await asyncio.sleep(3.5)
        self.assert_failed(await running, "timeout")
        self.assertEqual((len(self.notes()), len(self.markers())), (2, 1))

    async def test_a_deadline_between_two_files_is_finished_by_a_repeat(self):
        self.chat()
        before = len(self.tree())
        await self.half_deleted()
        # Without the two notes and their two folders.
        self.assertLess(len(self.tree()) - 4, before)
        self.assertIn(f"projects/{self.folder}/{CHAT}.jsonl", self.carrying(), "the transcript goes last")
        self.assert_failed(await self.archive(), "session_busy", "delete")
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual((self.carrying(), self.markers()), ([], []))

    async def test_a_repeat_after_the_transcript_is_gone_finishes_with_the_notes_there(self):
        await self.half_deleted()
        # As a call that ended right after the transcript would leave it.
        for path in self.home.rglob(f"*{CHAT}*"):
            if path.is_dir():
                shutil.rmtree(path)
            elif path.exists():
                path.unlink()
        result = await self.delete()
        self.assertEqual((result.outcome, result.error), ("deleted", None))
        self.assertEqual((len(self.notes()), self.markers()), (2, []))

    async def test_a_repeat_refuses_a_replaced_file_or_folder_of_chats(self):
        def transcript():
            path = self.home / f"projects/{self.folder}/{CHAT}.jsonl"
            path.rename(self.root / "old")
            self.transcript()

        def emptied():
            (self.home / "file-history").rename(self.root / "history")
            (self.home / "file-history").mkdir(mode=0o700)

        def gone():
            (self.home / "projects").rename(self.root / "projects")

        for name, replace in (("transcript", transcript), ("empty folder", emptied), ("no projects", gone)):
            with self.subTest(name):
                await self.asyncSetUp()
                await self.half_deleted()
                replace()
                before = self.tree()
                result = await self.delete()
                self.assert_failed(result, "session_busy", "replaced")
                self.assertEqual(result.error.remaining, (CHAT,))
                self.assertEqual((self.tree(), len(self.markers())), (before, 1))

    async def test_a_repeat_that_fails_keeps_the_first_record(self):
        await self.half_deleted()
        recorded = self.markers()[0].read_bytes()
        shutil.rmtree(self.home / "file-history" / CHAT, ignore_errors=True)
        async with self.held("chat-checked", deadline_seconds=3) as running:
            await asyncio.sleep(3.5)
        self.assert_failed(await running, "timeout")
        self.assertEqual(self.markers()[0].read_bytes(), recorded)

    @unittest.skipIf(sys.platform == "win32", "a folder cannot be held open here")
    async def test_a_repeat_that_removes_nothing_takes_its_notes_back(self):
        path = self.lone_file()
        async with self.held("chat-removing", deadline_seconds=3) as running:
            await asyncio.sleep(3.5)
        self.assert_failed(await running, "timeout")
        for note in self.notes():
            note.unlink()
        chat = path.parents[1]
        chat.chmod(0o500)
        try:
            self.assert_failed(await self.delete(), "provider_error", "not completely deleted")
        finally:
            chat.chmod(0o700)
        self.assertEqual((self.notes(), len(self.markers())), ([], 1))

    async def test_an_archived_chat_that_changes_during_the_call_is_not_reported(self):
        transcript = self.transcript()
        self.assertEqual((await self.archive()).outcome, "archived")
        async with self.held("chat-checked", call=self.archive) as running:
            with transcript.open("a", encoding="utf-8") as stream:
                stream.write("{}\n")
        self.assert_failed(await running, "session_busy", "changed")

    async def test_a_folder_of_chats_swapped_during_a_search_is_not_absence(self):
        self.transcript()
        for name in ("first", "second"):
            (self.root / name).mkdir(mode=0o700)
        (self.home / "projects").rename(self.root / "first" / "projects")
        (self.root / "second" / "projects").mkdir(mode=0o700)
        link = self.home / "projects"
        link_folder(link, self.root / "first" / "projects")
        async with self.held("chat-looked", call=lambda: self.delete(MISSING)) as running:
            if sys.platform == "win32":
                os.rmdir(link)
            else:
                link.unlink()
            link_folder(link, self.root / "second" / "projects")
        self.assert_failed(await running, "unsupported_setting", "vouch")

    async def test_a_change_during_the_clock_check_stops_the_mark(self):
        transcript = self.transcript()
        async with self.held("chat-marking", call=self.archive) as running:
            with transcript.open("a", encoding="utf-8") as stream:
                stream.write("{}\n")
        self.assert_failed(await running, "session_busy", "changed")
        self.assertFalse((transcript.with_suffix("") / "archived.json").exists())

    async def test_a_record_that_names_no_single_project_folder_is_not_used(self):
        await self.half_deleted()
        marker = self.markers()[0]
        record = json.loads(marker.read_text("utf-8"))
        before = self.tree()
        for name, files in (("absolute", {**record["files"], "folder": str(self.work)}),
                            ("upwards", {**record["files"], "folder": ".."}), ("none", None)):
            with self.subTest(name):
                marker.write_text(json.dumps({**record, "files": files}), "utf-8")
                self.assert_failed(await self.delete(), "core_error", "cannot be used")
                self.assertEqual(self.tree(), before)


class ClaudeArchiveTest(ClaudeChatCase):
    def mark(self):
        return self.home / f"projects/{self.folder}/{CHAT}/archived.json"

    async def test_archive_writes_the_vendors_mark_once(self):
        transcript = self.transcript()
        text = transcript.read_bytes()
        self.assertEqual((await self.archive()).outcome, "archived")
        mark = json.loads(self.mark().read_text("utf-8"))
        self.assertEqual((mark["archived"], mark["by"], sorted(mark)), (True, "sdk", ["archived", "at", "by"]))
        self.assertTrue(mark["at"].endswith("Z"), mark)
        if sys.platform != "win32":
            self.assertEqual((self.mark().stat().st_mode & 0o777, self.mark().parent.stat().st_mode & 0o777),
                             (0o600, 0o700))
        written = self.mark().read_bytes()
        self.assertEqual((await self.archive()).outcome, "already_archived")
        self.assertEqual((self.mark().read_bytes(), transcript.read_bytes()), (written, text))

    async def test_only_a_later_user_record_or_an_unmarking_lets_it_be_written_again(self):
        quiet = (prompt("before", EARLY), {"type": "assistant", "timestamp": LATE}, {"type": "system", "timestamp": LATE},
                 {"type": "attachment", "timestamp": LATE, "attachment": {"type": "other"}})
        queued = {"type": "attachment", "timestamp": LATE,
                  "attachment": {"type": "queued_command", "prompt": "go on"}}
        for name, records, expected in (("none", quiet, "already_archived"),
                                        ("a prompt", (prompt("again", LATE),), "archived"),
                                        ("a queued one", (queued,), "archived")):
            with self.subTest(name):
                self.transcript(records=records)
                self.file(f"projects/{self.folder}/{CHAT}/archived.json", json.dumps({"archived": True, "at": MARKED}))
                self.assertEqual((await self.archive()).outcome, expected)
        self.file(f"projects/{self.folder}/{CHAT}/archived.json", json.dumps({"archived": False, "at": LATE}))
        self.assertEqual((await self.archive()).outcome, "archived")

    async def test_a_record_from_the_future_is_a_wrong_clock(self):
        self.transcript(records=(prompt("later", FUTURE),))
        before = self.tree()
        self.assert_failed(await self.archive(), "provider_error", "clock")
        self.assertEqual(self.tree(), before)

    async def test_a_folder_of_another_spelling_gets_no_mark(self):
        if not self.ignores_case():
            self.skipTest("the file system tells the spellings apart")
        self.transcript()
        other = self.file(f"projects/{self.folder}/{CHAT.upper()}/a").parent
        self.assert_failed(await self.archive(), "unsupported_setting", "vouch")
        self.assertEqual([path.name for path in other.iterdir()], ["a"])

    async def test_archive_refuses_what_delete_refuses(self):
        self.assert_failed(await self.archive(), "session_not_found")
        other = self.root / "other"
        other.mkdir()
        self.transcript()
        self.assert_failed(await self.archive(cwd=other), "permission_denied")
        outside = self.root / "outside"
        outside.mkdir()
        link_folder(self.home / f"projects/{self.folder}/{CHAT}", outside)
        self.assert_failed(await self.archive(), "unsupported_setting", "vouch")
        self.assertEqual(list(outside.iterdir()), [])


@unittest.skipIf(sys.platform == "win32", "local calls only are refused on Windows")
class ClaudeLocalOnlyTest(ClaudeChatCase):
    def entry(self):
        def identity(path):
            info = os.stat(path)
            return [info.st_dev, info.st_ino]

        path = self.claim_file(CHAT, "entry")
        path.write_text(json.dumps({
            "provider": "claude", "store": identity(self.home), "workspace": identity(self.work),
            "path": hashlib.sha256(os.fsencode(self.work)).hexdigest(), "mode": "prompt_only", "id": CHAT,
        }), "utf-8")
        path.chmod(0o600)
        return path

    async def test_only_a_chat_the_mode_started_is_changed(self):
        self.chat()
        local = Client(local_only=True)
        await self.assert_untouched("local_only_refused", client=local)
        entry = self.entry()
        self.assertEqual((await self.delete(client=local)).outcome, "deleted")
        self.assertFalse(entry.exists())


if __name__ == "__main__":
    unittest.main()
