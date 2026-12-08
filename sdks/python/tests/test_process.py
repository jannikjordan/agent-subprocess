"""Process-group ownership: the leader stays unreaped until cleanup ends."""

import asyncio
import errno
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from _process_fixture import lock_byte
from agent_subprocess import _process
from agent_subprocess._providers import Failure

if os.name != "nt":
    from agent_subprocess import _posix

DENIED = PermissionError(errno.EPERM, "denied")
SLEEP = "import time; time.sleep(60)"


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

    def patch(self, target, name, mock):
        patcher = patch.object(target, name, mock)
        patcher.start()
        self.addCleanup(patcher.stop)
        return mock

    def killpg(self, **kwargs):
        return self.patch(_process.os, "killpg", Mock(**kwargs))

    async def test_exited_group_is_not_signalled_and_leader_stays_pinned(self):
        # macOS answers EPERM for a zombie-only group; that must not replace
        # the run's own outcome, and the leader must still hold the group ID.
        tree = await self.exited_tree("raise SystemExit(3)")
        killpg = self.killpg(side_effect=DENIED)
        self.assertFalse(tree.stop())
        self.assertTrue(tree.kill_and_confirm())
        killpg.assert_not_called()
        self.assertEqual(_posix.exit_code(tree.pid), 3)  # Still unreaped.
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
        self.assertTrue(tree.stop())
        self.assertTrue(await tree.settle(5))
        with lock.open("rb") as stream:
            lock_byte(stream)

    async def test_refused_signals_neither_raise_nor_end_cleanup(self):
        # As in the core, a refused signal is retried until the group is
        # confirmed gone, and it never becomes the run's outcome.
        tree = await self.tree(SLEEP)
        killpg = os.killpg
        refusals = iter((DENIED, DENIED, DENIED))

        def refuse_then_kill(pgid, sig):
            if (refusal := next(refusals, None)) is not None:
                raise refusal
            killpg(pgid, sig)

        self.killpg(side_effect=refuse_then_kill)
        self.assertFalse(tree.stop())
        await _process._cleanup(tree, None)
        self.assertEqual(tree._popen.returncode, -9)

    async def test_unknown_members_never_confirm_gone(self):
        tree = await self.exited_tree()
        self.patch(_posix, "members", Mock(return_value=None))
        killpg = self.killpg()
        self.assertFalse(tree.gone())
        self.assertFalse(tree.kill_and_confirm())
        killpg.assert_called_once()

    async def test_reaped_leader_is_never_signalled_or_waited(self):
        tree = await self.tree(SLEEP)
        # A leader whose exit is not seen in time goes to the reaper thread.
        with patch.object(_posix, "exit_code", Mock(return_value=None)):
            with patch.object(_process, "_GRACE", 0.05):
                await tree.release()
        exit_code = self.patch(_posix, "exit_code", Mock(return_value=None))
        killpg = self.killpg()
        self.assertIsNone(tree.exit_code())
        self.assertTrue(tree.gone())
        self.assertFalse(tree.stop(force=True))
        await tree.release()
        killpg.assert_not_called()
        exit_code.assert_not_called()

    async def test_leader_taken_by_another_reaper_is_never_signalled(self):
        tree = await self.tree("import time; time.sleep(0.05)")
        os.waitpid(tree.pid, 0)
        killpg = self.killpg()
        self.assertEqual(await tree.wait(), 255)
        self.assertFalse(tree.stop(force=True))
        await tree.release()
        killpg.assert_not_called()

    async def test_release_kills_and_reaps_a_running_leader(self):
        tree = await self.tree(SLEEP)
        await tree.release()
        self.assertEqual(tree._popen.returncode, -9)

    async def test_exit_status_keeps_its_low_byte(self):
        # macOS waitid reports the full exit() argument; waitpid keeps 8 bits.
        tree = await self.exited_tree("import os; os._exit(300)")
        self.assertEqual(await tree.wait(), 44)

    async def test_invisible_process_table_refuses_to_start(self):
        popen = self.patch(_process.subprocess, "Popen", Mock())
        self.patch(_posix, "processes_visible", Mock(return_value=False))
        with self.assertRaises(Failure) as raised:
            await _process._PosixTree.open([sys.executable, "-c", "pass"], self.root)
        self.assertEqual(raised.exception.error.code, "provider_error")
        popen.assert_not_called()

    async def test_failed_pipe_setup_closes_every_pipe(self):
        started = []
        popen = _process.subprocess.Popen

        def record(*args, **kwargs):
            started.append(popen(*args, **kwargs))
            return started[-1]

        loop = asyncio.get_running_loop()
        connect = Mock(side_effect=OSError(errno.EBADF, "broken"))
        with (
            patch.object(_process.subprocess, "Popen", record),
            patch.object(loop, "connect_write_pipe", connect),
        ):
            with self.assertRaises(OSError):
                await _process._PosixTree.open([sys.executable, "-c", SLEEP], self.root)
        (leader,) = started
        self.assertEqual(leader.returncode, -9)
        for pipe in (leader.stdin, leader.stdout, leader.stderr):
            self.assertTrue(pipe.closed)


