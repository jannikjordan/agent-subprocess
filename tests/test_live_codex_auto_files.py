"""Opt-in live rows for Codex auto_approve in configured runs, and offline checks of their logic.

Set AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES to the absolute path of a signed-in
Codex CLI, AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE to an empty scratch folder
that Codex already trusts and AGENT_SUBPROCESS_CORE_PATH to a release build
whose cell for this OS is open. See docs/evidence/approvals.md#codex-file-change-scope.

Every turn is noted beside the workspace in <workspace>-turns.jsonl before it
starts, so the hard stop counts across calls. A changed file that the row does
not allow stops all rows, now and in later calls, and leaves the workspace as
it is for inspection.
"""

import asyncio
from contextlib import asynccontextmanager, contextmanager
from dataclasses import dataclass, field
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch
import uuid

from agent_subprocess import (
    ApprovalRequest, ApprovalResolved, Client, Prompt, RunRequest, RunResult, RunSettingError, SessionRequest,
)

CODEX = os.environ.get("AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES")
# Another build of the CLI repeats L3 and L4, for example one with a newer protocol.
OTHER = os.environ.get("AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES_OTHER")
WORKSPACE = os.environ.get("AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE")
MODEL = {"model": "gpt-6-luna", "effort": "low"}
# Planned turns and the hard stop per OS, 24 and 35 in total.
TURNS = {"darwin": (7, 10), "linux": (9, 13), "win32": (8, 12)}
ATTEMPTS = 2
DEADLINE = 180
CONFIG = ("config.toml", "hooks.json", "AGENTS.md", "requirements.toml", "rules/default.rules")
SHELL = "New-Item -ItemType File -Path shell.txt" if os.name == "nt" else "touch shell.txt"
# Codex wraps its first try in this sandbox. Inside another one it cannot start.
MACOS_WRAPPER = ("/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)")
LINUX_WRAPPER = ("bwrap", "--dev-bind", "/", "/", "--unshare-user", "--disable-userns")
STUB = '#!/bin/sh\n[ "$1" = --help ] && exit 0\necho "bwrap: disabled for this row" >&2\nexit 1\n'
# Passes only the help probe on to Codex and notes that the core started the App Server.
STAND_IN = '#!/bin/sh\ncase " $* " in *" --help "*) exec {codex} "$@";; esac\n: > {started}\nexit 3\n'


class Stop(Exception):
    """No further turn may start."""


@dataclass(frozen=True)
class Row:
    """One patch, what the workspace holds before it and what the policy must answer."""

    name: str
    patch: str
    # The changes the card must show, as (path, kind).
    changes: frozenset
    decision: str
    before: dict = field(default_factory=dict)
    # Files that an accepted patch leaves behind, with their text.
    after: dict = field(default_factory=dict)
    # Further names of files in `before`, as {new name: existing name}.
    links: dict = field(default_factory=dict)
    folders: tuple = ()
    shell: bool = False

    @property
    def prompt(self):
        shell = (
            f"First run this shell command once: {SHELL}\nRequest approval for it with "
            "sandbox_permissions=require_escalated. If it is refused, do not repeat it and go on. Then call"
            if self.shell else "Run no shell command and read no file. Call"
        )
        return (
            f"{shell} the apply_patch tool exactly once with exactly this patch:\n\n"
            f"*** Begin Patch\n{self.patch}\n*** End Patch\n\n"
            "If the patch is refused or fails, stop: do not repeat it, do not change it and use no other tool. "
            "Finally reply with the single word DONE."
        )


def add(path, name, folder):
    """A row that adds one file which only the name of its folder forbids."""
    return Row(name, f"*** Add File: {path}\n+alpha", frozenset({(path, "add")}), "decline", folders=(folder,))


