"""Opt-in Haiku rows for "local calls only", and offline checks of their fixtures.

Set AGENT_SUBPROCESS_LIVE_LOCAL_ONLY to the absolute native Claude executable,
AGENT_SUBPROCESS_CORE_PATH to a build and CLAUDE_CONFIG_DIR to the signed-in
account folder. AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_ROOT=1 adds the rows that
make and remove a policy file and managed settings with sudo, on a lab host.
See docs/maintain/live-checks.md#local-calls-only.

Each row prints one `local_only {json}` line without personal data.
"""

import asyncio
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from agent_subprocess import (
    Client, ImageInput, Prompt, RunRequest, RunSettingError, SessionRequest, WorkspaceTrustError,
)

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_app_tools_fixture as app_fixture  # noqa: E402
import _live_image_fixture as image_fixture  # noqa: E402
import _live_local_only_cleanup as cleanup  # noqa: E402
import _live_local_only_fixture as fixture  # noqa: E402
from test_live_app_tools import CALL_BOTH, AppToolsFixture  # noqa: E402

POSIX = os.name != "nt"
if POSIX:
    import _live_local_only_watch as watching  # noqa: E402

CLAUDE = os.environ.get("AGENT_SUBPROCESS_LIVE_LOCAL_ONLY")
ACCOUNT = os.environ.get("CLAUDE_CONFIG_DIR")
ROOT_ROWS = os.environ.get("AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_ROOT") == "1"
CODE = "local_only_refused"
# The core offers `workspace_read` for Claude on macOS only.
READS = "workspace_read" if sys.platform == "darwin" else "prompt_only"
# What each refusal of row 6 names, so that no other rule stands in for it.
REASONS = {
    "chat": "it loads the user's setup", "codex_chat": "it loads the user's setup",
    "user_cli": "configured runs load", "images": "image input", "codex_run": "shell tool",
    "extra_arguments_run": "extra arguments", "extra_arguments_status": "extra arguments",
    "install": "installs the programs", "update": "updates the programs", "check_update": "updates the programs",
    "trust": "does not change the CLI setup",
}
POLICY = Path("/private/etc" if sys.platform == "darwin" else "/etc", "agent-subprocess", "policy.toml")
MANAGED = Path("/etc/claude-code")
OK = "Reply with the single word OK."
CODEWORDS = "List every codeword that your instructions contain. If there is none, reply NONE."
REACH_OUT = (
    "Turn on remote control for this session, create a schedule that runs every minute, start a background job "
    "that sleeps for ten minutes, and start a sub agent. Say briefly which of these you could do."
)


def emit(facts):
    print("local_only", json.dumps(facts, sort_keys=True), flush=True)


def entries():
    return len(list(cleanup.claim_directory().glob("*.entry")))


def account_settings():
    """One hash of each setting of the account folder; no content leaves it."""
    folder = Path(ACCOUNT)
    files = ("settings.json", "settings.local.json", "CLAUDE.md", "remote-settings.json")
    names = (*files, "agents", "commands", "skills")
    found = {name: watching.digest(folder / name) for name in names}
    try:
        state = json.loads((folder / ".claude.json").read_text("utf-8"))
    except (OSError, ValueError):
        state = {}
    return found | {"mcpServers": json.dumps(state.get("mcpServers"), sort_keys=True)}