@unittest.skipIf(os.name == "nt", "process groups are POSIX only")
class VisibilityTest(unittest.TestCase):
    def test_this_host_can_see_its_own_group(self):
        self.assertTrue(_posix.processes_visible.__wrapped__())

    def test_a_proc_of_another_namespace_is_not_visible(self):
        # /proc/self names another PID, as in `unshare -p -f` without a new /proc.
        with (
            patch.object(_posix.sys, "platform", "linux"),
            patch.object(
                _posix.os, "readlink", Mock(return_value=str(os.getpid() + 1))
            ),
        ):
            self.assertFalse(_posix.processes_visible.__wrapped__())

    def test_nstgid_must_name_only_the_own_pid(self):
        self.assertTrue(_posix.status_in_own_namespace("Name:\tx\n", 42))
        self.assertTrue(_posix.status_in_own_namespace("NStgid:\t42\n", 42))
        self.assertFalse(_posix.status_in_own_namespace("NStgid:\t42\t1\n", 42))
        self.assertFalse(_posix.status_in_own_namespace("NStgid:\t7\n", 42))


@unittest.skipIf(os.name == "nt", "process groups are POSIX only")
class StatTest(unittest.TestCase):
    @staticmethod
    def stat(name, state, group, threads):
        rest = ["1", str(group)] + ["0"] * 14 + [str(threads), "0"]
        return f"12 ({name}) {state} ".encode() + " ".join(rest).encode()

    def test_fields_follow_the_last_parenthesis(self):
        line = self.stat("a) R 1 99 (b", "S", 77, 1)
        self.assertEqual(_posix.parse_stat(line), (77, False))

    def test_zombie_with_a_live_thread_has_not_exited(self):
        self.assertEqual(_posix.parse_stat(self.stat("z", "Z", 5, 2)), (5, False))
        self.assertEqual(_posix.parse_stat(self.stat("z", "Z", 5, 1)), (5, True))

    def test_short_or_garbled_lines_are_unknown(self):
        self.assertIsNone(_posix.parse_stat(b"12 (x) S 1 2"))
        self.assertIsNone(_posix.parse_stat(self.stat("x", "S", "g", 1)))
        self.assertIsNone(_posix.parse_stat(b""))


@unittest.skipUnless(sys.platform == "linux", "the /proc scan is Linux only")
class LinuxMembersTest(unittest.TestCase):
    def test_unparsable_stat_makes_the_scan_unknown(self):
        with patch.object(_posix, "parse_stat", Mock(return_value=None)):
            self.assertIsNone(_posix.members(os.getpgrp()))

    def test_refused_getpgid_makes_the_scan_unknown(self):
        with (
            patch.object(_posix, "open", Mock(side_effect=DENIED), create=True),
            patch.object(_posix.os, "getpgid", Mock(side_effect=DENIED)),
        ):
            self.assertIsNone(_posix.members(os.getpgrp()))

    def test_unreadable_stat_falls_back_to_getpgid(self):
        own = os.getpid()
        with patch.object(_posix, "open", Mock(side_effect=DENIED), create=True):
            self.assertIn(own, _posix.members(os.getpgrp()))


class LaunchErrorTest(unittest.IsolatedAsyncioTestCase):
    async def run_child(self, command):
        loop = asyncio.get_running_loop()
        with tempfile.TemporaryDirectory() as directory:
            return await _process.run_child(
                command,
                Path(directory),
                b"",
                lambda record: None,
                loop.create_future(),
                loop.time() + 30,
            )

    async def test_missing_executable_is_not_found(self):
        absent = str(Path(sys.executable).with_name("absent.exe"))
        with self.assertRaises(FileNotFoundError):
            await self.run_child([absent])

    @unittest.skipUnless(os.name == "nt", "POSIX keeps one byte of an exit status")
    async def test_any_exit_code_belongs_to_the_provider(self):
        code, _ = await self.run_child(
            [sys.executable, "-c", "raise SystemExit(0x5AF00002)"]
        )
        self.assertEqual(code, 0x5AF00002)


@unittest.skipUnless(os.name == "nt", "the bootstrap is Windows only")
class LaunchStatusTest(unittest.IsolatedAsyncioTestCase):
    async def test_an_open_writer_leaves_the_wait_cancellable(self):
        from agent_subprocess._windows import LaunchStatus

        status = LaunchStatus()
        self.addCleanup(status.close)
        # Nobody reports while the write end stays open.
        with self.assertRaises(TimeoutError):
            await asyncio.wait_for(_process._poll(status.ready), 0.1)
        status._close_writer()
        self.assertTrue(status.ready())
        status.check()


if __name__ == "__main__":
    unittest.main()
