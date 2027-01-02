"""`delete_chat()` and `archive_chat()` through the core, against a fake Codex.

Every account folder here is a temporary one, and every ID is the test's own.
"""

import hashlib
import json
import os
import struct
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import needs_debug_core, real_core
from _scenarios import workspace_directory
from agent_subprocess import Client

if sys.platform != "win32":
    import fcntl

HERE = Path(__file__).resolve().parent
HELP = HERE.parents[1] / "conformance" / "help" / "codex-app-server.txt"
ROOT_ID = "00000000-0000-4000-8000-0000000000a1"
CHILD = "00000000-0000-4000-8000-0000000000c1"
GRANDCHILD = "00000000-0000-4000-8000-0000000000c2"
OTHER = "00000000-0000-4000-8000-0000000000b1"
CLAIMS = (".agent-subprocess" if sys.platform == "linux" else "agent-subprocess", "claims")


@needs_debug_core
@unittest.skipIf(sys.platform == "win32", "the fake Codex is a script")
class ChatTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home, self.work = self.root / "home", self.root / "work"
        for folder in (self.home, self.work):
            folder.mkdir(mode=0o700)
        self.codex = self.root / "codex"
        script = (HERE / "_chat_app_server.py").read_text("utf-8")
        script = script.replace("#!/usr/bin/env python3", f"#!{sys.executable}").replace("@HELP@", str(HELP))
        self.codex.write_text(script, "utf-8")
        self.codex.chmod(0o700)
        self.enterContext(patch.dict(os.environ, {
            "HOME": str(self.root), "CODEX_HOME": str(self.home),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        self.client = Client(executables={"codex": self.codex})
        self.chats = {}

    def chat(self, chat, parent=None, cwd=None, home=None, mode=None):
        """Store one chat of this test below the account folder."""
        home = home or self.home
        day = home / "sessions" / "2027" / "01" / "02"
        day.mkdir(parents=True, exist_ok=True, mode=0o700)
        (day / f"rollout-2027-01-02T00-00-00-{chat}.jsonl").write_text("{}\n", "utf-8")
        self.chats[chat] = {"cwd": str(cwd or self.work), "parent": parent}
        self.mode(mode, home)

    def mode(self, mode, home=None):
        (home or self.home).joinpath("fake.json").write_text(
            json.dumps({"chats": self.chats, "mode": mode}), "utf-8")

    def family(self, mode=None):
        self.chat(ROOT_ID)
        self.chat(CHILD, ROOT_ID)
        self.chat(GRANDCHILD, CHILD)
        self.chat(OTHER)
        self.mode(mode)

    def stored(self, home=None):
        return sorted(path.name[-42:-6] for path in (home or self.home).glob("*sessions/**/rollout-*.jsonl"))

    def requests(self):
        log = self.home / "requests.jsonl"
        return [json.loads(line)["method"] for line in log.read_text("utf-8").splitlines()] if log.exists() else []

    def claim_file(self, chat, suffix):
        info = os.stat(self.home)
        key = b"codex\0" + struct.pack("<QQ", info.st_dev, info.st_ino) + chat.encode()
        folder = self.root.joinpath(*CLAIMS)
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        folder.parent.chmod(0o700)
        return folder / f"{hashlib.sha256(key).hexdigest()}.{suffix}"

    def markers(self):
        return sorted(self.root.joinpath(*CLAIMS).glob("*.deleting"))

    def entry(self, chat):
        """What a run of "local calls only" keeps about a chat it started."""
        def identity(path):
            info = os.stat(path)
            return [info.st_dev, info.st_ino]

        path = self.claim_file(chat, "entry")
        path.write_text(json.dumps({
            "provider": "codex", "store": identity(self.home), "workspace": identity(self.work),
            "path": hashlib.sha256(os.fsencode(self.work)).hexdigest(), "mode": "prompt_only", "id": chat,
        }), "utf-8")
        path.chmod(0o600)
        return path

    async def delete(self, chat=ROOT_ID, cwd=None, client=None, **more):
        return await (client or self.client).delete_chat("codex", chat, cwd=cwd or self.work, **more)

    async def archive(self, chat=ROOT_ID):
        return await self.client.archive_chat("codex", chat, cwd=self.work)

    def assert_failed(self, result, code, words=""):
        self.assertEqual(result.outcome, "error", result)
        self.assertEqual(result.error.code, code, result)
        self.assertIn(words, result.error.message)

    async def test_delete_takes_the_chat_and_its_sub_agents_and_nothing_else(self):
        self.family()
        result = await self.delete()
        self.assertEqual((result.outcome, result.error), ("deleted", None))
        self.assertEqual(self.stored(), [OTHER])
        self.assertEqual(self.markers(), [])
        self.assertEqual((await self.delete()).outcome, "not_found")

    async def test_an_unknown_id_is_not_found_and_nothing_is_asked_to_change(self):
        self.family()
        result = await self.delete("00000000-0000-4000-8000-000000000999")
        self.assertEqual(result.outcome, "not_found", result)
        self.assertNotIn("thread/delete", self.requests())

    async def test_only_one_full_id_and_only_codex_reach_a_cli(self):
        self.family()
        for chat in ("last", ROOT_ID[:8], ROOT_ID.upper(), ""):
            self.assert_failed(await self.delete(chat), "invalid_request")
        for change in (self.client.delete_chat, self.client.archive_chat):
            result = await change("claude", ROOT_ID, cwd=self.work)
            self.assert_failed(result, "unsupported_setting", "not offered for Claude Code")
        self.assertEqual(self.requests(), [])

    async def test_a_chat_of_another_folder_is_refused(self):
        self.family()
        other = self.root / "other"
        other.mkdir()
        self.assert_failed(await self.delete(cwd=other), "permission_denied", "different working directory")
        self.assertEqual(len(self.stored()), 4)
        self.assertNotIn("thread/delete", self.requests())

    async def test_another_account_folder_keeps_its_chat(self):
        second = self.root / "second"
        second.mkdir(mode=0o700)
        self.chat(ROOT_ID, home=second)
        self.mode(None)
        self.assertEqual((await self.delete()).outcome, "not_found")
        self.assertEqual(self.stored(second), [ROOT_ID])

    async def test_a_chat_or_sub_agent_in_use_by_this_library_is_busy(self):
        for chat in (ROOT_ID, GRANDCHILD):
            self.family()
            with self.claim_file(chat, "lock").open("a+b") as lock:
                os.chmod(lock.name, 0o600)
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assert_failed(await self.delete(), "session_busy")
            self.assertEqual(len(self.stored()), 4)
            self.assertNotIn("thread/delete", self.requests())
            self.assertEqual(self.markers(), [])

    async def test_a_refusal_of_codex_changes_nothing_and_leaves_no_record(self):
        for mode, code in (("active_writer", "session_busy"), ("unknown_method", "unsupported_setting")):
            self.family(mode)
            result = await self.delete()
            self.assert_failed(result, code)
            self.assertEqual(sorted(result.error.remaining), sorted([ROOT_ID, CHILD, GRANDCHILD]))
            self.assertEqual((len(self.stored()), self.markers()), (4, []))

    async def test_sub_agents_that_change_or_cannot_be_listed_stop_the_delete(self):
        for mode, code in (("grows", "session_busy"), ("list_fails", "unsupported_setting")):
            self.family(mode)
            self.assert_failed(await self.delete(), code, "sub-agents")
            self.assertEqual(len(self.stored()), 4)
            self.assertNotIn("thread/delete", self.requests())

    async def test_without_proof_the_outcome_stays_open_and_a_repeat_finishes(self):
        for mode in ("no_right", "dies", "dies_after", "malformed", "no_effect", "foreign_notice",
                     "row_stays", "file_stays"):
            with self.subTest(mode):
                self.family(mode)
                result = await self.delete()
                self.assert_failed(result, "provider_error", "outcome is open")
                self.assertEqual(len(self.markers()), 3, mode)
                self.assertTrue(set(result.error.remaining) <= {ROOT_ID, CHILD, GRANDCHILD})
                self.mode(None)
                for left in self.home.glob("sessions/**/*.moved"):
                    left.unlink()
                again = await self.delete()
                self.assertEqual(again.outcome, "deleted", again)
                self.assertEqual((self.stored(), self.markers()), ([OTHER], []))

    async def test_the_deadline_in_the_middle_keeps_the_record_for_a_repeat(self):
        self.family("hangs")
        self.assert_failed(await self.delete(deadline_seconds=5), "timeout")
        self.assertEqual(len(self.markers()), 3)
        self.mode(None)
        self.assertEqual((await self.delete()).outcome, "deleted")

    async def test_an_open_record_holds_the_sub_agents_and_the_folder(self):
        self.family("dies")
        await self.delete()
        self.mode(None)
        self.assert_failed(await self.delete(CHILD), "session_busy", "unfinished delete")
        other = self.root / "other"
        other.mkdir()
        self.assert_failed(await self.delete(cwd=other), "core_error", "cannot be used")
        self.assert_failed(await self.archive(), "session_busy", "not finished")
        self.assertEqual(len(self.stored()), 4)

    async def test_a_sub_agent_that_appears_before_a_repeat_stops_it(self):
        self.family("dies")
        await self.delete()
        self.chat("00000000-0000-4000-8000-0000000000c3", ROOT_ID)
        self.assert_failed(await self.delete(), "session_busy", "sub-agents")
        self.assertEqual(len(self.stored()), 5)

    async def test_an_unreadable_record_names_its_remedy(self):
        self.family()
        marker = self.claim_file(ROOT_ID, "deleting")
        marker.write_text("not a record", "utf-8")
        marker.chmod(0o600)
        result = await self.delete()
        self.assert_failed(result, "core_error", marker.name)
        self.assertNotIn(str(self.home), result.error.message)
        self.assertEqual(len(self.stored()), 4)

    async def test_the_reported_chat_and_path_must_be_the_asked_ones(self):
        for mode, code in (("wrong_id", "provider_error"), ("outside", "unsupported_setting")):
            self.family(mode)
            self.assert_failed(await self.delete(), code)
            self.assertEqual(len(self.stored()), 4)
            self.assertNotIn("thread/delete", self.requests())

    async def test_a_shared_sessions_link_is_taken_and_any_other_is_refused(self):
        shared = self.root / "shared"
        shared.mkdir(mode=0o700)
        (self.home / "sessions").symlink_to(shared, target_is_directory=True)
        self.family()
        shared.chmod(0o777)
        self.assert_failed(await self.delete(), "unsupported_setting", "vouch")
        shared.chmod(0o700)
        inside = shared / "2027" / "linked"
        inside.symlink_to(self.work, target_is_directory=True)
        self.assert_failed(await self.delete(), "unsupported_setting", "vouch")
        inside.unlink()
        database = self.home / "state_5.sqlite"
        database.symlink_to(self.root / "state")
        (self.root / "state").write_bytes(b"")
        self.assert_failed(await self.delete(), "unsupported_setting", "vouch")
        database.unlink()
        self.assertNotIn("thread/delete", self.requests())
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual(self.stored(), [OTHER])
        self.assertEqual(len(list(shared.glob("**/*.jsonl"))), 1)

    async def test_archive_moves_the_chat_and_its_sub_agents_once(self):
        self.family()
        self.assertEqual((await self.archive()).outcome, "archived")
        archived = sorted(path.name[-42:-6] for path in (self.home / "archived_sessions").iterdir())
        self.assertEqual(archived, sorted([ROOT_ID, CHILD, GRANDCHILD]))
        self.assertEqual((await self.archive()).outcome, "already_archived")
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual(self.stored(), [OTHER])

    async def test_archive_never_claims_what_did_not_happen(self):
        self.assert_failed(await self.prepared_archive(None, "00000000-0000-4000-8000-000000000999"),
                           "session_not_found")
        result = await self.prepared_archive("no_effect", ROOT_ID)
        self.assert_failed(result, "provider_error")
        self.mode(None)
        self.assertEqual((await self.archive()).outcome, "archived")
        archived = next((self.home / "archived_sessions").glob(f"*{CHILD}.jsonl"))
        archived.rename(self.home / "sessions" / archived.name)
        result = await self.archive()
        self.assert_failed(result, "provider_error", "not every sub-agent")
        self.assertEqual(result.error.remaining, (CHILD,))

    async def prepared_archive(self, mode, chat):
        self.family(mode)
        return await self.archive(chat)

    async def test_local_calls_only_takes_only_a_chat_the_mode_started(self):
        # A chat of the mode works in a private folder, not in the workspace.
        self.chat(ROOT_ID, cwd=self.root / "private")
        local = Client(executables={"codex": self.codex}, local_only=True)
        self.assert_failed(await self.delete(client=local), "local_only_refused")
        self.assertEqual(self.requests(), [])
        entry = self.entry(ROOT_ID)
        other = self.root / "other"
        other.mkdir()
        self.assert_failed(await self.delete(client=local, cwd=other), "local_only_refused")
        self.assert_failed(await self.delete(cwd=other), "permission_denied")
        result = await self.delete(client=local)
        self.assertEqual(result.outcome, "deleted", result)
        self.assertFalse(entry.exists())

    async def test_without_the_mode_a_chat_of_the_mode_is_deleted_with_its_entry(self):
        # As a resume without the mode, the call is not refused and the entry goes.
        self.chat(ROOT_ID, cwd=self.root / "private")
        entry = self.entry(ROOT_ID)
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertFalse(entry.exists())
