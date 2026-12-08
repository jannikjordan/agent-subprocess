"""Process-group ownership: the leader stays unreaped until cleanup ends."""

import errno
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from _process_fixture import lock_byte
from agent_subprocess import _process

DENIED = PermissionError(errno.EPERM, "denied")


@unittest.skipIf(os.name == "nt", "process groups are POSIX only")
class PosixTreeTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    async def tree(self, code):
        tree = await _process._PosixTree.open([sys.executable, "-c", code], self.root)
        self.addAsyncCleanup(tree.release)
        return tree

    async def exited_tree(self, code="pass"):
        tree = await self.tree(code)
        await tree.wait()
        return tree

    def killpg(self, **kwargs):
        killpg = Mock(**kwargs)
        patcher = patch.object(_process.os, "killpg", killpg)
        patcher.start()
        self.addCleanup(patcher.stop)
        return killpg

    async def test_exited_group_is_not_signalled_and_leader_stays_pinned(self):
        # macOS answers EPERM for a zombie-only group; that must not replace
        # the run's own outcome, and the leader must still hold the group ID.
        tree = await self.exited_tree("raise SystemExit(3)")
        killpg = self.killpg(side_effect=DENIED)
        self.assertFalse(await tree.stop())
        self.assertFalse(await tree.stop(force=True))
        killpg.assert_not_called()
        self.assertEqual(_process._posix.exit_code(tree.pid), 3)  # Still unreaped.
        await tree.release()
        self.assertEqual(tree._popen.returncode, 3)

    async def test_remaining_member_is_stopped(self):
        lock = self.root / "member.lock"
        started = self.root / "member.started"
        member = (
            "import fcntl, os, time\n"
            f"lock = open({str(lock)!r}, 'wb')\n"
            "fcntl.flock(lock, fcntl.LOCK_EX)\n"
            f"open({str(started)!r}, 'w').close()\n"
            "time.sleep(60)\n"
        )
        tree = await self.exited_tree(
            "import subprocess, sys, time\n"
            f"subprocess.Popen([sys.executable, '-c', {member!r}],"
            " stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,"
            " stderr=subprocess.DEVNULL)\n"
            f"while not __import__('os').path.exists({str(started)!r}):"
            " time.sleep(0.01)\n"
        )
        self.assertFalse(tree.gone())
        self.assertTrue(await tree.stop())
        self.assertTrue(await tree.settle(5))
        with lock.open("rb") as stream:
            lock_byte(stream)

    async def test_denial_of_a_live_member_is_raised(self):
        tree = await self.tree("import time; time.sleep(60)")
        self.killpg(side_effect=DENIED)
        with patch.object(_process, "_GRACE", 0.05):
            with self.assertRaises(PermissionError):
                await tree.stop()

    async def test_denial_of_members_that_finish_exiting_is_ignored(self):
        tree = await self.exited_tree()
        killpg = self.killpg(side_effect=DENIED)
        exiting = iter(({tree.pid, 1_000_000}, {tree.pid, 1_000_000}))
        listed = Mock(side_effect=lambda pgid: next(exiting, {tree.pid}))
        with patch.object(_process._posix, "members", listed):
            self.assertFalse(await tree.stop())
        killpg.assert_called_once()

    async def test_reaped_leader_is_never_signalled(self):
        tree = await self.exited_tree()
        await tree.release()
        killpg = self.killpg()
        self.assertFalse(await tree.stop())
        await tree.release()
        killpg.assert_not_called()

    async def test_leader_taken_by_another_reaper_is_never_signalled(self):
        tree = await self.tree("import time; time.sleep(0.05)")
        os.waitpid(tree.pid, 0)
        killpg = self.killpg()
        self.assertEqual(await tree.wait(), 255)
        self.assertFalse(await tree.stop(force=True))
        await tree.release()
        killpg.assert_not_called()

    async def test_release_kills_and_reaps_a_running_leader(self):
        tree = await self.tree("import time; time.sleep(60)")
        await tree.release()
        self.assertEqual(tree._popen.returncode, -9)


if __name__ == "__main__":
    unittest.main()