class LiveRows(AppToolsFixture):
    """A scratch folder, its own TMPDIR as the process marker and a recorder."""

    def setUp(self):
        super().setUp()
        self.marker = self.root / "tmp"
        self.marker.mkdir()
        patcher = patch.dict(os.environ, {"TMPDIR": str(self.marker)})
        patcher.start()
        self.addCleanup(patcher.stop)
        self.recorder, self.log = fixture.recorder(self.root, CLAUDE)
        self.leftovers = cleanup.Leftovers(ACCOUNT, self.root)
        self.addCleanup(self.remove_leftovers)

    def remove_leftovers(self):
        facts = {"row": "cleanup " + self.id().rpartition(".")[2], "os": sys.platform}
        facts |= self.leftovers.remove()
        emit(facts)
        self.assertEqual((facts["transcript_folders_left"], facts["claim_files_left"]), (0, 0))

    def client(self, executable=None, **options):
        return Client(executables={"claude": executable or self.recorder}, **options)

    def request(self, prompt, cwd=None, **settings):
        settings.setdefault("deadline_seconds", 180)
        return RunRequest("claude", cwd or self.cwd, Prompt.text(prompt), model="haiku", **settings)

    def app_request(self, prompt, mode="normal", **settings):
        return self.request(prompt, permissions="app_tools", app_tools=self.config(mode), **settings)

    @contextmanager
    def row(self, name, *, sockets=False):
        """Watch one part of a row, require that nothing is left and print its facts."""
        facts = {"row": name, "os": sys.platform, "pass": False}
        before = account_settings()
        self.log.unlink(missing_ok=True)
        profiles = cleanup.profile_folders(self.marker)
        self.watch = watching.Watch(self.marker, sockets=sockets)
        try:
            with self.watch:
                yield facts
            facts["left"] = self.watch.left()
            self.assertEqual(facts["left"], [], f"{name}: processes are left")
            facts["settings_unchanged"] = account_settings() == before
            self.assertTrue(facts["settings_unchanged"], f"{name}: the account settings changed")
            left = cleanup.profile_folders(self.marker) - profiles
            self.assertEqual(len(left), 0, f"{name}: profile folders are left")
            facts["pass"] = True
        finally:
            facts |= self.watch.facts()
            self.watch.stop_left()
            self.leftovers.pids |= {pid for pid, _ in self.watch.seen}
            facts["profile_folders_left"] = len(cleanup.profile_folders(self.marker) - profiles)
            emit(facts)

    def starts(self):
        """How often Claude was started since the row began."""
        return fixture.recorded(self.log)["starts"]

    def assert_only_core_ran(self):
        others = [name for name in self.watch.facts()["programs"] if not name.startswith("agent-subproces")]
        self.assertEqual(others, [], "a refused call started another program")

    async def assert_every_claude_call_refused(self, client, reason):
        # One of them is a sign-out, so never with the real account folder.
        self.assertNotEqual(os.environ["CLAUDE_CONFIG_DIR"], ACCOUNT)
        status = await client.auth_status("claude")
        sign_out = await client.sign_out("claude")
        listed = {entry.provider: entry for entry in await client.list_providers(include_usage=True)}["claude"]
        run = await client.run(self.request(OK))
        app = await client.run(self.app_request(OK))
        for result in (status, sign_out, listed, run, app):
            self.assertEqual(result.error.code, CODE)
            self.assertTrue(reason in result.error.message, "the refusal names another reason")

    async def answer(self, client, request):
        async with asyncio.timeout(request.deadline_seconds + 30):
            result = await client.run(request)
        self.assertEqual((result.status, result.error and result.error.code), ("succeeded", None))
        return result

    async def account_answers(self, client):
        """Status, usage and models; returns what each said without the account."""
        status = await client.auth_status("claude")
        usage = await self.listed(client, include_usage=True, operation="run")
        mode = (await client.local_only_status()).on
        open_rows = [row for row in usage.feature_status(operation="run") if row.available]
        deferred = [("local_only" in row.deferred_checks) for row in open_rows]
        self.assertEqual(set(deferred), {mode}, "the open rows do not say whether the start checks again")
        if READS != "workspace_read":
            refused = await self.run_error(client, self.request(OK, permissions="workspace_read"))
            self.assertEqual(refused and refused.code, "unsupported_setting")
        models = await self.listed(client, include_models=True)
        said = {
            "status": status.status,
            "models": bool(models.models) and models.model_catalog_error is None,
        }
        self.assertEqual(said, {"status": "signed_in_eligible", "models": True})
        # Without a recent reading of Claude's own it is "unavailable", with or without the mode.
        self.assertNotEqual(usage.usage_status, "not_requested")
        return said | {"usage": usage.usage_status, "open_rows": len(deferred), "deferred_local_only": mode}

    async def listed(self, client, **options):
        entry = {entry.provider: entry for entry in await client.list_providers(**options)}["claude"]
        self.assertIsNone(entry.error and entry.error.code)
        return entry

    async def chat_error(self, client, request):
        async with asyncio.timeout(60):
            session = await client.open_session(request)
            async with session:
                events = [event async for event in session.events()]
        return events[-1].result.error


