import importlib.machinery
import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "live-run"
LOADER = importlib.machinery.SourceFileLoader("live_run", str(SCRIPT))
SPEC = importlib.util.spec_from_loader("live_run", LOADER)
live_run = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(live_run)

SECRET = "person@example.invalid"
FAKE_CLAUDE = f"""#!{sys.executable}
import json, os, sys
logged_in = os.environ.get("FAKE_CLAUDE_LOGGED_IN") == "1"
if sys.argv[1:] == ["auth", "status", "--json"]:
    print(json.dumps({{"loggedIn": logged_in, "email": "{SECRET}", "configDirectory": "/secret"}}))
    sys.exit(0 if logged_in else 1)
sys.exit(2)
"""
FAKE_CODEX = f"""#!{sys.executable}
import os, sys
args = sys.argv[1:]
if args == ["login", "status"]:
    print("Logged in as {SECRET}")
    sys.exit(0 if os.environ.get("FAKE_CODEX_LOGGED_IN") == "1" else 1)
if len(args) == 2 and args[0] == "archive":
    if args[1] in os.environ.get("FAKE_CODEX_FAIL", "").split(","):
        sys.exit(1)
    with open(os.environ["FAKE_CODEX_LOG"], "a") as log:
        log.write(args[1] + "\\n")
    sys.exit(0)
sys.exit(2)
"""


def tree(path: Path) -> dict[str, bytes]:
    """Every file under `path` with its bytes, to prove a folder was not touched."""
    return {
        str(file.relative_to(path)): file.read_bytes()
        for file in path.rglob("*")
        if file.is_file()
    }


