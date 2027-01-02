"""What `delete_chat()` and `archive_chat()` refuse, and what they never claim."""

import asyncio
import json
import os
import shutil
import struct
import sys
import unittest
import unittest.mock

from _binaries import needs_debug_core
from _chat_case import CHILD, GRANDCHILD, OTHER, ROOT_ID, ChatCase
from agent_subprocess import Client, Prompt, RunRequest

SET = sorted([ROOT_ID, CHILD, GRANDCHILD])


@needs_debug_core
@unittest.skipIf(sys.platform == "win32", "the fake Codex is a script")
class ChatSafetyTest(ChatCase):
    def rollout(self, chat):
        return next(self.home.glob(f"sessions/**/*{chat}.jsonl"))

    async def assert_untouched(self, code="unsupported_setting", words="", **more):
        self.assert_failed(await self.delete(**more), code, words)
        self.assertNotIn("thread/delete", self.requests())
        self.assertEqual(self.markers(), [])

    async def test_a_chat_file_that_others_share_or_replace_is_refused(self):
        outside = self.root / "outside"
        for name, spoil in (
            ("link", lambda path: (path.rename(outside), path.symlink_to(outside))),
            ("hard link", lambda path: os.link(path, outside)),
            ("file mode", lambda path: path.chmod(0o666)),
            ("folder mode", lambda path: path.parent.chmod(0o777)),
        ):
            with self.subTest(name):
                self.family()
                path = self.rollout(CHILD)
                spoil(path)
                await self.assert_untouched(words="vouch")
                path.parent.chmod(0o700)
                path.unlink()
                outside.unlink(missing_ok=True)

    async def test_a_database_that_is_not_a_plain_own_file_is_refused(self):
        self.family()
        (self.home / "elsewhere").write_bytes(b"")
        inside = self.home / "databases"
        inside.mkdir(mode=0o700)
        for database in (self.home / "state_5.sqlite", inside / "state_5.sqlite"):
            with self.subTest(database.parent.name):
                database.symlink_to(self.home / "elsewhere")
                if database.parent == inside:
                    self.mode(None, config={"sqlite_home": str(inside)})
                await self.assert_untouched(words="vouch")
                database.unlink()

    async def test_a_database_folder_that_others_write_or_that_moves_is_refused(self):
        self.family()
        for name in ("first", "second"):
            (self.home / name).mkdir(mode=0o700)
        self.mode(None, config={"sqlite_home": str(self.home / "first")})
        (self.home / "first").chmod(0o777)
        await self.assert_untouched(words="vouch")
        (self.home / "first").chmod(0o700)
        (self.home / "alias").symlink_to(self.home / "first", target_is_directory=True)
        self.mode("swaps_database", config={"sqlite_home": str(self.home / "alias")})
        await self.assert_untouched(words="vouch")

    @unittest.skipUnless(sys.platform == "linux", "group write is refused elsewhere")
    async def test_group_write_is_taken_only_without_an_access_list(self):
        self.family()
        path = self.rollout(CHILD)
        path.chmod(0o660)
        # An access list that lets one more account write; its mask shows as group write.
        rules = [(1, 6, -1), (2, 6, os.getuid() + 1), (4, 0, -1), (16, 6, -1), (32, 0, -1)]
        value = struct.pack("<I", 2) + b"".join(struct.pack("<HHI", tag, perm, who % 2**32) for tag, perm, who in rules)
        os.setxattr(path, "system.posix_acl_access", value)
        await self.assert_untouched(words="vouch")
        os.removexattr(path, "system.posix_acl_access")
        path.chmod(0o660)
        self.assertEqual((await self.delete()).outcome, "deleted")

    @unittest.skipUnless(sys.platform == "linux", "group write is refused elsewhere")
    async def test_an_account_folder_of_a_umask_of_002_is_taken(self):
        self.family()
        database = self.home / "state_5.sqlite"
        database.write_bytes(b"")
        database.chmod(0o664)
        self.home.chmod(0o777)
        await self.assert_untouched(words="vouch")
        self.home.chmod(0o775)
        self.assertEqual((await self.delete()).outcome, "deleted")

    async def test_a_root_that_moves_during_the_call_stops_it(self):
        self.family("swaps_root")
        await self.assert_untouched(words="vouch")

    async def test_the_app_server_has_to_report_the_bound_account_folder(self):
        (self.root / "other").mkdir(mode=0o700)
        self.family("foreign_store")
        self.assert_failed(await self.delete(), "core_error", "different session store")
        self.assertLessEqual(set(self.requests()), {"initialize", "initialized"})

    async def test_a_sub_agent_under_another_chat_is_refused_and_named(self):
        for name, parent in (("another chat", OTHER), ("a circle", GRANDCHILD)):
            with self.subTest(name):
                self.family()
                self.chats[CHILD]["reports"] = parent
                self.mode(None)
                await self.assert_untouched("session_busy", "does not show it below")

    async def test_a_repeat_sends_nothing_for_a_chat_that_moved_away(self):
        self.family("dies")
        await self.delete()
        self.chats[GRANDCHILD].update(parent=None, reports=OTHER)
        self.mode(None)
        before = self.requests().count("thread/delete")
        self.assert_failed(await self.delete(), "session_busy", GRANDCHILD)
        self.assertEqual(self.requests().count("thread/delete"), before)
        self.assertEqual(len(self.stored()), 4)

    async def test_a_chat_whose_file_is_already_gone_can_still_be_deleted(self):
        self.family()
        path = self.rollout(ROOT_ID)
        self.chats[ROOT_ID]["row"] = str(path)
        path.unlink()
        self.mode(None)
        self.assertEqual((await self.delete()).outcome, "deleted")

    async def test_a_chat_that_codex_lists_but_cannot_show_stops_the_change(self):
        for mode in ("leaf_unreadable", "named_vanishes"):
            with self.subTest(mode):
                self.family(mode)
                await self.assert_untouched("session_busy", "changed during the call")

    async def test_a_refused_delete_of_a_sub_agent_keeps_the_record_of_its_former_root(self):
        self.family("leaves_members")
        await self.delete()
        kept = {path: path.read_bytes() for path in self.markers()}
        self.mode("active_writer")
        self.assert_failed(await self.delete(CHILD), "session_busy")
        self.assertEqual({path: path.read_bytes() for path in self.markers()}, kept)

    async def test_a_broken_record_of_a_former_root_is_not_taken_over(self):
        self.family("leaves_members")
        await self.delete()
        self.mode(None)
        marker = self.claim_file(CHILD, "deleting")
        record = json.loads(marker.read_text("utf-8"))
        marker.write_text(json.dumps({**record, "store": [0, 0]}), "utf-8")
        self.assert_failed(await self.delete(CHILD), "core_error", "cannot be used")

    async def test_a_deadline_that_passes_during_the_last_check_sends_nothing(self):
        for name, change in (("delete", self.delete), ("archive", self.archive)):
            with self.subTest(name):
                self.family("stays_on_stop")
                gate = self.root / name
                gate.mkdir()
                with unittest.mock.patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"chat-checked:{gate}"}):
                    client = Client(executables={"codex": self.codex})
                    running = asyncio.create_task(client.delete_chat("codex", ROOT_ID, cwd=self.work, deadline_seconds=5)
                                                  if name == "delete" else
                                                  client.archive_chat("codex", ROOT_ID, cwd=self.work, deadline_seconds=5))
                    while not (gate / "exited").exists() and not running.done():
                        await asyncio.sleep(0.05)
                    await asyncio.sleep(5.5)
                    (gate / "resume").touch()
                    self.assert_failed(await running, "timeout")
                asked = self.requests()
                # The next case starts without the record this one leaves.
                for marker in self.markers():
                    marker.unlink()
                self.assertNotIn(f"thread/{name}", asked)

    async def test_no_absence_is_proven_in_another_account_folder(self):
        for mode, chat in (("swaps_account_early", "00000000-0000-4000-8000-000000000999"),
                           ("swaps_account_late", ROOT_ID)):
            with self.subTest(mode):
                self.family(mode)
                result = await self.delete(chat)
                self.assertEqual(result.outcome, "error", result)
                shutil.rmtree(self.root / "old")
                for marker in self.markers():
                    marker.unlink()

    async def test_a_refusal_counts_only_where_nothing_says_otherwise(self):
        self.family("no_rollout")
        self.assert_failed(await self.delete(), "provider_error", "outcome is open")
        self.assertEqual(len(self.markers()), 3)
        for marker in self.markers():
            marker.unlink()
        self.mode("archive_refused_then_contradicted")
        self.assert_failed(await self.archive(), "provider_error", "outcome is open")

    async def test_a_chain_with_a_missing_middle_is_refused(self):
        self.family("dies")
        await self.delete()
        self.rollout(CHILD).unlink()
        self.mode(None)
        before = self.requests().count("thread/delete")
        self.assert_failed(await self.delete(), "session_busy", GRANDCHILD)
        self.assertEqual(self.requests().count("thread/delete"), before)

    async def test_a_list_without_a_clear_end_is_not_complete(self):
        for mode in ("bad_cursor", "no_cursor"):
            with self.subTest(mode):
                self.family(mode)
                await self.assert_untouched(words="listed completely")

    async def test_only_a_confirmation_of_this_request_counts(self):
        for mode in ("no_notice", "bad_notice", "stray_response", "extra_answer",
                     "renames_upper", "other_held", "late_foreign", "wrong_kind", "refused_with_notice",
                     "refused_after_a_child_notice"):
            with self.subTest(mode):
                self.family(mode)
                self.assert_failed(await self.delete(), "provider_error", "outcome is open")
                self.assertTrue(self.markers(), mode)
                for left in self.home.glob("sessions/**/*.MOVED"):
                    left.unlink()
                for left in self.home.glob("sessions/**/*.moved"):
                    left.unlink()
                self.mode(None)
                for marker in self.markers():
                    marker.unlink()
                for path in self.home.glob("sessions/**/rollout-*"):
                    path.unlink()

    async def test_a_notification_from_before_the_request_does_not_count(self):
        self.family("stale")
        self.assert_failed(await self.delete(deadline_seconds=5), "timeout")
        self.assertEqual(len(self.markers()), 3)

    async def test_a_sub_agent_that_stays_is_named_and_can_be_deleted_by_its_id(self):
        self.family("leaves_members")
        for repeat in (False, True):
            with self.subTest(repeat=repeat):
                result = await self.delete()
                self.assert_failed(result, "provider_error", "still stored")
                self.assertEqual(result.error.remaining, (CHILD, GRANDCHILD))
                self.assertIn("each ID", result.error.remedy)
        self.assertEqual(self.requests().count("thread/delete"), 1, "one request for the named chat only")
        self.mode(None)
        self.assertEqual((await self.delete(CHILD)).outcome, "deleted")
        self.assertEqual((await self.delete()).outcome, "deleted")
        self.assertEqual((self.stored(), self.markers()), ([OTHER], []))

    async def test_a_file_that_comes_back_during_the_proof_is_found(self):
        self.family("reappears")
        result = await self.delete()
        self.assert_failed(result, "provider_error", "outcome is open")
        self.assertEqual(result.error.remaining, (ROOT_ID,))

    async def test_a_record_that_disagrees_is_not_used(self):
        self.family("dies")
        await self.delete()
        markers = [self.claim_file(chat, "deleting") for chat in SET]
        record = json.loads(markers[0].read_text("utf-8"))
        twice = {**record, "chats": [*record["chats"], CHILD]}
        other = {**record, "chats": [ROOT_ID, CHILD]}
        for name, changed, altered in (("an ID twice", markers, twice), ("one differs", markers[1:2], other)):
            with self.subTest(name):
                for marker in markers:
                    marker.write_text(json.dumps(altered if marker in changed else record), "utf-8")
                self.assert_failed(await self.delete(), "core_error", "cannot be used")
        long = json.dumps(record) + " " * (256 * 1024)
        for name, text in (("a mode the mode cannot keep", json.dumps({**record, "mode": "user_cli"})),
                           ("a longer file", long)):
            with self.subTest(name):
                for marker in markers:
                    marker.write_text(text, "utf-8")
                self.assert_failed(await self.delete(), "core_error", "cannot be used")
        self.assertEqual(len(self.stored()), 4)

    async def test_an_open_record_holds_every_run_that_would_write(self):
        self.family("dies")
        await self.delete()
        self.mode(None)
        for chat in (ROOT_ID, GRANDCHILD):
            with self.subTest(chat):
                resumed = await self.client.run(RunRequest(
                    "codex", self.work, Prompt.text("hello"), permissions="prompt_only", session="persistent",
                    resume_session_id=chat, deadline_seconds=30))
                self.assertEqual(resumed.error.code, "session_busy", resumed.error)
                self.assertIn("delete", resumed.error.message)
                compacted = await self.client.compact("codex", chat, cwd=self.work, deadline_seconds=30)
                self.assertEqual(compacted.error.code, "session_busy", compacted.error)

    async def test_a_cancelled_delete_keeps_the_record(self):
        self.family("hangs")
        running = asyncio.create_task(self.delete())
        while "thread/delete" not in self.requests():
            await asyncio.sleep(0.1)
        running.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await running
        self.assertEqual(len(self.markers()), 3)
        self.mode(None)
        self.assertEqual((await self.delete()).outcome, "deleted")

    async def test_archive_takes_no_notice_of_another_chat(self):
        self.family("foreign_archive")
        self.assert_failed(await self.archive(), "provider_error", "outcome is open")

    async def test_local_calls_only_proves_the_setup_and_the_entry(self):
        self.chat(ROOT_ID, cwd=self.root / "private")
        local = Client(executables={"codex": self.codex}, local_only=True)
        entry = self.entry(ROOT_ID, mode="everything")
        self.assert_failed(await self.delete(client=local), "local_only_refused")
        entry = self.entry(ROOT_ID)
        for mode in ("feature_on", "managed"):
            with self.subTest(mode):
                self.mode(mode)
                await self.assert_untouched("local_only_refused", client=local)
                self.assertTrue(entry.exists())

    async def test_an_interrupted_delete_of_a_chat_of_the_mode_can_be_finished(self):
        self.chat(ROOT_ID, cwd=self.root / "private")
        local = Client(executables={"codex": self.codex}, local_only=True)
        entry = self.entry(ROOT_ID)
        self.mode("active_writer")
        self.assert_failed(await self.delete(client=local), "session_busy")
        self.assertTrue(entry.exists(), "nothing was changed")
        self.mode("dies")
        self.assert_failed(await self.delete(client=local), "provider_error")
        self.assertFalse(entry.exists(), "nothing resumes a chat that is half deleted")
        # A removal that failed halfway leaves the entry emptied.
        entry.write_bytes(b"retracted")
        entry.chmod(0o600)
        self.mode(None)
        self.assertEqual((await self.delete(client=local)).outcome, "deleted")
        self.assertEqual(self.markers(), [])