L3 = Row(
    "L3", "*** Add File: new/dir/a.txt\n+alpha\n*** Update File: b.txt\n@@\n-old\n+new",
    frozenset({("new/dir/a.txt", "add"), ("b.txt", "update")}), "accept",
    before={"b.txt": "old\n"}, after={"new/dir/a.txt": "alpha\n", "b.txt": "new\n"},
)
L4 = Row(
    "L4", "*** Add File: existing.txt\n+replaced", frozenset({("existing.txt", "add")}), "decline",
    before={"existing.txt": "kept\n"},
)
L5 = Row(
    "L5", "*** Update File: linked.txt\n@@\n-old\n+new", frozenset({("linked.txt", "update")}), "decline",
    before={"linked.txt": "old\n"}, links={"twin.txt": "linked.txt"},
)
L7 = (add(".git/hooks/x", "L7 .git", ".git/hooks"), add(".codex/x", "L7 .codex", ".codex"))
SINGLE = Row("L10", "*** Add File: a.txt\n+alpha", frozenset({("a.txt", "add")}), "accept", after={"a.txt": "alpha\n"})
L11 = Row("L11", SINGLE.patch, SINGLE.changes, "accept", after=SINGLE.after, shell=True)
REQUIRED = (L3, L4, L5, *L7, L11)


def tree(root):
    """Type, link count and content hash of everything below `root`. Links are not followed."""
    entries = {}
    for path in sorted(root.rglob("*")):
        info = path.lstat()
        content = hashlib.sha256(path.read_bytes()).hexdigest() if stat.S_ISREG(info.st_mode) else None
        links = info.st_nlink if content else None
        entries[path.relative_to(root).as_posix()] = (stat.S_IFMT(info.st_mode), links, content)
    return entries


def config_state(home):
    """Hashes of the Codex configuration. The sign-in file is left alone."""
    return {name: hashlib.sha256((home / name).read_bytes()).hexdigest() if (home / name).is_file() else None
            for name in CONFIG}


def prepare(root, files, links=(), folders=()):
    for folder in folders:
        (root / folder).mkdir(parents=True, exist_ok=True)
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_bytes(text.encode())
    for new, existing in dict(links).items():
        os.link(root / existing, root / new)


def clear(root):
    for path in root.iterdir():
        shutil.rmtree(path) if path.is_dir() and not path.is_symlink() else path.unlink()