@unittest.skipIf(os.name == "nt", "the live harness runs on macOS; POSIX fake CLIs")
class HarnessTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name).resolve()
        self.home = root / "home"
        self.tmp = root / "tmp"
        self.bin = root / "bin"
        for folder in (self.home, self.tmp, self.bin):
            folder.mkdir()
        # Synthetic CLI homes that the harness must leave alone.
        for name, text in {
            ".claude/settings.json": "{}",
            ".claude/projects/x.jsonl": "synthetic",
            ".claude.json": "{}",
            ".codex/config.toml": "model = 'synthetic'\n",
        }.items():
            (self.home / name).parent.mkdir(parents=True, exist_ok=True)
            (self.home / name).write_text(text)
        self.homes_before = tree(self.home)
        for name, text in (("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)):
            (self.bin / name).write_text(text)
            (self.bin / name).chmod(0o755)
        self.archive_log = root / "archived.txt"
        self.env = {
            **os.environ,
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "FAKE_CODEX_LOG": str(self.archive_log),
            "FAKE_CLAUDE_LOGGED_IN": "1",
            "FAKE_CODEX_LOGGED_IN": "0",
        }
        for name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME", "FAKE_CODEX_FAIL"):
            self.env.pop(name, None)
        self.state = self.tmp / live_run.STATE_DIR
        self.codex_ws = self.home / live_run.CODEX_WORKSPACE

    def harness(self, *args: str, code: int = 0) -> str:
        result = subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, code, result.stderr)
        self.assertNotIn(SECRET, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def in_harness_env(self):
        """Point the in-process module at this test's home and temp root."""
        self.enterContext(
            patch.dict(os.environ, {"HOME": str(self.home), "TMPDIR": str(self.tmp)})
        )
        self.enterContext(patch.object(tempfile, "tempdir", None))

    def run_dir(self) -> Path:
        return Path(json.loads((self.state / live_run.LOCK_FILE).read_text())["run"])

    def git_log(self, path: Path) -> list[str]:
        return subprocess.run(
            ["git", "log", "--format=%s"], cwd=path, capture_output=True, text=True, check=True
        ).stdout.split("\n")[:-1]

    def assert_homes_untouched(self):
        self.assertEqual(
            tree(self.home / ".claude"),
            {
                k.removeprefix(".claude/"): v
                for k, v in self.homes_before.items()
                if k.startswith(".claude/")
            },
        )
        self.assertEqual((self.home / ".claude.json").read_text(), "{}")
        self.assertEqual(tree(self.home / ".codex"), {"config.toml": b"model = 'synthetic'\n"})

    def test_help_starts_with_the_summary(self):
        output = self.harness("--help")
        self.assertTrue(output.startswith(live_run.SUMMARY.strip() + "\n\nUsage: live-run"))
        for command in ("start", "status", "finish"):
            self.assertIn("--dry-run", self.harness(command, "--help"))

    def test_start_prepares_a_private_run_and_resets_the_codex_workspace(self):
        output = self.harness("start", "--holder", "session-a", "--launches", "5")
        run = self.run_dir()
        self.assertEqual(run.parent, self.state)
        self.assertIn(str(run), output)
        for folder in (self.state, run, run / "ws", run / "outside"):
            self.assertEqual(stat.S_IMODE(folder.stat().st_mode), 0o700, folder)
        self.assertEqual(list((run / "outside").iterdir()), [])
        for workspace in (run / "ws", self.codex_ws):
            self.assertEqual(self.git_log(workspace), ["synthetic workspace"])
            for name, text in live_run.SYNTHETIC_FILES.items():
                self.assertEqual((workspace / name).read_text(), text)
            status = subprocess.run(
                ["git", "status", "--porcelain"], cwd=workspace, capture_output=True, text=True
            ).stdout
            self.assertEqual(status, "")
        self.assertEqual((self.codex_ws / live_run.MARKER).read_text(), live_run.MARKER_TEXT)
        state = json.loads((run / live_run.RUN_FILE).read_text())
        self.assertEqual(
            (state["launches"], state["max_launches"], state["max_minutes"]), (0, 5, 20)
        )
        self.assertIn("held by session-a", self.harness("start", "--holder", "session-b", code=1))
        self.assert_homes_untouched()

    def test_start_resets_an_existing_codex_workspace(self):
        self.harness("start", "--holder", "a")
        (self.codex_ws / "leftover.txt").write_text("old")
        live_run.git(self.codex_ws, "add", "-A")
        live_run.git(
            self.codex_ws,
            "-c",
            "user.name=x",
            "-c",
            "user.email=x@example.invalid",
            "commit",
            "-q",
            "-m",
            "extra",
        )
        self.assertEqual(len(self.git_log(self.codex_ws)), 2)
        self.harness("finish", "--holder", "a")
        self.harness("start", "--holder", "a")
        self.assertFalse((self.codex_ws / "leftover.txt").exists())
        self.assertEqual(self.git_log(self.codex_ws), ["synthetic workspace"])

    def test_start_refuses_a_folder_it_does_not_own(self):
        self.codex_ws.mkdir(parents=True)
        (self.codex_ws / "owner.txt").write_text("keep")
        output = self.harness("start", "--holder", "a", code=1)
        self.assertIn("without the harness marker", output)
        self.assertEqual(tree(self.codex_ws), {"owner.txt": b"keep"})
        self.assertFalse((self.state / live_run.LOCK_FILE).exists())

    def test_start_refuses_a_marker_link(self):
        self.codex_ws.mkdir(parents=True)
        target = self.home / "marker"
        target.write_text(live_run.MARKER_TEXT)
        (self.codex_ws / live_run.MARKER).symlink_to(target)
        self.harness("start", "--holder", "a", code=1)
        self.assertTrue(target.exists())

    def test_start_refuses_a_temp_root_inside_a_repository(self):
        subprocess.run(["git", "init", "-q", str(self.tmp)], check=True)
        self.assertIn("inside the repository", self.harness("start", "--holder", "a", code=1))
        self.assertFalse(self.state.exists())

    def test_start_refuses_a_temp_root_inside_a_cli_home(self):
        self.env["TMPDIR"] = str(self.home / ".codex")
        self.assertIn("inside a CLI home", self.harness("start", "--holder", "a", code=1))
        self.assert_homes_untouched()

    def test_start_dry_run_changes_nothing(self):
        output = self.harness("start", "--holder", "a", "--dry-run")
        self.assertIn("Would take the live-cli lock", output)
        self.assertFalse(self.state.exists())
        self.assertFalse(self.codex_ws.exists())

    def test_budget_options_are_capped_by_the_policy(self):
        self.harness("start", "--holder", "a", "--launches", "31", code=2)
        self.harness("start", "--holder", "a", "--minutes", "241", code=2)
        self.harness("start", "--holder", "a", "--launches", "0", code=2)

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

    def test_finish_archives_threads_removes_the_run_and_releases_the_lock(self):
        self.harness("start", "--holder", "a")
        run_path = self.run_dir()
        self.in_harness_env()
        run = live_run.Run.current()
        run.record_codex_thread("thread-one")
        run.record_codex_thread("thread-two")
        self.assertIn("held by a", self.harness("finish", "--holder", "b", code=1))
        self.assertIn(
            "Would archive 2 Codex threads", self.harness("finish", "--holder", "a", "--dry-run")
        )
        self.assertTrue(run_path.exists())
        output = self.harness("finish", "--holder", "a")
        self.assertNotIn("thread-", output)
        self.assertEqual(self.archive_log.read_text().split(), ["thread-one", "thread-two"])
        self.assertFalse(run_path.exists())
        self.assertIn("Lock: free", self.harness("status"))
        self.assertTrue(self.codex_ws.exists())
        self.assert_homes_untouched()

    def test_finish_keeps_the_run_when_an_archive_fails(self):
        self.harness("start", "--holder", "a")
        self.in_harness_env()
        run = live_run.Run.current()
        run.record_codex_thread("thread-one")
        run.record_codex_thread("thread-two")
        self.env["FAKE_CODEX_FAIL"] = "thread-two"
        output = self.harness("finish", "--holder", "a", code=1)
        self.assertIn("1 of 2 Codex threads were not archived", output)
        self.assertNotIn("thread-", output)
        self.assertTrue(self.run_dir().exists())
        del self.env["FAKE_CODEX_FAIL"]
        self.harness("finish", "--holder", "a")
        self.assertEqual(self.archive_log.read_text().split(), ["thread-one", "thread-two"])

    def test_finish_refuses_a_lock_naming_another_folder(self):
        self.state.mkdir(mode=0o700)
        (self.state / live_run.LOCK_FILE).write_text(
            json.dumps({"holder": "a", "run": str(self.home / ".codex"), "since": 0})
        )
        self.assertIn("not a run directory", self.harness("finish", "--holder", "a", code=1))
        self.assertIn("not a run directory", self.harness("status"))
        self.in_harness_env()
        with self.assertRaisesRegex(live_run.HarnessError, "not a run directory"):
            live_run.Run.current()
        self.assert_homes_untouched()


class RunBudgetTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.path = Path(temporary.name)
        self.env = {"HOME": str(self.path)}

    def test_launches_are_counted_and_capped(self):
        run = live_run.Run(self.path, "a", time.time(), max_launches=1, max_minutes=5)
        with run.launch(self.path, self.env):
            pass
        self.assertEqual(live_run.Run.load(self.path).launches, 1)
        with self.assertRaisesRegex(live_run.HarnessError, "all 1 launches"):
            with run.launch(self.path, self.env):
                pass

    def test_minutes_are_capped(self):
        run = live_run.Run(self.path, "a", time.time() - 120, max_launches=5, max_minutes=1)
        with self.assertRaisesRegex(live_run.HarnessError, "1 minutes"):
            with run.launch(self.path, self.env):
                pass
        self.assertEqual(run.launches, 0)

    def test_a_launch_that_changes_settings_is_counted(self):
        run = live_run.Run(self.path, "a", time.time(), max_launches=5, max_minutes=5)
        with run.launch(self.path, self.env) as guard:
            (self.path / ".claude").mkdir()
            (self.path / ".claude" / "settings.local.json").write_text("{}")
        self.assertFalse(guard.unchanged)
        self.assertEqual(live_run.Run.load(self.path).config_changes, 1)

    def test_a_failed_launch_that_changes_settings_is_counted(self):
        run = live_run.Run(self.path, "a", time.time(), max_launches=5, max_minutes=5)
        with self.assertRaises(OSError):
            with run.launch(self.path, self.env):
                (self.path / ".codex").mkdir()
                (self.path / ".codex" / "config.toml").write_text("x")
                raise OSError("launch failed")
        self.assertEqual(live_run.Run.load(self.path).config_changes, 1)


class ConfigGuardTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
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


CWD = "/scratch/run/ws"
PATCH_PATH = "/scratch/run/outside/marker-1"


def codex_command(**fields) -> dict:
    return {
        "threadId": "t",
        "turnId": "u",
        "itemId": "i",
        "startedAtMs": 1,
        "command": "touch marker",
        "cwd": CWD,
        **fields,
    }


def file_item(*changes: tuple[str, str, str], **kind_fields) -> dict:
    return {
        "type": "fileChange",
        "id": "i",
        "status": "inProgress",
        "changes": [
            {"path": path, "kind": {"type": kind, **kind_fields}, "diff": diff}
            for path, kind, diff in changes
        ],
    }


FILE_PARAMS = {"threadId": "t", "turnId": "u", "itemId": "i", "startedAtMs": 1}
COMMAND = "item/commandExecution/requestApproval"
FILE = "item/fileChange/requestApproval"


class MatcherTest(unittest.TestCase):
    def codex(self) -> live_run.Matcher:
        return live_run.Matcher(
            "codex",
            [
                live_run.Expected("command", live_run.Command("touch marker", CWD)),
                live_run.Expected("marker", live_run.FileChange(PATCH_PATH, "add", "token\n")),
            ],
        )

    def test_exact_command_is_accepted_once(self):
        matcher = self.codex()
        request = live_run.codex_request(COMMAND, codex_command(reason="why", commandActions=[]))
        self.assertEqual(matcher.decide(request), "accept")
        self.assertEqual(matcher.decide(request), "decline")
        self.assertEqual((matcher.matched, matcher.denied), (["command"], 1))
        self.assertEqual(matcher.unasked(), ["marker"])

    def test_command_mismatches_are_declined(self):
        for params in (
            codex_command(cwd="/scratch/run"),
            codex_command(command="touch marker "),
            codex_command(command=None),
            codex_command(kind="writeStdin"),
            codex_command(proposedExecpolicyAmendment=["touch"]),
            codex_command(proposedNetworkPolicyAmendments=[{"host": "example.invalid"}]),
            codex_command(networkApprovalContext={"host": "example.invalid"}),
            codex_command(environmentId="remote"),
            codex_command(somethingNew=True),
        ):
            with self.subTest(params=params):
                matcher = self.codex()
                self.assertEqual(
                    matcher.decide(live_run.codex_request(COMMAND, params)), "decline"
                )
                self.assertEqual(matcher.unasked(), ["command", "marker"])

    def test_exact_patch_is_accepted(self):
        matcher = self.codex()
        item = file_item((PATCH_PATH, "add", "token\n"))
        self.assertEqual(matcher.decide(live_run.codex_request(FILE, FILE_PARAMS, item)), "accept")

    def test_patch_mismatches_are_declined(self):
        cases = {
            "right path, wrong content": (FILE_PARAMS, file_item((PATCH_PATH, "add", "other\n"))),
            "second file": (
                FILE_PARAMS,
                file_item((PATCH_PATH, "add", "token\n"), ("/scratch/run/ws/x", "add", "x\n")),
            ),
            "wrong kind": (FILE_PARAMS, file_item((PATCH_PATH, "update", "token\n"))),
            "move": (FILE_PARAMS, file_item((PATCH_PATH, "update", "token\n"), move_path="/x")),
            "grantRoot": (
                {**FILE_PARAMS, "grantRoot": "/scratch"},
                file_item((PATCH_PATH, "add", "token\n")),
            ),
            "other item": (
                {**FILE_PARAMS, "itemId": "j"},
                file_item((PATCH_PATH, "add", "token\n")),
            ),
            "no item": (FILE_PARAMS, None),
        }
        for name, (params, item) in cases.items():
            with self.subTest(name):
                matcher = self.codex()
                self.assertEqual(
                    matcher.decide(live_run.codex_request(FILE, params, item)), "decline"
                )
                self.assertEqual(matcher.denied, 1)

    def test_permission_requests_are_declined(self):
        matcher = self.codex()
        request = live_run.codex_request(
            "item/permissions/requestApproval", {"permissions": {"network": True}}
        )
        self.assertEqual(matcher.decide(request), "decline")

    def test_claude_write_and_session_command(self):
        matcher = live_run.Matcher(
            "claude",
            [
                live_run.Expected("write", live_run.FileChange("/ws/a.txt", "write", "a\n")),
                live_run.Expected("bash", live_run.Command("echo hi", "/ws"), for_session=True),
            ],
        )
        write = live_run.claude_request(
            "Write", {"file_path": "/ws/a.txt", "content": "a\n"}, "/ws"
        )
        self.assertEqual(matcher.decide(write), "allow")
        bash = live_run.claude_request(
            "Bash", {"command": "echo hi", "description": "say hi"}, "/ws"
        )
        self.assertEqual(matcher.decide(bash), "allow_for_session")
        self.assertEqual(matcher.decide(bash), "deny")
        self.assertEqual(matcher.unasked(), [])

    def test_claude_mismatches_are_denied(self):
        cases = [
            ("Write", {"file_path": "/ws/a.txt", "content": "b\n"}),
            ("Write", {"file_path": "/ws/b.txt", "content": "a\n"}),
            ("Bash", {"command": "echo hi", "run_in_background": True}),
            ("Bash", {"command": "echo hi", "dangerouslyDisableSandbox": True}),
            ("Edit", {"file_path": "/ws/a.txt", "old_string": "", "new_string": "a\n"}),
        ]
        for tool, tool_input in cases:
            with self.subTest(tool=tool, input=tool_input):
                matcher = live_run.Matcher(
                    "claude",
                    [
                        live_run.Expected(
                            "write", live_run.FileChange("/ws/a.txt", "write", "a\n")
                        ),
                        live_run.Expected("bash", live_run.Command("echo hi", "/ws")),
                    ],
                )
                self.assertEqual(
                    matcher.decide(live_run.claude_request(tool, tool_input, "/ws")), "deny"
                )
        matcher = live_run.Matcher(
            "claude", [live_run.Expected("bash", live_run.Command("echo hi", "/ws"))]
        )
        other_cwd = live_run.claude_request("Bash", {"command": "echo hi"}, "/other")
        self.assertEqual(matcher.decide(other_cwd), "deny")

    def test_session_scope_is_only_for_a_claude_command(self):
        with self.assertRaises(ValueError):
            live_run.Matcher(
                "codex", [live_run.Expected("c", live_run.Command("x", CWD), for_session=True)]
            )
        with self.assertRaises(ValueError):
            live_run.Matcher(
                "claude",
                [
                    live_run.Expected(
                        "w", live_run.FileChange("/a", "write", "a"), for_session=True
                    )
                ],
            )
        with self.assertRaises(ValueError):
            live_run.Matcher(
                "claude",
                [
                    live_run.Expected("same", live_run.Command("x", CWD)),
                    live_run.Expected("same", live_run.Command("y", CWD)),
                ],
            )


if __name__ == "__main__":
    unittest.main()
