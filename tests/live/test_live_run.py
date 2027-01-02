import importlib.machinery
import io
import importlib.util
import json
import os
import select
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager, redirect_stdout
from pathlib import Path
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("live-run").resolve()
LOADER = importlib.machinery.SourceFileLoader("live_run", str(SCRIPT))
SPEC = importlib.util.spec_from_loader("live_run", LOADER)
live_run = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(live_run)

# Claude's Bash line enters an absolute directory, which "/ws" is not on Windows.
WS = os.path.abspath("/ws")
SECRET = "person@example.invalid"
# The synthetic owner's home folder name; it must never reach the output.
OWNER = "owner-secret-name"
THREAD_ONE = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"
THREAD_TWO = "9d1a7b44-6c5e-4f3a-8b2c-7e6f5a4b3c21"
ORPHANING_PROVIDER = """
import subprocess, sys
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
print(child.pid, flush=True)
sys.stdin.readline()
"""
FAKE_CLAUDE = f"""#!{sys.executable}
import json, os, sys
with open(os.environ["FAKE_CALLS"], "a") as calls:
    calls.write(json.dumps(["claude", *sys.argv[1:]]) + "\\n")
logged_in = os.environ.get("FAKE_CLAUDE_LOGGED_IN") == "1"
if sys.argv[1:] == ["auth", "status", "--json"]:
    if os.environ.get("FAKE_GARBAGE"):
        sys.stdout.buffer.write(b"\\xff\\xfe")
        sys.exit(0)
    print(json.dumps({{"loggedIn": logged_in, "email": "{SECRET}", "configDirectory": "/secret"}}))
    sys.exit(0 if logged_in else 1)
sys.exit(2)
"""
FAKE_CODEX = f"""#!{sys.executable}
import json, os, sys
args = sys.argv[1:]
with open(os.environ["FAKE_CALLS"], "a") as calls:
    calls.write(json.dumps(["codex", *args]) + "\\n")
if os.environ.get("FAKE_GARBAGE"):
    sys.stdout.buffer.write(b"\\xff\\xfe")
    sys.stderr.buffer.write(b"\\xff\\xfe")
    sys.stdout.flush()
if args == ["login", "status"]:
    print("Logged in as {SECRET}")
    sys.exit(0 if os.environ.get("FAKE_CODEX_LOGGED_IN") == "1" else 1)
if len(args) == 3 and args[:2] == ["--no-daemon", "archive"]:
    if args[2] in os.environ.get("FAKE_CODEX_FAIL", "").split(","):
        sys.exit(1)
    with open(os.environ["FAKE_CODEX_LOG"], "a") as log:
        log.write(json.dumps([args[2], os.environ.get("CODEX_HOME")]) + "\\n")
    sys.exit(0)
sys.exit(2)
"""


def scratch_root(test: unittest.TestCase) -> Path:
    """A fresh folder for a synthetic home, outside /tmp, which a sandboxed provider may write."""
    base = None
    if live_run.overlaps(Path(tempfile.gettempdir()), live_run.SHARED_TEMP):
        base = "/var/tmp"
    temporary = tempfile.TemporaryDirectory(dir=base)
    test.addCleanup(temporary.cleanup)
    return Path(temporary.name).resolve()


def tree(path: Path) -> dict[str, bytes]:
    """Every file under `path` with its bytes, to prove a folder was not touched."""
    return {
        str(file.relative_to(path)): file.read_bytes()
        for file in path.rglob("*")
        if file.is_file()
    }


def repository_state(path: Path) -> dict[str, bytes]:
    """The work tree, refs, index and config of a repository: what a stray
    Git call would change. Objects and locks are left out, since Git may
    write those on its own."""
    def kept(name: str) -> bool:
        parts = Path(name).parts
        if parts[0] != ".git":
            return True
        return parts[1] in {"HEAD", "index", "config", "packed-refs", "refs"}

    return {name: data for name, data in tree(path).items() if kept(name)}


def git_out(path: Path, *args: str) -> list[str]:
    return subprocess.run(
        ["git", *args], cwd=path, capture_output=True, text=True, check=True
    ).stdout.split("\n")[:-1]