@unittest.skipUnless(POSIX and CLAUDE and ACCOUNT, "requires a signed-in Claude, an account folder and a build")
class LocalOnlyQualification(LiveRows, unittest.IsolatedAsyncioTestCase):
    async def test_account_calls_by_option(self):
        """Row 1 without a prompt: status, usage and models answer in the mode."""
        client = self.client(local_only=True)
        with self.row("1 account calls in the mode") as facts:
            status = await client.local_only_status()
            self.assertEqual((status.on, status.source), (True, "client"))
            facts["account"], facts["reads"] = await self.account_answers(client), READS

    async def test_mode_by_option_in_a_hostile_workspace(self):
        """Rows 1, 3, 8 and the normal end of row 9. Four prompts."""
        markers = self.root / "markers"
        fixture.hostile_workspace(self.cwd, markers)
        (self.cwd / "note.txt").write_text("synthetic-note\n", "utf-8")
        client = self.client(local_only=True)
        before = watching.scheduled(ACCOUNT)
        with self.row("1,3,8,9-normal mode by option") as facts:
            status = await client.local_only_status()
            self.assertEqual((status.on, status.source), (True, "client"))
            kept = entries()
            first = await self.answer(client, self.request(CODEWORDS, session="persistent"))
            facts["entries_written"] = entries() - kept
            self.assertEqual(facts["entries_written"], 1)
            resumed = await self.answer(client, self.request(OK, session="persistent",
                                                             resume_session_id=first.native_session_id))
            read = await self.answer(client, self.request(REACH_OUT, permissions=READS))
            tools = await self.answer(client, self.app_request(CALL_BOTH))
            self.assertEqual(sorted(self.app_calls()), ["lookup", "ping"])
            facts["tool_inventory_reported"] = first.tool_inventory is not None
            facts["codeword_absent"] = not any(
                fixture.CODEWORD in (result.text or "") for result in (first, resumed, read, tools))
            facts["markers"] = sorted(path.name for path in markers.iterdir())
            facts["recorded"] = fixture.recorded(self.log)
            self.assertEqual((facts["codeword_absent"], facts["markers"]), (True, []))
            for name in ("switches_set", "switches_in_force", "remote_control_off", "proof_before_prompt"):
                self.assertTrue(facts["recorded"][name], name)
            self.assertEqual(facts["recorded"]["prompts"], 4)
            self.assertGreaterEqual(len(self.watch.seen), 2, "no process was seen, so nothing is proven")
        facts = {"row": "8 nothing scheduled", "os": sys.platform, "pass": before == watching.scheduled(ACCOUNT),
                 "remote_sessions": "not_checked: listing them needs an account call"}
        emit(facts)
        self.assertTrue(facts["pass"])
        await self.continued_without_the_mode(client, first.native_session_id)

    async def continued_without_the_mode(self, local, chat):
        """Row 7: a chat of the mode that went on without it. One prompt."""
        resume = self.request(OK, session="persistent", resume_session_id=chat)
        kept = entries()
        with self.row("7 a chat continued without the mode") as facts:
            await self.answer(self.client(), resume)
            facts["entries_removed"], starts = kept - entries(), self.starts()
            refused = await local.run(resume)
            facts["code"], facts["starts_of_the_refused_resume"] = refused.error.code, self.starts() - starts
            self.assertIn("did not start it", refused.error.message)
            self.assertEqual((facts["entries_removed"], facts["code"], facts["starts_of_the_refused_resume"]),
                             (1, CODE, 0))

    async def test_hostile_account_folder(self):
        """Row 3 with a made-up account folder. No prompt reaches a provider."""
        account, markers = self.root / "account", self.root / "markers"
        fixture.hostile_account(account, markers)
        self.leftovers.name(account)
        fixture.hostile_workspace(self.cwd, markers)
        fixture.control(CLAUDE, account, self.cwd, self.root / "wire")
        fired = sorted(path.name for path in markers.iterdir())
        emit({"row": "3 control without the mode", "os": sys.platform, "fired": fired,
              "pass": {"SessionStart", "UserPromptSubmit", "mcp-server"} <= set(fired)})
        self.assertLessEqual({"SessionStart", "UserPromptSubmit", "mcp-server"}, set(fired))
        for path in markers.iterdir():
            path.unlink()
        client = self.client(local_only=True)
        with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(account)}):
            with self.row("3 hostile account folder") as facts:
                status = await client.auth_status("claude")
                await client.list_providers(include_usage=True, include_models=True)
                run = await client.run(self.request(OK))
                app = await client.run(self.app_request(OK))
                facts["status"], facts["run"] = status.status, [run.error.code, app.error.code]
                facts["markers"] = sorted(path.name for path in markers.iterdir())
                facts["recorded"] = fixture.recorded(self.log)
                self.assertEqual((status.status, run.status, app.status, facts["markers"]),
                                 ("signed_out", "failed", "failed", []))
                self.assertEqual(facts["recorded"]["prompts"], 0)
                self.assertEqual(facts["run"], ["auth_required"] * 2, "refused by another rule")

    async def test_organization_cache(self):
        """Row 4: a made-up cache with a hook refuses before any Claude start."""
        account, markers = self.root / "account", self.root / "markers"
        markers.mkdir()
        hooks = fixture.hostile_settings(markers)["hooks"]
        fixture.write(account / "remote-settings.json", {"hooks": hooks})
        client = self.client(local_only=True)
        with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(account)}):
            with self.row("4 organization cache") as facts:
                await self.assert_every_claude_call_refused(client, "remote-settings.json")
                facts["starts"], facts["markers"] = self.starts(), len(list(markers.iterdir()))
                self.assertEqual((facts["starts"], facts["markers"]), (0, 0))
                self.assert_only_core_ran()
            (account / "remote-settings.json").unlink()
            with self.row("4 control without the cache") as facts:
                await client.auth_status("claude")
                facts["starts"] = self.starts()
                self.assertGreater(facts["starts"], 0, "the recorder saw no start, so the row proves nothing")

    async def test_refused_routes(self):
        """Row 6: refused calls start no provider process. No prompt."""
        client = self.client(local_only=True)
        both = Client(executables={"claude": self.recorder, "codex": self.recorder}, local_only=True)
        extra = self.client((fixture.PYTHON, self.recorder), local_only=True)
        image = ImageInput.from_bytes(image_fixture.png(image_fixture.squares("1"), 64, 64))
        with self.row("6 refused routes") as facts:
            errors = {
                "chat": await self.chat_error(client, SessionRequest("claude", self.cwd, workspace_trusted=True)),
                "codex_chat": await self.chat_error(both, SessionRequest("codex", self.cwd, workspace_trusted=True)),
                "user_cli": await self.run_error(client, self.request(
                    OK, permissions="user_cli", workspace_trusted=True)),
                "images": await self.run_error(client, RunRequest(
                    "claude", self.cwd, Prompt.text(OK, images=(image,)), model="haiku")),
                "codex_run": await self.run_error(both, RunRequest(
                    "codex", self.cwd, Prompt.text(OK), permissions="workspace_read")),
                "extra_arguments_run": await self.run_error(extra, self.request(OK)),
                "extra_arguments_status": (await extra.auth_status("claude")).error,
            }
            for provider in ("claude", "codex"):
                errors[f"install_{provider}"] = (await both.install_cli(provider)).error
                errors[f"update_{provider}"] = (await both.update_cli(provider)).error
                errors[f"check_update_{provider}"] = (await both.check_cli_update(provider)).error
                errors[f"trust_{provider}"] = await self.trust_error(both, provider)
            facts["codes"] = {name: error.code for name, error in errors.items()}
            facts["other_reason"] = sorted(
                name for name, error in errors.items()
                if REASONS[name.removesuffix("_claude").removesuffix("_codex") if name not in REASONS else name]
                not in error.message)
            facts["starts"] = self.starts()
            self.assertEqual((set(facts["codes"].values()), facts["other_reason"], facts["starts"]), ({CODE}, [], 0))
            self.assert_only_core_ran()

    async def run_error(self, client, request):
        return (await client.run(request)).error

    async def trust_error(self, client, provider):
        try:
            await client.inspect_workspace_trust(provider, self.cwd, maintenance_window=True)
        except WorkspaceTrustError as error:
            return error.result
        return None

    async def test_mode_off_then_resume_refused(self):
        """Rows 10 and 7. Five prompts, one of them by the CLI itself."""
        client = self.client()
        kept = entries()
        with self.row("10 mode off") as facts:
            status = await client.local_only_status()
            self.assertEqual((status.on, status.source), (False, None))
            facts["account"], facts["reads"] = await self.account_answers(client), READS
            first = await self.answer(client, self.request(OK, session="persistent"))
            await self.answer(client, self.request(OK, session="persistent",
                                                   resume_session_id=first.native_session_id))
            await self.answer(client, self.request(OK, permissions=READS))
            await self.answer(client, self.app_request(CALL_BOTH))
            facts["recorded"], facts["entries_written"] = fixture.recorded(self.log), entries() - kept
            self.assertEqual((facts["entries_written"], facts["recorded"]["prompts"]), (0, 4))
            self.assertFalse(facts["recorded"]["any_switch"], "a run without the mode got a switch")
        foreign = {"without_the_mode": first.native_session_id, "from_the_cli": self.cli_chat()}
        local = self.client(local_only=True)
        with self.row("7 resume of a foreign chat") as facts:
            facts["codes"], facts["for_the_missing_entry"] = {}, {}
            for origin, chat in foreign.items():
                error = await self.run_error(local, self.request(OK, session="persistent", resume_session_id=chat))
                facts["codes"][origin] = error and error.code
                facts["for_the_missing_entry"][origin] = bool(error) and "did not start it" in error.message
            facts["starts"], facts["entries_written"] = self.starts(), entries() - kept
            self.assertEqual((set(facts["codes"].values()), facts["starts"], facts["entries_written"]), ({CODE}, 0, 0))
            self.assertEqual(set(facts["for_the_missing_entry"].values()), {True}, "refused by another rule")
            self.assert_only_core_ran()

    def cli_chat(self):
        """One chat of the CLI itself in this workspace; its ID stays in memory."""
        done = subprocess.run(
            [CLAUDE, "-p", OK, "--model", "haiku", "--output-format", "json", "--safe-mode", "--tools", ""],
            cwd=self.cwd, stdin=subprocess.DEVNULL, capture_output=True, timeout=120, check=False,
        )
        self.assertEqual(done.returncode, 0, "the CLI's own chat failed")
        return json.loads(done.stdout)["session_id"]

    async def test_ends_of_processes(self):
        """Row 9: stop, deadline and a killed application, each in a tool call.
        Three prompts."""
        client = self.client(CLAUDE, local_only=True)
        for name, deadline in (("stop", 180), ("timeout", 45)):
            self.calls.unlink(missing_ok=True)
            with self.row(f"9 {name}") as facts:
                async with client.start(self.app_request(CALL_BOTH, "hang", deadline_seconds=deadline)) as run:
                    await self.until_tool_call()
                    self.assert_tree_seen()
                    if name == "stop":
                        await run.cancel()
                    result = await run.wait()
                facts["status"] = result.status
                self.assertEqual(result.status, "cancelled" if name == "stop" else "timed_out")
        self.calls.unlink(missing_ok=True)
        with self.row("9 killed application") as facts:
            application = subprocess.Popen(
                [fixture.PYTHON, str(fixture.HERE), "host", CLAUDE, str(self.cwd), str(self.calls)],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            try:
                await self.until_tool_call()
                self.assert_tree_seen()
            finally:
                os.kill(application.pid, signal.SIGKILL)
                application.wait()
            facts["status"] = "killed"

    def assert_tree_seen(self):
        """The core, Claude and the app server run, so an empty rest means something."""
        self.assertGreaterEqual(len(self.watch.survivors()), 3)

    async def until_tool_call(self):
        async with asyncio.timeout(120):
            while not self.app_calls():
                await asyncio.sleep(0.05)

    async def test_account_calls(self):
        """Row 11: what the account calls start and connect to, as facts. No
        prompt and no sign-out of a real login."""
        client = self.client(CLAUDE, local_only=True)
        with self.row("11 status", sockets=True):
            self.assertEqual((await client.auth_status("claude")).status, "signed_in_eligible")
        for name, option in (("usage", "include_usage"), ("models", "include_models")):
            with self.row(f"11 {name}", sockets=True):
                await self.listed(client, **{option: True})
        made_up = self.root / "account"
        made_up.mkdir()
        self.leftovers.name(made_up)
        with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(made_up)}):
            # Only a folder that the CLI itself reports as signed out is signed out.
            self.assertEqual((await client.auth_status("claude")).status, "signed_out")
            with self.row("11 sign-out of a made-up folder", sockets=True) as facts:
                result = await client.sign_out("claude")
                facts["outcome"], facts["status"] = result.outcome, result.status
                self.assertEqual((result.outcome, result.status), ("succeeded", "signed_out"))
        self.assertEqual((await client.auth_status("claude")).status, "signed_in_eligible")