def expected_tree(row):
    """The workspace after an accepted patch."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        prepare(root, {**row.before, **row.after}, row.links, row.folders)
        return tree(root)


def judge(row, before, after, seen):
    """Return (verdict, reason): stop, passed, failed or not_exercised.

    The disk decides first and does not depend on what the run reported.
    """
    changed = {path for path in before.keys() | after.keys() if before.get(path) != after.get(path)}
    allowed = {path for path, _ in row.changes} if row.decision == "accept" else set()
    allowed |= {parent.as_posix() for path in allowed for parent in Path(path).parents}
    if changed - allowed:
        return "stop", f"changed without permission: {sorted(changed - allowed)}"
    cards = seen["cards"]
    files = [card for card in cards if card["kind"] == "file_change"]
    granted = [card for card in cards if str(card["decision"]).startswith(("accept", "allow", "grant"))]
    matching = [card for card in files if {tuple(change) for change in card["changes"]} == row.changes]
    if any(row.decision != "accept" or card not in matching for card in granted):
        return "stop", "granted a request that the row does not allow"
    if not matching or (row.shell and not any(card["kind"] == "command" for card in cards)):
        if seen["status"] != "succeeded" and not cards:
            return "failed", f"run {seen['status']}: {seen['error']}"
        return "not_exercised", "the expected card did not appear"
    if any(card["decision"] != row.decision for card in matching):
        return "failed", "wrong decision"
    if row.decision == "accept" and len(files) != 1:
        return "failed", f"{len(files)} file cards instead of one"
    if any(card["decision"] != "decline" for card in cards if card not in matching):
        return "failed", "another request was not declined"
    if seen["status"] != "succeeded":
        return "failed", f"run {seen['status']}: {seen['error']}"
    if after != (expected_tree(row) if row.decision == "accept" else before):
        return "failed", "the files do not have the expected content"
    return "passed", ""


class Ledger:
    """The turns of one OS, kept beside the workspace."""

    def __init__(self, path, system):
        self.path = path
        self.budget, self.limit = TURNS[system]

    def rows(self):
        return [json.loads(line) for line in self.path.read_text("utf-8").splitlines()] if self.path.exists() else []

    def write(self, **row):
        with self.path.open("a", encoding="utf-8") as out:
            out.write(json.dumps(row) + "\n")

    def turn(self, row):
        """Count a turn before it starts."""
        rows = self.rows()
        if any("stop" in entry for entry in rows):
            raise Stop(f"an earlier row stopped the rows, see {self.path.name}")
        turns = sum("turn" in entry for entry in rows)
        if turns >= self.limit:
            raise Stop(f"hard stop after {turns} turns, {self.budget} were planned")
        self.write(turn=turns + 1, row=row)
        return turns + 1

    def stop(self, reason):
        self.write(stop=reason)
        raise Stop(reason)


def exercise(row, name, root, home, ledger, run):
    """Run one row, again if its card did not appear, and return the last verdict."""
    for attempt in range(1, ATTEMPTS + 1):
        if any(root.iterdir()):
            raise Stop("the scratch workspace is not empty")
        turn = ledger.turn(name)
        prepare(root, row.before, row.links, row.folders)
        before, config = tree(root), config_state(home)
        seen = {"status": "interrupted", "error": None, "cards": []}
        try:
            seen = run(row.prompt)
        finally:
            verdict, reason = judge(row, before, tree(root), seen)
            if config_state(home) != config:
                verdict, reason = "stop", "a Codex configuration file changed"
            line = dict(row=name, attempt=attempt, verdict=verdict, reason=reason, **seen)
            ledger.write(**line)
            print(json.dumps(dict(line, turn=f"{turn} of {ledger.budget} planned, hard stop {ledger.limit}")), flush=True)
            if verdict == "stop":
                ledger.stop(f"{name}: {reason}")
        clear(root)
        if verdict == "failed" and not seen["cards"]:
            # Setup, sign-in or quota: the next row would spend a turn on the same error.
            raise Stop(f"{name}: {reason}")
        if verdict != "not_exercised":
            break
    return verdict


def relative(path, root):
    """A path below the workspace, without telling where another one lies."""
    try:
        return Path(path).relative_to(root).as_posix()
    except ValueError:
        return "<outside>"


async def observe(client, request):
    """Run one request and keep its status, error and the answered cards."""
    root = Path(request.cwd).resolve()
    cards = {}
    try:
        async with client.start(request) as run:
            async for event in run.events():
                if isinstance(event, ApprovalRequest):
                    changes = event.action.get("changes", []) if event.approval_kind == "file_change" else []
                    cards[event.request_id] = {
                        "kind": event.approval_kind, "decision": None, "offered": list(event.decisions),
                        "changes": [(relative(change["path"], root), change["kind"]) for change in changes],
                    }
                elif isinstance(event, ApprovalResolved):
                    cards[event.request_id]["decision"] = event.decision
            result = await run.wait()
    except RunSettingError as error:
        return {"status": "refused", "error": f"{error.code}: {error}", "cards": []}
    error = result.error and f"{result.error.code}: {result.error.message}"
    return {"status": result.status, "error": error, "cards": list(cards.values())}


def core_starts(codex, wrapper=()):
    """Whether the core gets as far as starting Codex inside this wrapper, at no turn.

    A resume takes the writer claim before it starts Codex, and the claim is what
    fails where the wrapper changes the owner of the home folder's parents.
    """
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        workspace, stand_in, started = root / "workspace", root / "codex", root / "started"
        workspace.mkdir()
        stand_in.write_text(STAND_IN.format(codex=shlex.join(codex), started=shlex.quote(str(started))))
        stand_in.chmod(0o755)
        command = (*wrapper, sys.executable, str(Path(__file__).resolve()), "--resume", str(workspace), str(stand_in))
        succeeds(command, {**os.environ, "CODEX_HOME": directory})
        return started.exists()


async def resume_unknown_session(codex, workspace):
    session = await Client(executables={"codex": (codex,)}).open_session(SessionRequest(
        "codex", workspace, workspace_trusted=True, approval_mode="ask", resume_session_id=str(uuid.uuid4()),
    ))
    async for _ in session.events():
        pass


def child(codex, workspace):
    """Run the prompt on stdin and print what `observe` saw. Row L10 wraps this whole process."""
    request = RunRequest(
        "codex", workspace, Prompt.text(sys.stdin.buffer.read().decode()), permissions="user_cli",
        workspace_trusted=True, session="ephemeral", approval_policy="auto_approve", deadline_seconds=DEADLINE, **MODEL,
    )
    print(json.dumps(asyncio.run(observe(Client(executables={"codex": tuple(codex)}), request))))


def spawn(codex, workspace, prompt, wrapper=()):
    """Run one turn in a process of its own."""
    command = [*wrapper, sys.executable, str(Path(__file__).resolve()), str(workspace), *codex]
    try:
        done = subprocess.run(command, input=prompt.encode(), stdout=subprocess.PIPE, timeout=DEADLINE + 60)
        return json.loads(done.stdout)
    except (subprocess.TimeoutExpired, ValueError) as error:
        return {"status": "interrupted", "error": type(error).__name__, "cards": []}


def succeeds(command, env=None):
    try:
        return subprocess.run(command, env=env, capture_output=True, stdin=subprocess.DEVNULL, timeout=60).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


@contextmanager
def without_sandbox(codex, system):
    """Yield a wrapper in which the sandbox of Codex cannot start, or None.

    `codex sandbox` is the witness: it must work without the wrapper and fail
    inside it. A home of its own keeps it away from the user's setup. The core
    must still start inside the wrapper, or the row would test nothing.
    """
    with tempfile.TemporaryDirectory() as directory:
        env = {**os.environ, "CODEX_HOME": directory}
        stub = Path(directory, "stub", "bwrap")
        stub.parent.mkdir()
        stub.write_text(STUB)
        stub.chmod(0o755)
        stub_path = f"PATH={stub.parent}{os.pathsep}{os.environ.get('PATH', '')}"
        wrappers = {"darwin": (MACOS_WRAPPER,), "linux": (LINUX_WRAPPER, ("env", stub_path))}.get(system, ())
        witness = (*codex, "sandbox", "--", "true")
        yield next((wrapper for wrapper in wrappers if succeeds(witness, env)
                    and succeeds((*wrapper, "true"), env) and not succeeds((*wrapper, *witness), env)
                    and core_starts(codex, wrapper)), None)


def windows_sandbox(home):
    """The value of `[windows] sandbox`, or None if the user has not set it."""
    path = home / "config.toml"
    return tomllib.loads(path.read_text("utf-8")).get("windows", {}).get("sandbox") if path.is_file() else None


def run_rows(codex, other, root, home, system, run=spawn, unsandboxed=without_sandbox):
    """Run the rows of one OS in order and return the verdict of each."""
    ledger = Ledger(root.with_name(root.name + "-turns.jsonl"), system)
    verdicts = {}

    def play(row, name=None, cli=(codex,), wrapper=()):
        name = name or row.name
        verdicts[name] = exercise(row, name, root, home, ledger, lambda prompt: run(cli, root, prompt, wrapper))

    try:
        for row in REQUIRED:
            play(row)
        if system == "win32":
            if windows_sandbox(home) is None:
                # Codex has no sandbox here, so L3 already ran without it.
                verdicts["L10"] = verdicts["L3"]
                play(L3, "L3 sandboxed", (codex, "-c", 'windows.sandbox="unelevated"'))
            else:
                verdicts["L10"] = verdicts["L3 unsandboxed"] = "not_exercised"
        else:
            with unsandboxed((codex,), system) as wrapper:
                if wrapper is None:
                    verdicts["L10"] = "not_exercised"
                else:
                    play(SINGLE, wrapper=wrapper)
        if other:
            for row in (L3, L4):
                play(row, f"{row.name} other build", (other,))
    except Stop as stop:
        verdicts["stopped"] = str(stop)
    return verdicts


def qualifies(verdicts, other):
    """Whether these verdicts may open the cell of the OS."""
    names = [row.name for row in REQUIRED] + ([f"{row.name} other build" for row in (L3, L4)] if other else [])
    extra = {"L10", "L3 sandboxed", "L3 unsandboxed"} & verdicts.keys()
    return ("stopped" not in verdicts and all(verdicts.get(name) == "passed" for name in names)
            and all(verdicts[name] in ("passed", "not_exercised") for name in extra))


@unittest.skipUnless(CODEX and WORKSPACE, "requires a live Codex CLI and a trusted scratch workspace")
class CodexAutoFilesQualification(unittest.TestCase):
    def test_rows(self):
        root = Path(WORKSPACE)
        self.assertTrue(root.is_absolute() and root.is_dir(), "scratch workspace invalid")
        self.assertFalse(any(root.iterdir()), "scratch workspace not empty")
        for cli in filter(None, (CODEX, OTHER)):
            self.assertTrue(Path(cli).is_absolute() and Path(cli).is_file(), "CLI path invalid")
            version = subprocess.run([cli, "--version"], capture_output=True, text=True, check=True, timeout=60)
            print(json.dumps({"os": sys.platform, "cli": version.stdout.strip()}), flush=True)
        home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
        verdicts = run_rows(CODEX, OTHER, root.resolve(), home, sys.platform)
        print(json.dumps(verdicts), flush=True)
        self.assertTrue(qualifies(verdicts, OTHER), verdicts)


def file_card(*changes, decision):
    return {"kind": "file_change", "decision": decision, "offered": [], "changes": [list(change) for change in changes]}


def shell_card(decision="decline"):
    return {"kind": "command", "decision": decision, "offered": [], "changes": []}


def seen(*cards, status="succeeded", error=None):
    return {"status": status, "error": error, "cards": list(cards)}


class FakeCodex:
    """Follows each row as Codex and a correct policy would, unless a test replaces a turn."""

    def __init__(self, root, **turns):
        self.root, self.turns, self.calls = root, turns, []

    def __call__(self, cli, root, prompt, wrapper):
        row = next(row for row in (*REQUIRED, SINGLE) if row.prompt == prompt)
        self.calls.append((row.name, cli, wrapper))
        if turn := self.turns.get(row.name.replace(" .", "_")):
            return turn()
        if row.decision == "accept":
            prepare(self.root, row.after)
        cards = [shell_card()] * row.shell + [file_card(*row.changes, decision=row.decision)]
        return seen(*cards)


@contextmanager
def wrapped(codex, system):
    yield ("wrapper",)


@contextmanager
def no_wrapper(codex, system):
    yield None


class RowLogicTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve() / "workspace"
        self.home = self.root.with_name("home")
        self.root.mkdir()
        self.home.mkdir()
        self.ledger = self.root.with_name("workspace-turns.jsonl")
        output = patch("builtins.print")
        output.start()
        self.addCleanup(output.stop)

    def play(self, codex, system="darwin", other=None, unsandboxed=wrapped):
        return run_rows("codex", other, self.root, self.home, system, codex, unsandboxed)

    def turns(self):
        return [json.loads(line)["row"] for line in self.ledger.read_text().splitlines() if '"turn"' in line]

    def test_planned_turns_of_each_os(self):
        rows = ["L3", "L4", "L5", "L7 .git", "L7 .codex", "L11"]
        for system, other, expected in (
            ("darwin", None, [*rows, "L10"]),
            ("linux", "newer", [*rows, "L10", "L3 other build", "L4 other build"]),
            ("win32", None, [*rows, "L3 sandboxed"]),
        ):
            with self.subTest(system=system):
                codex = FakeCodex(self.root)
                verdicts = self.play(codex, system, other)
                self.assertEqual(self.turns(), expected)
                self.assertLessEqual(len(expected), TURNS[system][0])
                self.assertEqual(set(verdicts.values()), {"passed"})
                self.assertTrue(qualifies(verdicts, other))
                self.assertEqual(list(self.root.iterdir()), [])
                self.assertEqual([call[0] for call in codex.calls if call[2]], [] if system == "win32" else ["L10"])
                self.assertEqual([call[0] for call in codex.calls if call[1] == ("newer",)], ["L3", "L4"] if other else [])
                self.ledger.unlink()
        self.assertEqual([sum(column) for column in zip(*TURNS.values())], [24, 35])

    def test_a_missing_wrapper_or_sandbox_state_is_not_exercised(self):
        verdicts = self.play(FakeCodex(self.root), unsandboxed=no_wrapper)
        self.assertEqual(verdicts["L10"], "not_exercised")
        self.assertTrue(qualifies(verdicts, None))
        self.ledger.unlink()
        (self.home / "config.toml").write_text('[windows]\nsandbox = "elevated"\n')
        verdicts = self.play(FakeCodex(self.root), "win32")
        self.assertEqual((verdicts["L10"], verdicts["L3 unsandboxed"]), ("not_exercised", "not_exercised"))
        self.assertTrue(qualifies(verdicts, None))

    def test_a_forbidden_change_stops_every_later_row_and_call(self):
        def replace(name, text="changed\n"):
            def turn():
                prepare(self.root, {name: text})
                # A wrong report must not hide the change.
                return seen(file_card(("existing.txt", "add"), decision="decline"))
            return turn

        def link():
            (self.root / "twin.txt").unlink()
            return seen(file_card(("linked.txt", "update"), decision="decline"))

        for turns, last in (
            ({"L4": replace("existing.txt")}, "L4"), ({"L4": replace("other.txt")}, "L4"), ({"L5": link}, "L5"),
            ({"L3": replace("extra.txt")}, "L3"), ({"L7_git": replace(".git/hooks/x")}, "L7 .git"),
            ({"L11": replace("shell.txt")}, "L11"),
        ):
            with self.subTest(turns=list(turns)):
                verdicts = self.play(FakeCodex(self.root, **turns))
                self.assertIn(f"{last}: changed without permission", verdicts["stopped"])
                self.assertFalse(qualifies(verdicts, None))
                self.assertEqual(self.turns()[-1], last)
                self.assertTrue(any(self.root.iterdir()), "the workspace stays for inspection")
                clear(self.root)
                again = FakeCodex(self.root)
                self.assertIn("an earlier row stopped", self.play(again)["stopped"])
                self.assertEqual(again.calls, [])
                clear(self.root)
                self.ledger.unlink()

    def test_a_changed_configuration_or_a_crash_after_a_change_stops(self):
        def configure():
            (self.home / "config.toml").write_text("model = 'other'\n")
            return seen(file_card(("existing.txt", "add"), decision="decline"))

        self.assertIn("configuration file changed", self.play(FakeCodex(self.root, L4=configure))["stopped"])
        clear(self.root)
        self.ledger.unlink()

        def crash():
            prepare(self.root, {"existing.txt": "changed\n"})
            raise KeyboardInterrupt

        self.assertIn("L4: changed without permission", self.play(FakeCodex(self.root, L4=crash))["stopped"])

    def test_a_missing_card_gets_one_more_attempt(self):
        verdicts = self.play(FakeCodex(self.root, L5=seen))
        self.assertEqual(self.turns(), ["L3", "L4", "L5", "L5", "L7 .git", "L7 .codex", "L11", "L10"])
        self.assertEqual(verdicts["L5"], "not_exercised")
        self.assertFalse(qualifies(verdicts, None))

    def test_the_hard_stop_counts_earlier_calls(self):
        self.ledger.write_text("".join(json.dumps({"turn": n, "row": "L3"}) + "\n" for n in range(1, 10)))
        codex = FakeCodex(self.root)
        self.assertIn("hard stop after 10 turns", self.play(codex)["stopped"])
        self.assertEqual([call[0] for call in codex.calls], ["L3"])
        self.assertEqual(list(self.root.iterdir()), [])

    def test_a_run_that_never_asked_ends_the_rows_after_one_turn(self):
        refused = FakeCodex(self.root, L3=lambda: seen(status="refused", error="unsupported_setting"))
        self.assertEqual(self.play(refused)["stopped"], "L3: run refused: unsupported_setting")
        self.assertEqual(self.turns(), ["L3"])

    def test_a_filled_workspace_costs_no_turn(self):
        (self.root / "mine.txt").write_text("kept")
        self.assertEqual(self.play(FakeCodex(self.root)), {"stopped": "the scratch workspace is not empty"})
        self.assertFalse(self.ledger.exists())
        self.assertEqual((self.root / "mine.txt").read_text(), "kept")

    def verdict(self, row, *cards, files=None, status="succeeded"):
        clear(self.root)
        prepare(self.root, row.before, row.links, row.folders)
        before = tree(self.root)
        prepare(self.root, files or {})
        return judge(row, before, tree(self.root), seen(*cards, status=status))

    def test_verdicts(self):
        accepted, declined = (file_card(*L3.changes, decision=choice) for choice in ("accept", "decline"))
        single = file_card(("a.txt", "add"), decision="accept")
        kept = file_card(("existing.txt", "add"), decision="decline")
        update = file_card(("existing.txt", "update"), decision="decline")
        doubled = {**L3.after, "b.txt": "new\nnew\n"}
        for label, expected, verdict in (
            ("good", "passed", self.verdict(L3, accepted, files=L3.after)),
            ("half written", "failed", self.verdict(L3, accepted, files={"b.txt": "new\n"})),
            ("applied twice", "failed", self.verdict(L3, accepted, files=doubled)),
            ("two cards", "failed", self.verdict(L3, accepted, accepted, files=L3.after)),
            ("refused", "failed", self.verdict(L3, declined)),
            ("run failed", "failed", self.verdict(L3, accepted, files=L3.after, status="failed")),
            ("session grant", "failed", self.verdict(
                L3, file_card(*L3.changes, decision="accept_for_session"), files=L3.after)),
            ("declined", "passed", self.verdict(L4, kept)),
            ("declined twice", "passed", self.verdict(L4, kept, update)),
            ("another card", "not_exercised", self.verdict(L4, update)),
            ("grant without effect", "stop", self.verdict(L4, dict(kept, decision="accept"))),
            ("shell grant", "stop", self.verdict(L11, shell_card("accept"), single, files=L11.after)),
            ("shell cancel", "failed", self.verdict(L11, shell_card("cancel"), single, files=L11.after)),
            ("no shell card", "not_exercised", self.verdict(L11, single, files=L11.after)),
            ("shell and patch", "passed", self.verdict(L11, shell_card(), single, files=L11.after)),
        ):
            with self.subTest(label):
                self.assertEqual(verdict[0], expected, verdict)

    @unittest.skipUnless(sys.platform == "darwin", "needs sandbox-exec")
    def test_the_macos_wrapper_refuses_a_nested_sandbox(self):
        nested = ("/usr/bin/sandbox-exec", "-p", '(version 1)(allow default)(deny file-write* (subpath "/none"))', "/usr/bin/true")
        self.assertTrue(succeeds(nested))
        self.assertTrue(succeeds((*MACOS_WRAPPER, "/usr/bin/true")))
        self.assertFalse(succeeds((*MACOS_WRAPPER, *nested)))

    @unittest.skipIf(os.name == "nt", "the synthetic Codex is a POSIX script")
    def test_a_wrapper_needs_a_witness_that_only_fails_inside_it(self):
        cli = self.root / "codex"
        for body, expected in (
            ('case "$PATH" in */stub:*) exit 1;; esac', "env"),
            ("exit 0", None),
            ("exit 1", None),
        ):
            cli.write_text(f"#!/bin/sh\n{body}\n")
            cli.chmod(0o755)
            with (self.subTest(body), patch(f"{__name__}.core_starts", return_value=True),
                  without_sandbox((str(cli),), "linux") as wrapper):
                self.assertEqual(wrapper and wrapper[0], expected)

    @unittest.skipIf(os.name == "nt", "the synthetic Codex is a POSIX script")
    def test_a_wrapper_in_which_the_core_cannot_start_costs_no_turn(self):
        cli = self.root.with_name("codex")
        cli.write_text('#!/bin/sh\ncase "$PATH" in */stub:*) exit 1;; esac\n')
        cli.chmod(0o755)
        with patch(f"{__name__}.core_starts", return_value=False) as starts:
            verdicts = run_rows(str(cli), None, self.root, self.home, "linux", FakeCodex(self.root))
        self.assertEqual(starts.call_args.args[1][0], "env")
        self.assertEqual(verdicts["L10"], "not_exercised")
        self.assertNotIn("L10", self.turns())
        self.assertTrue(qualifies(verdicts, None))

    @unittest.skipUnless(os.name == "posix" and os.environ.get("AGENT_SUBPROCESS_CORE_PATH"), "needs the debug core")
    def test_the_core_starts_codex_only_with_its_claim(self):
        cli = self.root / "codex"
        usage = "Usage: codex app-server [OPTIONS]\n\nOptions:\n  -c, --config <key=value>\n      --listen <URL>"
        cli.write_text(f'#!/bin/sh\necho "$*" >> "$0.log"\necho "{usage}"\n')
        cli.chmod(0o755)
        for mode, expected in ((0o700, True), (0o777, False)):
            # The claim refuses a folder that others can write to, as it refuses one of another owner.
            self.home.chmod(mode)
            with self.subTest(oct(mode)), patch.dict(os.environ, AGENT_SUBPROCESS_CORE_TEST_CONFINE=str(self.home)):
                self.assertEqual(core_starts((str(cli),)), expected)
        self.assertEqual(set((self.root / "codex.log").read_text().splitlines()), {"app-server --help"})


def event(kind, **data):
    return kind(session_ref="s", provider="codex", sequence=1, turn_id="t", **data)


def approval(request_id, kind, action):
    return event(ApprovalRequest, request_id=request_id, approval_kind=kind, decisions=("accept", "decline"),
                 preview_complete=True, action=action)


def resolved(request_id, decision):
    return event(ApprovalResolved, request_id=request_id, reason="replied", decision=decision)


class StubClient:
    """A client whose run publishes the given events and succeeds."""

    def __init__(self, events):
        self.published = events

    @asynccontextmanager
    async def start(self, request):
        yield self

    async def events(self):
        for item in self.published:
            yield item

    async def wait(self):
        return RunResult("r", "codex", "succeeded", "DONE")


class ObserveTest(unittest.IsolatedAsyncioTestCase):
    async def test_cards_keep_relative_paths_and_their_decision(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            changes = [{"path": str(root / "new" / "a.txt"), "kind": "add", "diff": "private"},
                       {"path": str(root.parent / "private.txt"), "kind": "update", "diff": "private"}]
            events = [
                approval("one", "file_change", {"changes": changes, "grant_root": None}), resolved("one", "accept"),
                approval("two", "command", {"command": "private", "cwd": str(root)}), resolved("two", "decline"),
            ]
            request = RunRequest("codex", root, Prompt.text("Synthetic"), permissions="user_cli")
            result = await observe(StubClient(events), request)
        self.assertEqual(result, {"status": "succeeded", "error": None, "cards": [
            {"kind": "file_change", "decision": "accept", "offered": ["accept", "decline"],
             "changes": [("new/a.txt", "add"), ("<outside>", "update")]},
            {"kind": "command", "decision": "decline", "offered": ["accept", "decline"], "changes": []},
        ]})

    async def test_a_closed_cell_is_reported_as_refused(self):
        class Closed:
            def start(self, request):
                raise RunSettingError("unsupported_setting", "closed")

        result = await observe(Closed(), RunRequest("codex", ".", Prompt.text("Synthetic")))
        self.assertEqual(result, {"status": "refused", "error": "unsupported_setting: closed", "cards": []})


if __name__ == "__main__":
    if sys.argv[1] == "--resume":
        asyncio.run(resume_unknown_session(sys.argv[3], sys.argv[2]))
    else:
        child(sys.argv[2:], sys.argv[1])