class ScratchTest(unittest.TestCase):
    """A synthetic home with CLI homes, a temp root and fake CLIs on PATH."""

    def setUp(self):
        self.root = scratch_root(self)
        self.home = self.root / OWNER
        self.tmp = self.root / "tmp"
        self.bin = self.root / "bin"
        for folder in (self.home, self.tmp, self.bin):
            folder.mkdir()
        for name, text in {
            ".claude/settings.json": "{}",
            ".claude/projects/x.jsonl": "synthetic",
            ".claude.json": "{}",
            ".codex/config.toml": "model = 'synthetic'\n",
        }.items():
            (self.home / name).parent.mkdir(parents=True, exist_ok=True)
            (self.home / name).write_text(text)
        self.homes_before = {name: tree(self.home / name) for name in (".claude", ".codex")}
        for name, text in (("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)):
            (self.bin / name).write_text(text)
            (self.bin / name).chmod(0o755)
        self.archive_log = self.root / "archived.jsonl"
        self.calls = self.root / "calls.jsonl"
        self.env = {
            **os.environ,
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "FAKE_CODEX_LOG": str(self.archive_log),
            "FAKE_CALLS": str(self.calls),
            "FAKE_CLAUDE_LOGGED_IN": "1",
            "FAKE_CODEX_LOGGED_IN": "0",
        }
        for name in (
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "FAKE_CODEX_FAIL",
            "FAKE_GARBAGE",
            "TEMP",
            "TMP",
        ):
            self.env.pop(name, None)
        self.state = self.tmp / live_run.STATE_DIR
        self.codex_ws = self.home / live_run.CODEX_WORKSPACE
        self.control = self.home / live_run.CONTROL_DIR
        self.lock = self.control / live_run.LOCK_FILE
        self.state_file = self.control / live_run.STATE_FILE

    def harness(self, *args: str, code: int = 0) -> str:
        result = subprocess.run(
            [sys.executable, str(SCRIPT), *args], env=self.env, capture_output=True, text=True
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, code, output)
        self.assertNotIn(SECRET, output)
        self.assertNotIn(OWNER, output)
        return output

    def in_harness_env(self):
        """Point the in-process module at this test's home and temp root."""
        self.enterContext(
            patch.dict(os.environ, {"HOME": str(self.home), "TMPDIR": str(self.tmp)})
        )
        for name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME"):
            self.enterContext(patch.dict(os.environ, {name: ""}))

    def run_dir(self) -> Path:
        return Path(json.loads(self.lock.read_text())["run"])

    def control_state(self) -> dict:
        return json.loads(self.state_file.read_text())

    def require_case_insensitive(self):
        # Probed on the test's own volume, not at import time.
        if not (self.home / ".CODEX").exists():
            self.skipTest("needs a case-insensitive volume")

    def assert_homes_untouched(self):
        for name, files in self.homes_before.items():
            self.assertEqual(tree(self.home / name), files, name)
        self.assertEqual((self.home / ".claude.json").read_text(), "{}")


@unittest.skipIf(os.name == "nt", "the live harness runs on macOS; POSIX fake CLIs")
class StartTest(ScratchTest):
    def test_help_starts_with_the_summary(self):
        output = self.harness("--help")
        self.assertTrue(output.startswith(live_run.SUMMARY.strip() + "\n\nUsage: live-run"))
        for command in ("start", "status", "finish"):
            self.assertIn("--dry-run", self.harness(command, "--help"))

    def test_start_prepares_a_private_run_and_resets_the_codex_workspace(self):
        output = self.harness("start", "--holder", "session-a", "--launches", "5")
        run = self.run_dir()
        self.assertEqual(run.parent, self.state)
        self.assertIn(f"$TMPDIR/{live_run.STATE_DIR}/{run.name}", output)
        self.assertIn("~/Repository/temp/agent-subprocess-live", output)
        for folder in (self.state, run, run / "ws", run / "outside"):
            self.assertEqual(stat.S_IMODE(folder.stat().st_mode), 0o700, folder)
        self.assertEqual(list((run / "outside").iterdir()), [])
        for workspace in (run / "ws", self.codex_ws):
            self.assertEqual(git_out(workspace, "log", "--format=%s"), ["synthetic workspace"])
            for name, text in live_run.SYNTHETIC_FILES.items():
                self.assertEqual((workspace / name).read_text(), text)
            self.assertEqual(git_out(workspace, "status", "--porcelain"), [])
        self.assertEqual((self.codex_ws / live_run.MARKER).read_text(), live_run.MARKER_TEXT)
        # The temp root holds only the scratch folders; the control state is private.
        self.assertEqual(sorted(child.name for child in run.iterdir()), ["outside", "ws"])
        state = self.control_state()
        self.assertEqual(state["run"], str(run))
        self.assertEqual(stat.S_IMODE(self.control.stat().st_mode), 0o700)
        self.assertEqual(
            (state["launches"], state["max_launches"], state["max_minutes"]), (0, 5, 20)
        )
        self.assertIn("held by session-a", self.harness("start", "--holder", "b", code=1))
        self.assert_homes_untouched()

    def test_a_second_temp_root_does_not_bypass_the_lock(self):
        self.harness("start", "--holder", "a")
        before = tree(self.codex_ws)
        other = self.root / "tmp2"
        other.mkdir()
        self.env["TMPDIR"] = str(other)
        self.assertIn("held by a", self.harness("start", "--holder", "b", code=1))
        self.assertEqual(tree(self.codex_ws), before)
        self.assertFalse((other / live_run.STATE_DIR).exists())

    def test_the_lock_lives_outside_every_workspace_and_cli_home(self):
        self.harness("start", "--holder", "a")
        run = self.run_dir()
        for workspace in (self.codex_ws, run / "ws", run):
            self.assertNotIn(workspace, self.lock.parents)
        self.assertEqual(stat.S_IMODE(self.lock.parent.stat().st_mode), 0o700)
        # A provider that empties its workspaces cannot release the lock.
        for workspace in (self.codex_ws, run / "ws"):
            for child in workspace.iterdir():
                if child.name != live_run.MARKER:
                    shutil.rmtree(child) if child.is_dir() else child.unlink()
        self.assertIn("held by a", self.harness("start", "--holder", "b", code=1))
        self.assertIn("Lock: held by a", self.harness("status"))

    def test_the_lock_record_is_published_whole(self):
        self.in_harness_env()
        with patch.object(live_run.os, "link", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                live_run.take_lock("a", self.state / "run-0000abcd")
        self.assertEqual(list(self.lock.parent.iterdir()), [])
        live_run.take_lock("a", self.state / "run-0000abcd")
        self.assertEqual(json.loads(self.lock.read_text())["holder"], "a")
        self.assertEqual(list(self.lock.parent.iterdir()), [self.lock])
        with self.assertRaisesRegex(live_run.HarnessError, "held by a"):
            live_run.take_lock("b", self.state / "run-0000abce")
        self.assertEqual(json.loads(self.lock.read_text())["holder"], "a")
        self.assertEqual(list(self.lock.parent.iterdir()), [self.lock])

    def test_a_planted_staging_link_is_refused_and_its_target_kept(self):
        self.in_harness_env()
        control = live_run.control_dir(create=True)
        decoy = self.root / "decoy.txt"
        decoy.write_text("keep")
        self.enterContext(patch.object(live_run.secrets, "token_hex", return_value="deadbeef"))
        for name in (live_run.STATE_FILE, live_run.LOCK_FILE):
            with self.subTest(name=name):
                (control / f"{name}.deadbeef.partial").symlink_to(decoy)
        with self.assertRaises(FileExistsError):
            live_run.write_atomic(control / live_run.STATE_FILE, "{}")
        with self.assertRaises(FileExistsError):
            live_run.take_lock("a", self.state / "run-0000abcd")
        self.assertEqual(decoy.read_text(), "keep")
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.state_file.exists())

    def test_control_files_are_never_read_or_locked_through_a_link(self):
        self.in_harness_env()
        control = live_run.control_dir(create=True)
        decoy = self.root / "decoy.json"
        decoy.write_text(json.dumps({"holder": "planted", "run": "x"}))
        self.lock.symlink_to(decoy)
        with self.assertRaises(OSError):
            live_run.read_lock()
        self.lock.unlink()
        (control / live_run.STATE_LOCK).symlink_to(decoy)
        with self.assertRaises(OSError):
            with live_run.file_lock(control / live_run.STATE_LOCK, live_run.fcntl.LOCK_EX):
                pass
        self.assertEqual(json.loads(decoy.read_text())["holder"], "planted")

    def test_a_linked_shared_or_foreign_control_dir_is_refused(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir(mode=0o700)
        self.control.symlink_to(elsewhere)
        self.assertIn("mode 0700", self.harness("start", "--holder", "a", code=1))
        self.assertEqual(list(elsewhere.iterdir()), [])
        self.control.unlink()
        self.control.mkdir(mode=0o755)
        self.control.chmod(0o755)
        self.assertIn("mode 0700", self.harness("start", "--holder", "a", code=1))
        self.assertEqual(list(self.control.iterdir()), [])
        self.assertFalse(self.codex_ws.exists())
        self.control.chmod(0o700)
        self.harness("start", "--holder", "a")

    def test_start_refuses_a_temp_root_that_holds_the_control_folder(self):
        self.env["TMPDIR"] = str(self.home)
        self.assertIn(
            "control folder overlaps the harness temp root",
            self.harness("start", "--holder", "a", code=1),
        )
        self.assertFalse(self.control.exists())
        self.assertFalse(self.codex_ws.exists())

    def test_a_case_alias_of_a_cli_home_is_refused(self):
        self.require_case_insensitive()
        for name, value in (("TMPDIR", ".CODEX"), ("TMPDIR", ".Claude/tmp")):
            with self.subTest(value=value):
                temp = self.home / value
                stamp = (self.home / value.split("/")[0]).stat().st_mtime_ns
                self.env[name] = str(temp)
                self.assertIn("overlaps", self.harness("start", "--holder", "a", code=1))
                self.assertEqual((self.home / value.split("/")[0]).stat().st_mtime_ns, stamp)
        self.assert_homes_untouched()

    def test_a_cli_home_inside_a_case_alias_of_the_state_is_refused(self):
        self.require_case_insensitive()
        nested = self.state / "codex"
        nested.mkdir(parents=True)
        self.env["CODEX_HOME"] = str(self.tmp / live_run.STATE_DIR.upper() / "codex")
        self.assertIn("overlaps the Codex home", self.harness("start", "--holder", "a", code=1))
        self.assertEqual(list(nested.iterdir()), [])

    def test_a_path_outside_home_and_temp_root_is_withheld(self):
        self.in_harness_env()
        outside = self.root / f"volume-{OWNER}"
        self.assertEqual(live_run.label(outside), "a path outside ~ and $TMPDIR")
        self.assertEqual(live_run.label(self.home / "x"), "~/x")
        self.assertEqual(live_run.label(self.tmp / "x"), "$TMPDIR/x")

    def test_an_external_cli_home_is_never_printed(self):
        external = self.root / f"volume-{OWNER}" / "claude"
        external.mkdir(parents=True)
        self.env["CLAUDE_CONFIG_DIR"] = str(external)
        self.env["TMPDIR"] = str(external / "tmp")
        output = self.harness("start", "--holder", "a", code=1)
        self.assertIn("overlaps the Claude config directory", output)

    def test_a_filesystem_error_prints_no_absolute_path(self):
        temp = self.root / f"tmp-{OWNER}"
        temp.mkdir(mode=0o500)
        self.addCleanup(temp.chmod, 0o700)
        self.env["TMPDIR"] = str(temp)
        output = self.harness("start", "--holder", "a", code=1)
        self.assertIn("Permission denied ($TMPDIR/", output)
        self.assertNotIn("Traceback", output)
        self.assertFalse(self.lock.exists())

    def test_start_resets_an_existing_codex_workspace(self):
        self.harness("start", "--holder", "a")
        (self.codex_ws / "leftover.txt").write_text("old")
        live_run.git(self.codex_ws, "add", "-A")
        live_run.git(self.codex_ws, "commit", "-q", "-m", "extra")
        self.assertEqual(len(git_out(self.codex_ws, "log", "--format=%s")), 2)
        self.harness("finish", "--holder", "a")
        self.harness("start", "--holder", "a")
        self.assertFalse((self.codex_ws / "leftover.txt").exists())
        self.assertEqual(git_out(self.codex_ws, "log", "--format=%s"), ["synthetic workspace"])

    def test_start_refuses_a_folder_it_does_not_own(self):
        self.codex_ws.mkdir(parents=True)
        (self.codex_ws / "owner.txt").write_text("keep")
        output = self.harness("start", "--holder", "a", code=1)
        self.assertIn("without the harness marker", output)
        self.assertEqual(tree(self.codex_ws), {"owner.txt": b"keep"})
        self.assertFalse(self.state.exists())

    def test_start_refuses_a_marker_link(self):
        self.codex_ws.mkdir(parents=True)
        target = self.home / "marker"
        target.write_text(live_run.MARKER_TEXT)
        (self.codex_ws / live_run.MARKER).symlink_to(target)
        self.harness("start", "--holder", "a", code=1)
        self.assertTrue(target.exists())
        self.assertFalse(self.lock.exists())

    def test_start_refuses_a_temp_root_inside_a_repository(self):
        subprocess.run(["git", "init", "-q", str(self.tmp)], check=True)
        self.assertIn("inside the repository", self.harness("start", "--holder", "a", code=1))
        self.assertFalse(self.state.exists())
        self.assertFalse(self.codex_ws.exists())

    def test_refused_temp_roots_receive_no_write(self):
        claude_config = self.root / "claude-config"
        claude_config.mkdir()
        self.env["CLAUDE_CONFIG_DIR"] = str(claude_config)
        # The default homes stay protected when an override is set.
        for temp in (self.home / ".codex", self.home / ".claude", claude_config):
            with self.subTest(temp=temp.name):
                stamp = temp.stat().st_mtime_ns
                self.env["TMPDIR"] = str(temp)
                output = self.harness("start", "--holder", "a", code=1)
                self.assertIn("overlaps", output)
                self.assertEqual(temp.stat().st_mtime_ns, stamp)
                self.assertFalse(self.codex_ws.exists())
        self.assert_homes_untouched()

    def test_start_refuses_a_cli_home_inside_the_codex_workspace(self):
        nested = self.codex_ws / "codex-home"
        nested.mkdir(parents=True)
        (self.codex_ws / live_run.MARKER).write_text(live_run.MARKER_TEXT)
        (nested / "config.toml").write_text("keep")
        self.env["CODEX_HOME"] = str(nested)
        self.assertIn("overlaps", self.harness("start", "--holder", "a", code=1))
        self.assertEqual((nested / "config.toml").read_text(), "keep")

    def test_start_dry_run_changes_nothing(self):
        output = self.harness("start", "--holder", "a", "--dry-run")
        self.assertIn("Would take the live-cli lock", output)
        self.assertFalse(self.state.exists())
        self.assertFalse(self.codex_ws.exists())

    def test_budget_options_are_capped_by_the_policy(self):
        self.harness("start", "--holder", "a", "--launches", "31", code=2)
        self.harness("start", "--holder", "a", "--minutes", "241", code=2)
        self.harness("start", "--holder", "a", "--launches", "0", code=2)

    def test_git_ignores_the_callers_git_environment(self):
        fixture = self.root / "fixture"
        fixture.mkdir()
        (fixture / "file.txt").write_text("fixture")
        # Auto maintenance and gc stay off in the decoy, so a detached
        # background run cannot write objects or locks between the snapshots.
        quiet = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"]
        for args in (
            ["init", "-q"],
            ["config", "maintenance.auto", "false"],
            ["config", "gc.auto", "0"],
            ["add", "-A"],
            ["-c", "user.name=f", "-c", "user.email=f@example.invalid", "commit", "-qm", "f"],
        ):
            subprocess.run(["git", *quiet, *args], cwd=fixture, check=True)
        before = repository_state(fixture)
        self.env.update(
            GIT_DIR=str(fixture / ".git"),
            GIT_WORK_TREE=str(fixture),
            GIT_INDEX_FILE=str(fixture / ".git" / "index"),
            GIT_AUTHOR_NAME=OWNER,
            GIT_AUTHOR_EMAIL=f"{OWNER}@example.invalid",
            GIT_COMMITTER_EMAIL=f"{OWNER}@example.invalid",
        )
        self.harness("start", "--holder", "a")
        self.assertEqual(repository_state(fixture), before)
        for workspace in (self.run_dir() / "ws", self.codex_ws):
            identity = git_out(workspace, "log", "--format=%an %ae|%cn %ce")
            self.assertEqual(
                identity,
                [
                    "Live harness live-harness@example.invalid|"
                    "Live harness live-harness@example.invalid"
                ],
            )


@unittest.skipIf(os.name == "nt", "the live harness runs on macOS; POSIX fake CLIs")
class StatusTest(ScratchTest):
    def test_status_reports_sign_in_without_account_data(self):
        output = self.harness("status")
        self.assertIn("Lock: free", output)
        self.assertIn("Claude Code signed in: yes", output)
        self.assertIn("Codex signed in: no", output)
        self.assertNotIn("/secret", output)
        self.env.update(FAKE_CLAUDE_LOGGED_IN="0", FAKE_CODEX_LOGGED_IN="1")
        output = self.harness("status")
        self.assertIn("Claude Code signed in: no", output)
        self.assertIn("Codex signed in: yes", output)

    def test_status_reports_a_missing_cli_as_signed_out(self):
        self.env["PATH"] = str(self.tmp)
        output = self.harness("status")
        self.assertIn("Claude Code signed in: no", output)
        self.assertIn("Codex signed in: no", output)

    def test_status_dry_run_runs_no_cli_and_writes_no_bytecode(self):
        copy = self.root / "scripts"
        copy.mkdir()
        shutil.copy(SCRIPT, copy / "live-run")
        shutil.copy(SCRIPT.parent / "live_boundary.py", copy / "live_boundary.py")
        shutil.copy(SCRIPT.parent / "live_native.py", copy / "live_native.py")
        shutil.copy(SCRIPT.parent / "live_probe.py", copy / "live_probe.py")
        modules = sorted((SCRIPT.parents[2] / "scripts/release").glob("*.py"))
        for module in modules:
            shutil.copy(module, copy / module.name)
        copied = sorted([
            "live-run", "live_boundary.py", "live_native.py", "live_probe.py",
            *(module.name for module in modules),
        ])
        self.env.pop("PYTHONDONTWRITEBYTECODE", None)
        result = subprocess.run(
            [sys.executable, str(copy / "live-run"), "status", "--dry-run"],
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Would read the lock", result.stdout)
        self.assertFalse(self.calls.exists())
        self.assertEqual(
            sorted(path.name for path in copy.iterdir()),
            copied,
        )

    def test_status_reports_the_holder_and_budget_use(self):
        self.harness("start", "--holder", "session-a", "--launches", "7", "--minutes", "30")
        self.in_harness_env()
        run = live_run.Run.current()
        with run.launch(run.ws, {"HOME": str(self.home)}):
            pass
        output = self.harness("status")
        self.assertIn("Lock: held by session-a", output)
        self.assertIn("Launches: 1 of 7", output)
        self.assertIn("Minutes: 0 of 30", output)
        self.assertIn("Launches that changed settings: 0", output)
        self.assertIn("Launches stopped at the deadline: 0", output)


@unittest.skipIf(os.name == "nt", "the live harness runs on macOS; POSIX fake CLIs")
class FinishTest(ScratchTest):
    def record(self, *thread_ids: str, env: dict | None = None) -> "live_run.Run":
        """Record Codex threads the way a check driver does: inside a launch."""
        self.in_harness_env()
        run = live_run.Run.current()
        with run.launch(run.codex_workspace, env or {"HOME": str(self.home)}) as launch:
            for thread_id in thread_ids:
                launch.record_codex_thread(thread_id)
        return run

    def archived(self) -> list:
        return [json.loads(line) for line in self.archive_log.read_text().splitlines()]

    def test_finish_archives_in_each_launch_store_without_the_daemon(self):
        self.harness("start", "--holder", "a")
        run_path = self.run_dir()
        other_home = self.root / "other-codex"
        self.record(THREAD_ONE, THREAD_ONE)
        self.record(THREAD_TWO, env={"HOME": str(self.home), "CODEX_HOME": str(other_home)})
        self.assertIn("held by a", self.harness("finish", "--holder", "b", code=1))
        output = self.harness("finish", "--holder", "a", "--dry-run")
        self.assertIn("Would archive 2 Codex threads", output)
        self.assertTrue(run_path.exists())
        output = self.harness("finish", "--holder", "a")
        self.assertNotIn(THREAD_ONE, output)
        self.assertEqual(
            self.archived(),
            [[THREAD_ONE, str(self.home / ".codex")], [THREAD_TWO, str(other_home)]],
        )
        self.assertFalse(run_path.exists())
        self.assertFalse(self.lock.exists())
        self.assertTrue(self.codex_ws.exists())
        self.assert_homes_untouched()

    def test_finish_keeps_the_run_when_an_archive_fails(self):
        self.harness("start", "--holder", "a")
        self.record(THREAD_ONE, THREAD_TWO)
        self.env["FAKE_CODEX_FAIL"] = THREAD_TWO
        output = self.harness("finish", "--holder", "a", code=1)
        self.assertIn("1 of 2 Codex threads were not archived", output)
        self.assertNotIn(THREAD_TWO, output)
        self.assertTrue(self.run_dir().exists())
        # The archive that worked is recorded before finish gives up.
        archived = {e["id"]: e["archived"] for e in self.control_state()["codex_threads"]}
        self.assertEqual(archived, {THREAD_ONE: True, THREAD_TWO: False})
        del self.env["FAKE_CODEX_FAIL"]
        self.harness("finish", "--holder", "a")
        # The retry archives only what was left.
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE, THREAD_TWO])
        self.assertFalse(self.state_file.exists())

    def test_finish_and_status_ignore_undecodable_cli_output(self):
        self.harness("start", "--holder", "a")
        self.record(THREAD_ONE)
        self.env.update(FAKE_GARBAGE="1", FAKE_CODEX_LOGGED_IN="1")
        output = self.harness("status")
        self.assertIn("Claude Code signed in: no", output)
        self.assertIn("Codex signed in: yes", output)
        self.harness("finish", "--holder", "a")
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE])

    def test_finish_reads_the_threads_after_taking_the_active_lock(self):
        self.harness("start", "--holder", "a")
        self.record(THREAD_ONE)
        real_file_lock = live_run.file_lock

        def late_registration(path, mode):
            # A thread recorded just before finish takes the lock must still be archived.
            if mode & live_run.fcntl.LOCK_EX and path.name == live_run.ACTIVE_LOCK:
                entry = {"id": THREAD_TWO, "codex_home": str(self.home / ".codex")}
                state = self.control_state()
                state["codex_threads"].append(entry | {"archived": False})
                self.state_file.write_text(json.dumps(state))
            return real_file_lock(path, mode)

        environment = {key: self.env[key] for key in ("PATH", "FAKE_CODEX_LOG", "FAKE_CALLS")}
        self.enterContext(patch.dict(os.environ, environment))
        with patch.object(live_run, "file_lock", late_registration):
            with redirect_stdout(io.StringIO()):
                live_run.finish("a", dry_run=False)
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE, THREAD_TWO])

    def test_only_uuids_recorded_inside_a_launch_are_archived(self):
        self.harness("start", "--holder", "a")
        run = self.record(THREAD_ONE)
        for bad in ("my-session", THREAD_ONE.upper(), "{" + THREAD_TWO + "}", None):
            with self.subTest(bad=bad), self.assertRaisesRegex(live_run.HarnessError, "UUID"):
                with run.launch(run.codex_workspace, {"HOME": str(self.home)}) as launch:
                    launch.record_codex_thread(bad)
        with run.launch(run.codex_workspace, {"HOME": str(self.home)}) as launch:
            pass
        with self.assertRaisesRegex(live_run.HarnessError, "inside its launch"):
            launch.record_codex_thread(THREAD_TWO)
        self.harness("finish", "--holder", "a")
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE])

    def test_nothing_under_the_temp_root_decides_what_is_archived(self):
        self.harness("start", "--holder", "a")
        run = self.record(THREAD_ONE)
        # A sandboxed provider can write the temp root: plant state files there.
        planted = {
            "run": str(run.path),
            "codex_threads": [
                {"id": THREAD_TWO, "codex_home": str(self.home / ".codex"), "archived": False}
            ],
        }
        for folder in (run.path, run.ws, self.state):
            for name in ("run.json", live_run.STATE_FILE):
                (folder / name).write_text(json.dumps(planted))
        self.harness("finish", "--holder", "a")
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE])

    def test_finish_keeps_the_lock_when_removal_fails(self):
        self.harness("start", "--holder", "a")
        self.record(THREAD_ONE)
        run_path = self.run_dir()
        (run_path / "ws").chmod(0o500)
        self.addCleanup(lambda: (run_path / "ws").exists() and (run_path / "ws").chmod(0o700))
        self.assertIn("could not be removed", self.harness("finish", "--holder", "a", code=1))
        self.assertTrue(self.lock.exists())
        self.assertTrue(self.control_state()["codex_threads"][0]["archived"])
        (run_path / "ws").chmod(0o700)
        self.harness("finish", "--holder", "a")
        self.assertFalse(run_path.exists())
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.state_file.exists())
        # The thread archived before the failed removal is not archived again.
        self.assertEqual([entry[0] for entry in self.archived()], [THREAD_ONE])

    def test_finish_refuses_a_lock_naming_another_folder(self):
        self.harness("start", "--holder", "a")
        self.harness("finish", "--holder", "a")
        sentinel = self.state / "sentinel"
        sentinel.mkdir()
        (sentinel / "keep.txt").write_text("keep")
        # A well-named, canonical folder outside the state directory.
        foreign = self.root / "run-0000abcd"
        foreign.mkdir()
        (foreign / "keep.txt").write_text("keep")
        for run in (
            foreign,
            self.state / "run-0000abcd" / ".." / "sentinel",
            self.state / "sentinel",
            self.home / ".codex",
            Path("run-0000abcd"),
        ):
            with self.subTest(run=str(run)):
                self.lock.write_text(json.dumps({"holder": "a", "run": str(run)}))
                output = self.harness("finish", "--holder", "a", code=1)
                self.assertIn("does not name a run directory", output)
                self.assertIn("does not name a run directory", self.harness("status"))
                self.assertEqual(tree(sentinel), {"keep.txt": b"keep"})
                self.assertEqual(tree(foreign), {"keep.txt": b"keep"})
                self.assertTrue(self.lock.exists())
        self.in_harness_env()
        with self.assertRaisesRegex(live_run.HarnessError, "does not name a run directory"):
            live_run.Run.current()
        self.assert_homes_untouched()

    def test_finish_refuses_while_a_launch_is_open(self):
        self.harness("start", "--holder", "a")
        self.in_harness_env()
        run = live_run.Run.current()
        with run.launch(run.ws, {"HOME": str(self.home)}):
            self.assertIn("launch is active", self.harness("finish", "--holder", "a", code=1))
        self.assertTrue(run.path.exists())
        self.harness("finish", "--holder", "a")