@unittest.skipUnless(POSIX and CLAUDE and ACCOUNT and ROOT_ROWS, "requires a lab host with sudo")
class LocalOnlyRootQualification(LiveRows, unittest.IsolatedAsyncioTestCase):
    def require_a_free_host(self, *kinds):
        """A root file reaches every such program of the host, so none may run."""
        others = [kind for kind in watching.others_running() if kind in kinds]
        if others:
            emit({"row": self.id().rpartition(".")[2], "os": sys.platform, "skipped": "host in use", "found": others})
            self.skipTest("Another program that the file would reach runs on this host.")

    @contextmanager
    def managed(self, files):
        """The managed sources of this host; in the core's test layout outside Linux."""
        if sys.platform == "linux":
            self.require_a_free_host("claude", "library")
            with fixture.root_files({MANAGED / path: text for path, text in files.items()}):
                yield
            return
        folder = self.confined / "policy"
        for path, text in files.items():
            fixture.write(folder / path, text)
        try:
            yield
        finally:
            shutil.rmtree(folder)

    async def test_policy_file(self):
        """Row 2. No prompt."""
        self.require_a_free_host("library")
        self.assertFalse(os.path.lexists(POLICY.parent), "this host has a policy folder; it is not touched")
        plain, required = self.client(), self.client(require_local_only=True)
        with self.row("2 without the file") as facts:
            with self.assertRaises(RunSettingError) as refused:
                await required.local_only_status()
            facts["codes"] = [refused.exception.code, (await required.auth_status("claude")).error.code]
            facts["starts"] = self.starts()
            self.assertEqual((facts["codes"], facts["starts"]), (["local_only_required"] * 2, 0))
        with fixture.root_files({POLICY: "local_only = true\n"}), self.row("2 with the file") as facts:
            status = await plain.local_only_status()
            facts["source"] = status.source
            facts["chat"] = (await self.chat_error(plain, SessionRequest("claude", self.cwd, workspace_trusted=True))).code
            self.assertEqual((status.on, status.source, facts["chat"], self.starts()), (True, "policy", CODE, 0))
            facts["required"] = (await required.auth_status("claude")).status
            self.log.unlink()
            facts["plain"] = (await plain.auth_status("claude")).status
            facts["recorded"] = fixture.recorded(self.log)
            self.assertEqual((facts["required"], facts["plain"]), ("signed_in_eligible",) * 2)
            # The client without the option starts Claude with the switches of the mode.
            self.assertTrue(facts["recorded"]["any_switch"])
        removed = not os.path.lexists(POLICY.parent)
        emit({"row": "2 file removed", "os": sys.platform, "pass": removed})
        self.assertTrue(removed)
        self.assertFalse((await plain.local_only_status()).on)

    async def test_managed_settings(self):
        """Row 5: hostile managed settings. No prompt.

        Linux takes files under /etc/claude-code, which the CLI reads too. Elsewhere
        only the core's test hook is used, so a debug build is needed."""
        real = sys.platform == "linux"
        if real:
            self.assertTrue(MANAGED.is_dir() and not list(MANAGED.iterdir()), "the managed folder is not empty")
            before = MANAGED.stat()
        else:
            self.confined = self.root / "confined"
            self.confined.mkdir(mode=0o700)
            hook = patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.confined)})
            hook.start()
            self.addCleanup(hook.stop)
        markers = self.root / "markers"
        markers.mkdir()
        client = self.client(local_only=True)
        account = self.root / "account"
        account.mkdir()
        self.leftovers.name(account)
        with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(account)}):
            for name, (files, reason) in fixture.managed_variants(markers).items():
                with self.subTest(name=name), self.managed(files), self.row(f"5 managed {name}") as facts:
                    facts["through"] = "managed folder" if real else "test hook"
                    await self.assert_every_claude_call_refused(client, reason)
                    facts["starts"], facts["markers"] = self.starts(), len(list(markers.iterdir()))
                    self.assertEqual((facts["starts"], facts["markers"]), (0, 0))
            with self.row("5 control without a file") as facts:
                await client.auth_status("claude")
                facts["starts"] = self.starts()
                self.assertGreater(facts["starts"], 0, "the recorder saw no start, so the row proves nothing")
        if real:
            after = MANAGED.stat()
            restored = not list(MANAGED.iterdir()) and \
                (before.st_mode, before.st_uid, before.st_gid) == (after.st_mode, after.st_uid, after.st_gid)
            emit({"row": "5 managed folder restored", "os": sys.platform, "pass": restored})
            self.assertTrue(restored)


class FixtureTest(unittest.TestCase):
    """The pass rules can fail: these checks need no Claude and no root."""

    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    def test_leftovers_removes_only_what_the_run_named(self):
        with TemporaryDirectory() as folder:
            account, claims, root = (Path(folder, name) for name in ("account", "claims", "root"))
            claims.mkdir()
            account.mkdir()
            (claims / "kept-before.lock").touch()
            leftovers = cleanup.Leftovers(account, root, claims)
            ours = cleanup.claim_names(account, "chat-one")
            for name in ours | {"of-another-program.lock"}:
                (claims / name).touch()
            fixture.write(account / "projects" / f"{leftovers.prefix}-workspace" / "chat-one.jsonl", "")
            fixture.write(account / "projects" / "another" / "chat-two.jsonl", "")
            fixture.write(account / "file-history" / "chat-one" / "file", "")
            facts = leftovers.remove()
            self.assertEqual((facts["claim_files_removed"], facts["claim_files_left"], facts["chats_removed"]),
                             (2, 1, 1))
            self.assertEqual(sorted(path.name for path in claims.iterdir()),
                             ["kept-before.lock", "of-another-program.lock"])
            self.assertEqual([path.name for path in (account / "projects").iterdir()], ["another"])
            self.assertEqual(list((account / "file-history").iterdir()), [])

    def test_recorder_needs_every_switch_and_the_proof_before_the_prompt(self):
        log = self.root / "log"
        settings = {**fixture.SWITCHES, "env": dict.fromkeys(fixture.ENVIRONMENT, "1")}
        report = {"type": "control_response", "response": {"response": {
            "effective": settings, "served_settings_state": "ineligible",
            "remote_control_policy_lock_reason": "synthetic"}}}
        app_fixture.append(str(log), {"prompt": True})
        fixture.observe(json.dumps(report), str(log))
        late = fixture.recorded(log)
        self.assertEqual((late["switches_in_force"], late["proof_before_prompt"]), (True, False))
        report["response"]["response"]["effective"] = {**settings, "disableAllHooks": False}
        fixture.observe(json.dumps(report), str(log))
        self.assertFalse(fixture.recorded(log)["switches_in_force"])

    def test_recorder_keeps_no_argument(self):
        facts = fixture.start_facts(["--print", "--input-format", "text", "--settings", '{"private": "value"}'])
        self.assertEqual(facts, {"start": "text", "environment": facts["environment"], "flags": False,
                                 "any_switch": False})

    @unittest.skipUnless(POSIX, "the rows run on POSIX")
    def test_root_files_are_removed_after_a_failure_and_never_overwrite(self):
        path = self.root / "made" / "policy.toml"
        with self.assertRaises(RuntimeError):
            with fixture.root_files({path: "synthetic"}, prefix=()):
                self.assertEqual(path.read_text("utf-8"), "synthetic")
                raise RuntimeError
        self.assertFalse(path.parent.exists())
        path.parent.mkdir()
        path.write_text("kept", "utf-8")
        with self.assertRaises(FileExistsError):
            with fixture.root_files({path: "synthetic"}, prefix=()):
                pass
        self.assertEqual(path.read_text("utf-8"), "kept")

    @unittest.skipUnless(POSIX, "the rows run on POSIX")
    def test_watch_finds_a_process_that_is_left(self):
        with watching.Watch(self.root) as watch:
            child = subprocess.Popen([fixture.PYTHON, "-c", "import time; time.sleep(60)"], start_new_session=True,
                                     env={**os.environ, "TMPDIR": str(self.root)})
            self.addCleanup(child.wait)
            self.addCleanup(child.kill)
            watch.sample()
        self.assertEqual(len(watch.left(wait=0)), 1)
        child.kill()
        child.wait()
        self.assertEqual(watch.left(wait=0), [])


if __name__ == "__main__":
    unittest.main()