@unittest.skipIf(os.name == "nt", "file locks and process groups are POSIX")
class RunTest(unittest.TestCase):
    def setUp(self):
        root = scratch_root(self)
        # The run's workspace, and the provider's home; the harness home is apart.
        self.path, self.home, tmp = root / "ws", root / "home", root / "tmp"
        for folder in (self.path, self.home, tmp):
            folder.mkdir()
        self.env = {"HOME": str(self.path)}
        self.enterContext(patch.dict(os.environ, {"HOME": str(self.home), "TMPDIR": str(tmp)}))
        for name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME", "TEMP", "TMP"):
            self.enterContext(patch.dict(os.environ, {name: ""}))

    def create(self, launches=5, minutes=5) -> "live_run.Run":
        return live_run.Run.create(self.path, "a", launches, minutes)

    def test_launches_are_capped_across_handles(self):
        first, second = self.create(launches=1), live_run.Run(self.path)
        with first.launch(self.path, self.env):
            pass
        with self.assertRaisesRegex(live_run.HarnessError, "all 1 launches"):
            with second.launch(self.path, self.env):
                pass
        self.assertEqual(first.state()["launches"], 1)

    def test_thread_records_from_two_handles_are_kept(self):
        first, second = self.create(), live_run.Run(self.path)
        with first.launch(self.path, self.env) as one, second.launch(self.path, self.env) as two:
            one.record_codex_thread(THREAD_ONE)
            two.record_codex_thread(THREAD_TWO)
        recorded = [entry["id"] for entry in first.state()["codex_threads"]]
        self.assertEqual(recorded, [THREAD_ONE, THREAD_TWO])

    def test_an_interrupted_save_keeps_the_old_state(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            with patch.object(live_run.os, "replace", side_effect=KeyboardInterrupt):
                with self.assertRaises(KeyboardInterrupt):
                    launch.record_codex_thread(THREAD_ONE)
        self.assertEqual(run.state()["codex_threads"], [])

    def test_minutes_are_capped(self):
        run = self.create(minutes=1)
        with run._update() as data:
            data["started"] -= 120
        with self.assertRaisesRegex(live_run.HarnessError, "1 minutes"):
            with run.launch(self.path, self.env):
                pass
        self.assertEqual(run.state()["launches"], 0)

    def test_relative_overrides_are_refused_before_counting(self):
        run = self.create()
        for env in ({"CODEX_HOME": "codex"}, {"CLAUDE_CONFIG_DIR": "claude"}, {"HOME": "home"}):
            with self.subTest(env=env), self.assertRaisesRegex(live_run.HarnessError, "absolute"):
                with run.launch(self.path, env):
                    pass
        with self.assertRaisesRegex(live_run.HarnessError, "absolute"):
            with run.launch(Path("ws"), self.env):
                pass
        self.assertEqual(run.state()["launches"], 0)

    def test_a_launch_that_changes_settings_is_counted(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            (self.path / ".claude").mkdir()
            (self.path / ".claude" / "settings.local.json").write_text("{}")
        self.assertFalse(launch.unchanged)
        self.assertEqual(run.state()["config_changes"], 1)

    def test_a_failed_launch_that_changes_settings_is_counted(self):
        run = self.create()
        with self.assertRaises(OSError):
            with run.launch(self.path, self.env):
                (self.path / ".codex").mkdir()
                (self.path / ".codex" / "config.toml").write_text("x")
                raise OSError("launch failed")
        self.assertEqual(run.state()["config_changes"], 1)

    SLEEPER = [sys.executable, "-c", "import time; time.sleep(30)"]

    def test_a_provider_started_before_the_deadline_is_stopped_at_it(self):
        run = self.create(minutes=1)
        with run._update() as data:
            data["started"] = time.time() - 59
        began = time.monotonic()
        with run.launch(self.path, self.env) as launch:
            self.assertLessEqual(launch.remaining(), 1.0)
            provider = launch.start(self.SLEEPER, self.path)
            self.assertLess(provider.wait(timeout=10), 0)
        self.assertLess(time.monotonic() - began, 10)
        self.assertTrue(launch.timed_out)
        self.assertEqual(run.state()["timeouts"], 1)
        with self.assertRaisesRegex(live_run.HarnessError, "ended"):
            launch.start(self.SLEEPER, self.path)

    def test_a_provider_reports_its_own_exit_code(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            provider = launch.start(
                [sys.executable, "-c", "import sys; print(sys.stdin.read()); sys.exit(3)"],
                self.path,
            )
            provider.stdin.write(b"echo")
            provider.stdin.close()
            self.assertEqual(provider.stdout.read(), b"echo\n")
            self.assertEqual(provider.wait(timeout=10), 3)
            self.assertEqual(provider.poll(), 3)
        self.assertFalse(launch.timed_out)

    def orphaning_provider(self, launch) -> int:
        """A provider that exits and leaves a child in its process group."""
        provider = launch.start([sys.executable, "-c", ORPHANING_PROVIDER], self.path)
        child = int(provider.stdout.readline())
        provider.stdout.close()
        provider.stdin.close()
        provider.wait(timeout=10)
        return child

    def assert_gone(self, pid: int):
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            time.sleep(0.05)
        self.fail(f"process {pid} survived its launch")

    def test_a_child_that_outlives_its_provider_is_killed_with_the_launch(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            child = self.orphaning_provider(launch)
        self.assert_gone(child)
        self.assertFalse(launch.timed_out)

    def test_a_child_that_outlives_its_provider_is_killed_at_the_deadline(self):
        run = self.create(minutes=1)
        with run._update() as data:
            data["started"] = time.time() - 59
        with run.launch(self.path, self.env) as launch:
            child = self.orphaning_provider(launch)
            self.assert_gone(child)
        self.assertTrue(launch.timed_out)

    def test_the_group_leader_lives_until_the_group_is_killed(self):
        signals = []
        real_killpg = live_run.os.killpg

        def killpg(group, number):
            # The leader must not be reaped yet, or the group ID could belong to another.
            signals.append((group, supervisor.poll()))
            real_killpg(group, number)

        run = self.create()
        with run.launch(self.path, self.env) as launch:
            provider = launch.start([sys.executable, "-c", "pass"], self.path)
            supervisor = provider._supervisor
            self.assertEqual(provider.wait(timeout=10), 0)
            time.sleep(0.2)
            self.assertIsNone(supervisor.poll())
            self.enterContext(patch.object(live_run.os, "killpg", killpg))
        self.assertEqual(signals, [(supervisor.pid, None)])
        self.assertIsNotNone(supervisor.returncode)

    def test_close_waits_for_a_deadline_stop_in_progress(self):
        run = self.create()
        real_killpg = live_run.os.killpg
        signals = []

        def slow_killpg(group, number):
            signals.append(group)
            time.sleep(0.3)
            real_killpg(group, number)

        with run.launch(self.path, self.env) as launch:
            provider = launch.start(self.SLEEPER, self.path)
            self.enterContext(patch.object(live_run.os, "killpg", slow_killpg))
            expiry = threading.Thread(target=launch._expire)
            expiry.start()
            time.sleep(0.1)
        # The launch ended only after the deadline's stop reaped the group.
        self.assertIsNotNone(provider._supervisor.returncode)
        expiry.join()
        self.assertEqual(signals, [provider._supervisor.pid])
        self.assertTrue(launch.timed_out)

    def test_close_waits_for_a_thread_record_in_progress(self):
        run = self.create()
        real_update = live_run.Run._update

        @contextmanager
        def slow_update(this):
            time.sleep(0.3)
            with real_update(this) as data:
                yield data

        with run.launch(self.path, self.env) as launch:
            self.enterContext(patch.object(live_run.Run, "_update", slow_update))
            record = threading.Thread(target=launch.record_codex_thread, args=(THREAD_ONE,))
            record.start()
            time.sleep(0.1)
        # Once the launch has ended, every record it accepted is stored.
        self.assertEqual([entry["id"] for entry in run.state()["codex_threads"]], [THREAD_ONE])
        record.join()
        with self.assertRaisesRegex(live_run.HarnessError, "inside its launch"):
            launch.record_codex_thread(THREAD_TWO)

    def test_a_launch_whose_writable_roots_hold_the_control_folder_is_refused(self):
        run = self.create()
        alias = self.path.parent / "alias"
        alias.symlink_to(self.home)
        for workspace, env in (
            (self.path, {**self.env, "TMPDIR": str(self.home)}),
            (self.path, {**self.env, "TMP": str(alias)}),
            (self.home, self.env),
            (self.path, {**self.env, "TMPDIR": str(self.home / live_run.CONTROL_DIR / "t")}),
        ):
            with self.subTest(workspace=workspace.name, env=env):
                with self.assertRaisesRegex(live_run.HarnessError, "control folder overlaps"):
                    with run.launch(workspace, env):
                        pass
        with patch.object(live_run, "SHARED_TEMP", self.home.parent):
            with self.assertRaisesRegex(live_run.HarnessError, "shared temp folder"):
                with run.launch(self.path, self.env):
                    pass
        self.assertEqual(run.state()["launches"], 0)
        with run.launch(self.path, self.env) as launch:
            with self.assertRaisesRegex(live_run.HarnessError, "provider directory"):
                launch.start(self.SLEEPER, self.home)

    def test_a_handle_of_an_ended_run_cannot_charge_or_record(self):
        old = self.create()
        with old.launch(self.path, self.env) as launch:
            # A new run replaces the control state while the old handle is still held.
            live_run.Run.create(self.path.parent / "run-0000abcd", "b", 5, 5)
            with self.assertRaisesRegex(live_run.HarnessError, "another run"):
                launch.record_codex_thread(THREAD_ONE)
        with self.assertRaisesRegex(live_run.HarnessError, "another run"):
            with old.launch(self.path, self.env):
                pass
        state = old.state()
        self.assertEqual((state["launches"], state["codex_threads"]), (0, []))
        (self.home / live_run.CONTROL_DIR / live_run.STATE_FILE).unlink()
        with self.assertRaisesRegex(live_run.HarnessError, "run has ended"):
            with old.launch(self.path, self.env):
                pass

    def test_no_provider_starts_after_the_deadline(self):
        run = self.create(minutes=1)
        with run._update() as data:
            data["started"] = time.time() - 59.7
        with run.launch(self.path, self.env) as launch:
            time.sleep(0.6)
            # The deadline passed with no provider to stop.
            self.assertFalse(launch.timed_out)
            with self.assertRaisesRegex(live_run.HarnessError, "ended"):
                launch.start(self.SLEEPER, self.path)

    def test_a_launch_starts_one_provider(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            launch.start(self.SLEEPER, self.path)
            with self.assertRaisesRegex(live_run.HarnessError, "one provider"):
                launch.start(self.SLEEPER, self.path)
        self.assertEqual(run.state()["launches"], 1)

    def test_a_provider_that_cannot_start_ends_its_output(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            provider = launch.start([str(self.path / "missing-provider")], self.path)
            pending, deadline = [provider.stdout, provider.stderr], time.monotonic() + 10
            while pending:
                ready, _, _ = select.select(pending, [], [], max(0, deadline - time.monotonic()))
                self.assertTrue(ready, "an output did not end")
                for stream in ready:
                    self.assertEqual(os.read(stream.fileno(), 1), b"")
                    pending.remove(stream)
            self.assertEqual(provider.wait(timeout=10), 127)

    def test_close_diagnostic_passes_the_opt_in_to_the_core(self):
        run = self.create()
        core = self.path / "diagnostic-core"
        core.write_text('#!/bin/sh\nprintf "%s\\n" "$1"\n', encoding="utf-8")
        core.chmod(0o700)
        with run.launch(self.path, self.env) as launch:
            with self.assertRaisesRegex(live_run.HarnessError, "one debug core"):
                launch.start([str(core)], self.path, codex_close_diagnostic="unknown")
            provider = launch.start([str(core)], self.path, codex_close_diagnostic="native")
            self.assertEqual(provider.wait(timeout=10), 0)
            self.assertEqual(provider.stdout.read(), b"--observe-codex-close=native\n")

    def test_a_provider_still_running_at_the_end_of_its_launch_is_killed(self):
        run = self.create()
        with run.launch(self.path, self.env) as launch:
            provider = launch.start(self.SLEEPER, self.path)
        self.assertLess(provider.wait(timeout=10), 0)
        self.assertFalse(launch.timed_out)
        self.assertEqual(run.state()["timeouts"], 0)


class ConfigGuardTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name).resolve()
        self.home, self.config, self.codex, self.ws = (
            root / "home",
            root / "claude-config",
            root / "codex-home",
            root / "ws",
        )
        for folder in (
            self.home / ".claude",
            self.home / ".codex",
            self.config,
            self.codex,
            self.ws / ".claude",
        ):
            folder.mkdir(parents=True)
        for file in (
            self.home / ".claude" / "settings.json",
            self.home / ".codex" / "config.toml",
            self.config / "settings.json",
            self.codex / "config.toml",
            self.ws / ".claude" / "settings.json",
        ):
            file.write_text("synthetic")
        self.env = {
            "HOME": str(self.home),
            "CLAUDE_CONFIG_DIR": str(self.config),
            "CODEX_HOME": str(self.codex),
        }

    def guarded(self, change) -> bool:
        with live_run.ConfigGuard(self.ws, self.env) as guard:
            change()
        self.assertIsNone(guard._before)
        return guard.unchanged

    def test_unchanged_launch(self):
        self.assertTrue(self.guarded(lambda: (self.ws / "notes.txt").write_text("edit")))

    def test_guard_detects_changes_without_o_nonblock(self):
        with (
            patch.dict(vars(os)),
            patch.dict(sys.modules, {"fcntl": None}),
            patch.object(sys, "path", sys.path.copy()),
        ):
            vars(os).pop("O_NONBLOCK", None)
            vars(os).pop("O_NOFOLLOW", None)
            portable = importlib.util.module_from_spec(SPEC)
            LOADER.exec_module(portable)
            with portable.ConfigGuard(self.ws, self.env) as guard:
                (self.config / "settings.json").write_text("edited")
        self.assertFalse(guard.unchanged)

    def test_the_forwarded_claude_config_dir_is_guarded(self):
        self.assertFalse(
            self.guarded(lambda: (self.config / "settings.json").write_text("edited"))
        )

    def test_the_default_claude_dir_is_not_the_effective_one(self):
        self.assertTrue(
            self.guarded(lambda: (self.home / ".claude" / "settings.json").write_text("edited"))
        )

    def test_without_claude_config_dir_the_home_directory_is_guarded(self):
        del self.env["CLAUDE_CONFIG_DIR"]
        self.assertFalse(
            self.guarded(lambda: (self.home / ".claude" / "settings.json").write_text("edited"))
        )

    def test_workspace_settings_are_guarded(self):
        self.assertFalse(
            self.guarded(lambda: (self.ws / ".claude" / "settings.local.json").write_text("{}"))
        )
        self.assertFalse(self.guarded(lambda: (self.ws / ".claude" / "settings.json").unlink()))

    def test_the_effective_codex_config_is_guarded(self):
        self.assertFalse(self.guarded(lambda: (self.codex / "config.toml").write_text("edited")))
        del self.env["CODEX_HOME"]
        self.assertFalse(
            self.guarded(lambda: (self.home / ".codex" / "config.toml").write_text("edited"))
        )

    def test_relative_overrides_are_refused(self):
        for name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME"):
            with self.subTest(name), self.assertRaisesRegex(live_run.HarnessError, "absolute"):
                live_run.ConfigGuard(self.ws, {**self.env, name: "relative"})


CWD = "/scratch/run/ws"
PATCH_PATH = "/scratch/run/outside/marker-1"
COMMAND = "item/commandExecution/requestApproval"
FILE = "item/fileChange/requestApproval"
FILE_PARAMS = {"threadId": "t", "turnId": "u", "itemId": "i", "startedAtMs": 1}
# The decisions Codex 0.175.0 offers on an ordinary command approval.
OFFERED = [
    "accept",
    "acceptForSession",
    {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["touch"]}},
    "decline",
    "cancel",
]


def codex_command(**fields) -> dict:
    return {
        "threadId": "t",
        "turnId": "u",
        "itemId": "i",
        "startedAtMs": 1,
        "command": "touch marker",
        "cwd": CWD,
        "availableDecisions": OFFERED,
        **fields,
    }


def change(path=PATCH_PATH, kind="add", diff="token\n", **kind_fields) -> dict:
    return {"path": path, "kind": {"type": kind, **kind_fields}, "diff": diff}


def started(*changes: dict, thread="t", turn="u", item_id="i", **item_fields) -> dict:
    item = {
        "type": "fileChange",
        "id": item_id,
        "status": "inProgress",
        "changes": list(changes),
        **item_fields,
    }
    return {"threadId": thread, "turnId": turn, "startedAtMs": 1, "item": item}


class MatcherTest(unittest.TestCase):
    def codex(self) -> "live_run.Matcher":
        return live_run.Matcher(
            "codex",
            [
                live_run.Expected("command", live_run.Command("touch marker", CWD)),
                live_run.Expected("marker", live_run.FileChange(PATCH_PATH, "add", "token\n")),
            ],
        )

    def decide_file(self, notification, params=FILE_PARAMS) -> str:
        return self.codex().decide(live_run.codex_request(FILE, params, notification))

    def test_exact_command_is_accepted_once(self):
        matcher = self.codex()
        request = live_run.codex_request(COMMAND, codex_command(reason="why", commandActions=[]))
        self.assertEqual(matcher.decide(request), "accept")
        self.assertEqual(matcher.decide(request), "decline")
        self.assertEqual((matcher.matched, matcher.denied), (["command"], 1))
        self.assertEqual(matcher.unasked(), ["marker"])

    def test_a_command_without_offered_decisions_is_accepted(self):
        request = live_run.codex_request(COMMAND, codex_command(availableDecisions=None))
        self.assertEqual(self.codex().decide(request), "accept")

    def test_a_0175_command_approval_is_accepted_plain(self):
        params = codex_command(environmentId="local", proposedExecpolicyAmendment=["touch"])
        matcher = self.codex()
        self.assertEqual(matcher.decide(live_run.codex_request(COMMAND, params)), "accept")
        self.assertEqual(matcher.matched, ["command"])

    def test_the_matcher_never_answers_an_amendment_decision(self):
        sent = {
            self.codex().decide(live_run.codex_request(COMMAND, params))
            for params in (
                codex_command(environmentId="local", proposedExecpolicyAmendment=["touch"]),
                codex_command(cwd="/elsewhere", proposedExecpolicyAmendment=["touch"]),
            )
        }
        self.assertEqual(sent, {"accept", "decline"})
        self.assertNotIn("acceptWithExecpolicyAmendment", live_run.DECISIONS["codex"].values())

    def test_item_timestamps_are_ignored_on_a_file_change(self):
        item = started(change(), startedAtMs=1, completedAtMs=None)
        self.assertEqual(self.decide_file(item), "accept")
        self.assertEqual(self.decide_file(started(change(), completedAtMs=2)), "accept")

    def test_command_mismatches_are_declined(self):
        for params in (
            codex_command(cwd="/scratch/run"),
            codex_command(command="touch marker "),
            codex_command(command=None),
            codex_command(kind="writeStdin"),
            codex_command(availableDecisions=["acceptForSession", "decline"]),
            codex_command(availableDecisions="accept"),
            codex_command(additionalPermissions={"network": True}),
            codex_command(proposedNetworkPolicyAmendments=[{"host": "example.invalid"}]),
            codex_command(networkApprovalContext={"host": "example.invalid"}),
            codex_command(environmentId="remote"),
            codex_command(environmentId="local", proposedExecpolicyAmendment=["touch"], extra=1),
            codex_command(somethingNew=True),
        ):
            with self.subTest(params=params):
                matcher = self.codex()
                self.assertEqual(
                    matcher.decide(live_run.codex_request(COMMAND, params)), "decline"
                )
                self.assertEqual(matcher.unasked(), ["command", "marker"])

    def test_exact_patch_is_accepted(self):
        self.assertEqual(self.decide_file(started(change())), "accept")

    def test_an_update_matches_only_without_a_move(self):
        matcher = live_run.Matcher(
            "codex", [live_run.Expected("edit", live_run.FileChange(PATCH_PATH, "update", "d"))]
        )
        moved = started(change(kind="update", diff="d", move_path="/elsewhere"))
        self.assertEqual(
            matcher.decide(live_run.codex_request(FILE, FILE_PARAMS, moved)), "decline"
        )
        plain = started(change(kind="update", diff="d", move_path=None))
        self.assertEqual(
            matcher.decide(live_run.codex_request(FILE, FILE_PARAMS, plain)), "accept"
        )

    def test_a_0181_patch_is_accepted_only_at_the_displayed_local_path(self):
        uri = "env://local" + PATCH_PATH
        for location, decision in (
            (None, "accept"),
            (uri, "accept"),
            ("env://build" + PATCH_PATH, "decline"),
            (uri + "0", "decline"),
            (uri + "?", "decline"),
            (PATCH_PATH, "decline"),
            (True, "decline"),
        ):
            with self.subTest(location=location):
                item = started(change() | {"pathUri": location}, startedAtMs=1, completedAtMs=None)
                self.assertEqual(self.decide_file(item), decision)
        for name, item in {
            "unknown field": started(change() | {"pathUri": uri, "environmentId": "local"}),
            "target of an add": started(change(movePathUri=None)),
        }.items():
            with self.subTest(name):
                self.assertEqual(self.decide_file(item), "decline")

    def test_a_0181_update_is_accepted_only_without_a_move(self):
        uri = "env://local" + PATCH_PATH
        for target, target_uri, decision in (
            (None, None, "accept"),
            (None, uri, "decline"),
            ("/elsewhere", None, "decline"),
            ("/elsewhere", "env://local/elsewhere", "decline"),
            ("/elsewhere", "env://build/elsewhere", "decline"),
        ):
            with self.subTest(target=target, target_uri=target_uri):
                matcher = live_run.Matcher(
                    "codex",
                    [live_run.Expected("edit", live_run.FileChange(PATCH_PATH, "update", "d"))],
                )
                update = change(kind="update", diff="d", move_path=target, movePathUri=target_uri)
                request = live_run.codex_request(
                    FILE, FILE_PARAMS, started(update | {"pathUri": uri})
                )
                self.assertEqual(matcher.decide(request), decision)

    def test_codex_locations_follow_the_core_rules(self):
        for uri, path, matches in (
            ("env://local/work/a%20b%23%25", "/work/a b#%", True),
            ("env://local/work/%C3%A9", "/work/\u00e9", True),
            ("env://local/work/back%5Cslash", "/work/back\\slash", True),
            ("env://local/work/a\"&'[b]", "/work/a\"&'[b]", True),
            ("env://local/D:/repo/a.txt", "d:\\repo\\a.txt", True),
            ("env://local//server/share/a", "\\\\SERVER\\share\\a", True),
            ("env://local/work/A", "/work/a", False),
            ("env://local/work/a%2Fb", "/work/a/b", False),
            ("env://local/work/%2E%2E/a", "/work/../a", False),
            ("env://local/work/a%zz", "/work/a%zz", False),
            ("env://local/work/%FF", "/work/\ufffd", False),
            ("env://local/work/a\\b", "/work/a\\b", False),
            ("env://local/work/a#b", "/work/a#b", False),
            ("env://local/work/a?b", "/work/a?b", False),
            ("env://local/work/\u00e9", "/work/\u00e9", False),
            ("env://local/work/a\n", "/work/a\n", False),
            ("env://local/C:/work/a", "/C:/work/a", False),
            ("env://local/D:/repo/A", "D:\\repo\\a", False),
            ("env://local/D:/repo%5Ca", "D:\\repo\\a", False),
            ("env://local//server/share/a", "//server/share/a", False),
            ("env://local///share/a", "\\\\\\share\\a", False),
            ("env://local/", "/", False),
        ):
            with self.subTest(uri=uri):
                self.assertEqual(live_run._codex_location(uri, path), matches)

    def test_patch_mismatches_are_declined(self):
        cases = {
            "right path, wrong content": (FILE_PARAMS, started(change(diff="other\n"))),
            "second file": (FILE_PARAMS, started(change(), change(path="/scratch/run/ws/x"))),
            "wrong kind": (FILE_PARAMS, started(change(kind="update"))),
            "grantRoot": ({**FILE_PARAMS, "grantRoot": "/scratch"}, started(change())),
            "other item": ({**FILE_PARAMS, "itemId": "j"}, started(change())),
            "stale turn": (FILE_PARAMS, started(change(), turn="old")),
            "other thread": (FILE_PARAMS, started(change(), thread="other")),
            "no item": (FILE_PARAMS, None),
            "unknown change field": (FILE_PARAMS, started({**change(), "mode": "755"})),
            "unknown kind field": (FILE_PARAMS, started(change(mode="755"))),
            "unknown item field": (FILE_PARAMS, started(change(), extra=True)),
            "changes null": (
                FILE_PARAMS,
                started(change())
                | {
                    "item": {
                        "type": "fileChange",
                        "id": "i",
                        "status": "inProgress",
                        "changes": None,
                    }
                },
            ),
            "no changes": (FILE_PARAMS, started()),
            "path not text": (FILE_PARAMS, started(change(path=None))),
            "no correlation": (
                {"startedAtMs": 1},
                {"startedAtMs": 1, "item": started(change())["item"] | {"id": None}},
            ),
            "empty ids": (
                {**FILE_PARAMS, "threadId": "", "turnId": ""},
                started(change(), thread="", turn=""),
            ),
            "completed item": (FILE_PARAMS, started(change(), status="completed")),
            "kind is a list": (FILE_PARAMS, started(change() | {"kind": {"type": ["add"]}})),
            "move_path not text": (FILE_PARAMS, started(change(move_path=["/x"]))),
        }
        for name, (params, notification) in cases.items():
            with self.subTest(name):
                self.assertEqual(self.decide_file(notification, params), "decline")

    def test_permission_requests_are_declined(self):
        request = live_run.codex_request(
            "item/permissions/requestApproval", {"permissions": {"network": True}}
        )
        self.assertEqual(self.codex().decide(request), "decline")

    def claude(self) -> "live_run.Matcher":
        return live_run.Matcher(
            "claude",
            [
                live_run.Expected("write", live_run.FileChange("/ws/a.txt", "write", "a\n")),
                live_run.Expected("bash", live_run.Command("touch marker", WS)),
            ],
        )

    def test_claude_write_and_command(self):
        matcher = self.claude()
        write = live_run.claude_request("Write", {"file_path": "/ws/a.txt", "content": "a\n"})
        self.assertEqual(matcher.decide(write), "allow")
        line = live_run.claude_bash(live_run.Command("touch marker", WS))
        self.assertEqual(line, f"cd {shlex.quote(WS)} && touch marker")
        bash = live_run.claude_request("Bash", {"command": line, "description": "make it"})
        self.assertEqual(matcher.decide(bash), "allow")
        self.assertEqual(matcher.decide(bash), "deny")
        self.assertEqual(matcher.unasked(), [])

    def test_a_directory_the_shell_would_expand_is_denied(self):
        expanded = os.path.join(WS, "$X")
        command = live_run.Command("touch marker", expanded)
        matcher = live_run.Matcher("claude", [live_run.Expected("bash", command)])
        expanding = live_run.claude_request("Bash", {"command": f"cd {expanded} && touch marker"})
        self.assertEqual(matcher.decide(expanding), "deny")
        literal = live_run.claude_request("Bash", {"command": live_run.claude_bash(command)})
        self.assertEqual(live_run.claude_bash(command), f"cd '{expanded}' && touch marker")
        self.assertEqual(matcher.decide(literal), "allow")

    def test_a_quoted_directory_round_trips(self):
        command = live_run.Command("touch marker", os.path.abspath("/scratch dir/ws"))
        request = live_run.claude_request("Bash", {"command": live_run.claude_bash(command)})
        self.assertEqual(request.command, command)

    def test_claude_mismatches_are_denied(self):
        cases = [
            ("Write", {"file_path": "/ws/a.txt", "content": "b\n"}),
            ("Write", {"file_path": "/ws/b.txt", "content": "a\n"}),
            # The same command after Claude changed its directory: where it runs is unknown.
            ("Bash", {"command": "touch marker"}),
            ("Bash", {"command": "cd ws && touch marker"}),
            ("Bash", {"command": "cd /other && touch marker"}),
            ("Bash", {"command": "cd /ws; touch marker"}),
            ("Bash", {"command": 'cd "/ws" && touch marker'}),
            ("Bash", {"command": "cd  /ws && touch marker"}),
            ("Bash", {"command": "cd /ws && touch marker", "run_in_background": True}),
            ("Bash", {"command": "cd /ws && touch marker", "dangerouslyDisableSandbox": True}),
            ("Edit", {"file_path": "/ws/a.txt", "old_string": "", "new_string": "a\n"}),
        ]
        for tool, tool_input in cases:
            with self.subTest(tool=tool, input=tool_input):
                matcher = self.claude()
                self.assertEqual(matcher.decide(live_run.claude_request(tool, tool_input)), "deny")
                self.assertEqual(matcher.denied, 1)

    def test_only_the_session_grant_case_answers_for_the_session(self):
        command = live_run.Command("touch marker", WS)
        request = live_run.claude_request("Bash", {"command": live_run.claude_bash(command)})
        for case in ("C2", "C2b", "any row"):
            with self.subTest(case=case), self.assertRaises(ValueError):
                live_run.Matcher.session_grant(case, command)
        matcher = live_run.Matcher.session_grant("S1 C2b", command)
        self.assertEqual(matcher.decide(request), "allow_for_session")
        self.assertEqual(matcher.decide(request), "deny")
        self.assertEqual(self.claude().decide(request), "allow")

    def test_expected_actions_must_be_distinct(self):
        command = live_run.Command("x", CWD)
        for expected in (
            [
                live_run.Expected("same", command),
                live_run.Expected("same", live_run.Command("y", CWD)),
            ],
            [live_run.Expected("one", command), live_run.Expected("two", command)],
        ):
            with self.subTest(expected=expected), self.assertRaises(ValueError):
                live_run.Matcher("claude", expected)


if __name__ == "__main__":
    unittest.main()
