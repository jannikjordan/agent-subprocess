"""Every call uses the account folder the app set with CLAUDE_CONFIG_DIR and CODEX_HOME.

One `Client` serves every call of a test. Each call has the environment of its
own account: HOME=<account>, CODEX_HOME=<account>/.codex,
CLAUDE_CONFIG_DIR=<account>/.claude, XDG_CONFIG_HOME=<account>/.config, and a
workspace below <account>.
"""

import json
import os
import re
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from unittest import IsolatedAsyncioTestCase, skipIf
from unittest.mock import patch

from _binaries import fake_cli, needs_debug_core, real_core
from _rule_launches import _IMAGE_CASE, _app_script, _app_tools, _claude, _codex, _entries
from _rule_usage import _RESETS, _STORED_ACCOUNT
from _rule_usage import _claude as claude_usage
from _rule_usage import _codex as codex_usage
from _rule_values import _CLAUDE_ACCOUNT, CASES
from _rule_values import scenario as provider_scenario
from _scenarios import (
    ScopedCoreTestMixin,
    install_sidecar,
    workspace_directory,
    write_scenario,
)
from agent_subprocess import AppToolsConfig, Client, Prompt, RunRequest, RunSettingError, SessionRequest

VARIABLES = {"claude": "CLAUDE_CONFIG_DIR", "codex": "CODEX_HOME"}
FOLDERS = {"claude": ".claude", "codex": ".codex"}
# Workspace reads exist on macOS only.
RESTRICTED = ("prompt_only", "workspace_read") if sys.platform == "darwin" else ("prompt_only",)
# The core's private folders differ from launch to launch.
_PRIVATE = re.compile(r"""[^"'=]*provider-cli-[a-z]+-\d+-[0-9a-f]+-\d+[^"',]*""")


@needs_debug_core
class AccountFolderTest(ScopedCoreTestMixin, IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        await super().asyncSetUp()
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.binaries = {provider: self.root / (provider + fake_cli().suffix) for provider in VARIABLES}
        for provider in VARIABLES:
            self.script(provider, provider_scenario(provider, CASES["clis"]["current"]))
        self.client = Client(executables=self.binaries)

    def script(self, provider, scenario):
        """Set what the CLI of `provider` does from now on."""
        scenario = json.loads(json.dumps(scenario))
        scenario["record_env"] = [*VARIABLES.values(), "ANTHROPIC_CONFIG_DIR"]
        if provider == "claude":
            account = scenario.setdefault("account", {"result": _CLAUDE_ACCOUNT})
            # A CLI reports the folder it was given, else its default one.
            result = {key: value for key, value in account["result"].items() if key != "configDirectory"}
            if not os.environ.get(VARIABLES["claude"]):
                result["configDirectory"] = str(Path(os.environ.get("HOME", "")) / FOLDERS["claude"])
            account.update(result=result, report_config_dir=True)
        binary = self.binaries[provider]
        if binary.exists():
            write_scenario(binary.with_name(binary.name + ".scenario.json"), scenario,
                           f"{provider}.observations.jsonl")
        else:
            install_sidecar(fake_cli(), binary, scenario, f"{provider}.observations.jsonl")

    def account(self, name):
        """The home of one account. Its workspace is the one the next calls use."""
        home = self.root / name
        for folder in (*FOLDERS.values(), ".config", "work"):
            (home / folder).mkdir(parents=True, exist_ok=True)
        self.workspace = home / "work"
        return home

    @contextmanager
    def environment(self, home, **folders):
        """The app's environment for one call. A `None` folder is unset."""
        values = {VARIABLES[provider]: str(home / FOLDERS[provider]) for provider in VARIABLES}
        values.update({VARIABLES[provider]: value for provider, value in folders.items()})
        with patch.dict(os.environ, {
            "HOME": str(home), "USERPROFILE": str(home), "XDG_CONFIG_HOME": str(home / ".config"),
            # Windows finds folders past HOME.
            "APPDATA": str(home), "LOCALAPPDATA": str(home),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
            **{name: value for name, value in values.items() if value is not None},
        }):
            for name, value in values.items():
                if value is None:
                    os.environ.pop(name, None)
            yield

    async def recorded(self, provider, call):
        """(what `call` returned or raised, the launches it made of `provider`'s CLI)."""
        before = len(self.launched(provider))
        try:
            result = await call()
        except Exception as error:
            result = error
        return result, self.launched(provider)[before:]

    def launched(self, provider):
        """A close can outrun the fake's last frame, which it records as a failure. What a call
        returned is asserted on its own, so only the launches count here."""
        return [entry for entry in _entries(self.root / f"{provider}.observations.jsonl") if "argv" in entry]

    def run_request(self, provider, permissions, **fields):
        return RunRequest(provider, str(self.workspace), Prompt.text("Synthetic."), permissions=permissions,
                          deadline_seconds=30, **fields)

    async def run_to_end(self, request):
        return await self.client.run(request)

    async def chat(self, request):
        async with await self.client.open_session(request) as session:
            events = session.events()
            async for event in events:
                if event.kind in ("session", "finished"):
                    break
            await session.send("Synthetic.")
            turn = None
            async for turn in events:
                if turn.kind in ("turn_finished", "finished"):
                    break
            self.assertEqual((turn.kind, turn.outcome), ("turn_finished", "completed"))
            await session.close()
            async for event in events:
                pass

    def app_tools(self):
        """The app's own server, which must not get the account folder."""
        recorder = SimpleNamespace(fake=fake_cli(), workspace=self.workspace)
        config = _app_tools(recorder, self.root)
        server = json.loads((self.root / "server.json").read_text("utf-8"))
        server["record_env"] = list(VARIABLES.values())
        write_scenario(self.root / "server.json", server, "server.observations.jsonl")
        return AppToolsConfig(config.command, args=config.args, allowed_tools=("ping",))

    async def inventory(self):
        """Both providers at once, so both CLIs answer as for a run."""
        for provider in VARIABLES:
            self.script(provider, provider_scenario(provider, CASES["clis"]["current"]))
        return await self.client.list_providers(operation="run")

    def calls(self, home):
        """Every way one account calls a CLI: (provider, name, scenario, call)."""
        recorder = SimpleNamespace(workspace=self.workspace, root=self.root, fake=fake_cli())

        def reporting(scenario):
            """The dialogue's handshake names the folder the CLI was given."""
            named = json.dumps(str(self.root / "home" / ".codex"))
            usage = json.dumps(str(self.workspace.parent / "home" / ".codex"))
            text = json.dumps(scenario).replace(named, '{"$var": "codex_home"}')
            return json.loads(text.replace(usage, '{"$var": "codex_home"}'))

        for provider in VARIABLES:
            plain = provider_scenario(provider, CASES["clis"]["current"])
            yield provider, "auth_status", None, lambda provider=provider: self.client.auth_status(provider)
            yield provider, "inventory", plain, self.inventory
            for permissions in RESTRICTED:
                request = self.run_request(provider, permissions)
                yield provider, permissions, plain, lambda request=request: self.run_to_end(request)
        app = {**_claude(recorder, "manual"),
               "session": {"allow_unexpected": True, "script": _app_script(self.workspace)}}
        apps = self.app_tools()
        run = self.run_request("claude", "app_tools", app_tools=apps)
        yield "claude", "app tool run", app, lambda: self.run_to_end(run)
        opened = SessionRequest("claude", str(self.workspace), permissions="app_tools", app_tools=apps,
                                session="ephemeral")
        yield "claude", "app tool chat", app, lambda: self.chat(opened)
        image = json.loads(_IMAGE_CASE.read_text("utf-8"))["fake"]["codex"]
        yield "codex", "image run", image, lambda: self.run_to_end(RunRequest(
            "codex", str(self.workspace), Prompt.text("Synthetic task input."), native_tools=["image_generation"],
            artifact_dir=str(self.workspace), deadline_seconds=30))
        for provider in VARIABLES:
            guarded = self.run_request(provider, "prompt_only", max_used_percent={"weekly": 90})
            usage = (claude_usage(home, 10) if provider == "claude"
                     else reporting(codex_usage(self.workspace, 10)))
            yield provider, "guarded run", usage, lambda guarded=guarded: self.run_to_end(guarded)
            configured = (_claude(recorder, "manual") if provider == "claude"
                          else reporting(_codex(recorder, "run", [], ephemeral=True)))
            request = self.run_request(provider, "user_cli", workspace_trusted=True)
            yield provider, "configured run", configured, lambda request=request: self.run_to_end(request)
        for provider in VARIABLES:
            scenario = (_claude(recorder, "manual") if provider == "claude"
                        else reporting(_codex(recorder, "open_session", [], ephemeral=True)))
            chat = SessionRequest(provider, str(self.workspace), workspace_trusted=True, session="ephemeral")
            yield provider, "chat", scenario, lambda chat=chat: self.chat(chat)

    def usage_record(self, home):
        """What Claude Code keeps about the account, which a guarded run reads."""
        cached = {"accountUuid": "synthetic-account", "fetchedAtMs": int(time.time() * 1000),
                  "utilization": {"seven_day": {"utilization": 10, "resets_at": _RESETS}}}
        record = {"oauthAccount": _STORED_ACCOUNT, "cachedUsageUtilization": cached}
        (home / ".claude" / ".claude.json").write_text(json.dumps(record), "utf-8")

    def host_auth_scenario(self, provider):
        from test_host_auth import ELIGIBLE, HANDSHAKE, read_account
        if provider == "claude":
            return {"version": CASES["clis"]["current"]["claude"], "account": {"result": _CLAUDE_ACCOUNT}}
        return {"version": CASES["clis"]["current"]["codex"],
                "session": {"script": [*HANDSHAKE, *read_account(2, ELIGIBLE)]}}

    def assert_folder(self, rows, provider, expected, name):
        self.assertTrue(rows, name)
        for row in rows:
            self.assertEqual(row["env"][VARIABLES[provider]], expected, f"{provider} {name}: {row['argv']}")

    async def assert_every_call_uses(self, home, **folders):
        for provider, name, scenario, call in self.calls(home):
            with self.environment(home, **folders):
                self.script(provider, scenario or self.host_auth_scenario(provider))
                self.usage_record(home)
                result, rows = await self.recorded(provider, call)
            self.assertNotIsInstance(result, Exception, f"{provider} {name}")
            for entry in result if name == "inventory" else [result]:
                self.assertIsNone(getattr(entry, "error", None), f"{provider} {name}: {entry}")
            expected = folders.get(provider, str(home / FOLDERS[provider]))
            self.assert_folder(rows, provider, expected or None, name)

    async def test_each_call_uses_the_folder_of_its_own_account(self):
        for name in ("one", "two", "one"):
            await self.assert_every_call_uses(self.account(name))
        # Windows reports the pipe that the core closes at the end as a failed read of the fake server.
        servers = [row for row in _entries(self.root / "server.observations.jsonl") if "env" in row]
        self.assertTrue(servers)
        for row in servers:
            self.assertEqual(row["env"], dict.fromkeys(VARIABLES.values()))

    async def test_unset_and_empty_variables_stay_out_of_restricted_launches(self):
        home = self.account("one")
        for value in (None, ""):
            for provider, name, scenario, call in self.calls(home):
                if name not in ("prompt_only", "workspace_read", "inventory", "app tool run", "app tool chat"):
                    continue
                with self.subTest(provider=provider, call=name, value=value), \
                        self.environment(home, claude=value, codex=value):
                    self.script(provider, scenario)
                    result, rows = await self.recorded(provider, call)
                    self.assertNotIsInstance(result, Exception)
                    self.assertIsNone(getattr(result, "error", None))
                    self.assert_folder(rows, provider, None, name)

    async def restricted_calls(self, provider):
        """auth_status and a run of `provider`, with the launches of each."""
        self.script(provider, self.host_auth_scenario(provider))
        status = await self.recorded(provider, lambda: self.client.auth_status(provider))
        self.script(provider, provider_scenario(provider, CASES["clis"]["current"]))
        request = self.run_request(provider, "prompt_only")
        return status, await self.recorded(provider, lambda: self.run_to_end(request))

    async def assert_status_and_run_get(self, home, provider, configured, expected):
        with self.environment(home, **{provider: configured}):
            for result, rows in await self.restricted_calls(provider):
                self.assertNotIsInstance(result, Exception, provider)
                self.assertIsNone(result.error, provider)
                self.assert_folder(rows, provider, expected, "status and run")

    async def test_a_relative_folder_counts_from_the_apps_working_directory(self):
        home = self.account("one")
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(home)
        for provider, folder in FOLDERS.items():
            with self.subTest(provider=provider):
                await self.assert_status_and_run_get(home, provider, folder, str(home / folder))

    @skipIf(sys.platform == "win32", "a symbolic link needs a privilege on Windows")
    async def test_sign_in_status_and_runs_get_the_same_string_for_a_linked_folder(self):
        home = self.account("one")
        for provider, folder in FOLDERS.items():
            link = self.root / f"{provider}-link"
            link.symlink_to(home / folder, target_is_directory=True)
            with self.subTest(provider=provider):
                await self.assert_status_and_run_get(home, provider, str(link), str(home / folder))
        for provider, name, scenario, call in self.calls(home):
            if name != "chat":
                continue
            with self.subTest(provider=provider, call=name), \
                    self.environment(home, **{provider: str(self.root / f"{provider}-link")}):
                self.script(provider, scenario)
                result, rows = await self.recorded(provider, call)
                self.assertNotIsInstance(result, Exception)
                self.assert_folder(rows, provider, str(home / FOLDERS[provider]), name)
                self.assertIn("help", [row["kind"] for row in rows])
        script = {**self.host_auth_scenario("claude"), "logout": {"expect_argv": ["auth", "logout"]}}
        with self.environment(home, claude=str(self.root / "claude-link")):
            self.script("claude", script)
            _, rows = await self.recorded("claude", lambda: self.client.sign_out("claude"))
        self.assertIn(["auth", "logout"], [row["argv"] for row in rows])
        self.assert_folder(rows, "claude", str(home / ".claude"), "sign-out")

    async def assert_refused(self, home, provider, folder, message):
        self.script(provider, provider_scenario(provider, CASES["clis"]["current"]))
        request = self.run_request(provider, "prompt_only")
        with self.environment(home, **{provider: folder}):
            result, rows = await self.recorded(provider, lambda: self.run_to_end(request))
            entries, probes = await self.recorded(provider, lambda: self.client.list_providers(operation="run"))
        error = result if isinstance(result, RunSettingError) else result.error
        self.assertEqual((error.code, str(getattr(error, "message", error))), ("unsupported_setting", message))
        self.assertEqual((rows, probes), ([], []))
        entry = next(entry for entry in entries if entry.provider == provider)
        self.assertEqual(entry.error.message, message)

    async def test_a_folder_that_sign_in_refuses_is_refused(self):
        home = self.account("one")
        file = self.root / "file"
        file.write_text("", "utf-8")
        await self.assert_refused(home, "codex", str(self.root / "absent"),
                                  "The Codex credential store could not be bound.")
        await self.assert_refused(home, "claude", str(file / "folder"),
                                  "Claude Code's credential store could not be bound.")

    @skipIf(sys.platform == "win32", "Windows names are UTF-16")
    async def test_a_folder_that_is_not_unicode_is_refused(self):
        home = self.account("one")
        folder = os.fsdecode(os.fsencode(self.root) + b"/\xff")
        for provider, variable in VARIABLES.items():
            with self.subTest(provider=provider):
                await self.assert_refused(home, provider, folder, f"{variable} must be valid Unicode.")
        # Codex ignores such a value, so no route may fall back to its default folder.
        for name, call in (("chat", lambda: self.chat(SessionRequest(
                               "codex", str(self.workspace), workspace_trusted=True, session="ephemeral"))),
                           ("configured run", lambda: self.run_to_end(
                               self.run_request("codex", "user_cli", workspace_trusted=True)))):
            with self.subTest(call=name), self.environment(home, codex=folder):
                result, rows = await self.recorded("codex", call)
            error = getattr(result, "failure", None) or getattr(result, "error", None) or result
            self.assertIn("CODEX_HOME must be valid Unicode.", str(getattr(error, "message", error)), name)
            self.assertEqual(rows, [], name)

    def altered(self, provider, change):
        """Script a plain run whose account reply `change` edits."""
        self.script(provider, provider_scenario(provider, CASES["clis"]["current"]))
        path = self.binaries[provider].with_name(self.binaries[provider].name + ".scenario.json")
        script = json.loads(path.read_text("utf-8"))
        change(script["account"])
        path.write_text(json.dumps(script), "utf-8")

    async def assert_no_prompt(self, home, provider, expected):
        request = self.run_request(provider, "prompt_only")
        with self.environment(home):
            result, rows = await self.recorded(provider, lambda: self.run_to_end(request))
            entries = await self.client.list_providers(operation="run")
        self.assertIsNotNone(result.error)
        self.assertEqual((result.error.code, result.error.message), expected)
        self.assertNotIn("run", [row["kind"] for row in rows])
        entry = next(entry for entry in entries if entry.provider == provider)
        self.assertEqual((entry.error.message, entry.auth_status), (expected[1], "unknown"))

    async def test_a_cli_that_uses_another_folder_gets_no_prompt(self):
        other, home = self.account("two"), self.account("one")
        different = ("core_error", "The provider reported a different session store.")
        signed_out = {"account": None, "requiresOpenaiAuth": True}
        api_key = {"account": {"type": "apiKey"}, "requiresOpenaiAuth": True}
        for reply in (None, signed_out, api_key):
            def change(account, reply=reply):
                account["codex_home"] = str(other / ".codex")
                account["result"] = reply or account["result"]
            self.altered("codex", change)
            with self.subTest(provider="codex", reply=reply):
                await self.assert_no_prompt(home, "codex", different)
        self.altered("claude", lambda account: account["result"].update(configDirectory=str(other / ".claude")))
        with self.subTest(provider="claude"):
            await self.assert_no_prompt(home, "claude", different)

    @staticmethod
    def silence(account):
        account.pop("report_config_dir")
        account["result"].pop("configDirectory", None)

    async def test_a_cli_that_reports_no_folder_gets_no_prompt(self):
        home = self.account("one")
        unverified = ("auth_check_failed", "The provider CLI could not verify subscription sign-in.")
        for provider, change in (("codex", lambda account: account.update(codex_home=None)),
                                 ("claude", self.silence)):
            self.altered(provider, change)
            with self.subTest(provider=provider):
                await self.assert_no_prompt(home, provider, unverified)

    @skipIf(sys.platform == "win32", "a symbolic link needs a privilege on Windows")
    async def test_a_folder_not_yet_created_is_known_by_another_spelling(self):
        home = self.account("one")
        link = self.root / "home-link"
        link.symlink_to(home, target_is_directory=True)
        self.altered("claude", lambda account: account["result"].update(configDirectory=str(link / "fresh")))
        request = self.run_request("claude", "prompt_only")
        with self.environment(home, claude=str(home / "fresh")):
            result, rows = await self.recorded("claude", lambda: self.run_to_end(request))
        self.assertIsNone(result.error)
        self.assert_folder(rows, "claude", str(home / "fresh"), "run")

    async def test_a_folder_the_cli_creates_during_a_call_works(self):
        home = self.account("one")
        recorder = SimpleNamespace(workspace=self.workspace, root=self.root, fake=fake_cli())
        app = {**_claude(recorder, "manual"),
               "session": {"allow_unexpected": True, "script": _app_script(self.workspace)}}
        opened = SessionRequest("claude", str(self.workspace), permissions="app_tools",
                                app_tools=self.app_tools(), session="ephemeral")
        run = self.run_request("claude", "prompt_only")
        plain = provider_scenario("claude", CASES["clis"]["current"])
        for name, scenario, steps, call in (
                ("prompt_only", plain, ("run", "steps"), lambda: self.run_to_end(run)),
                ("app tool chat", app, ("session", "script"), lambda: self.chat(opened))):
            fresh = home / f"fresh {name}"
            scenario = json.loads(json.dumps(scenario))
            section, key = steps
            # The fake only makes folders below its own.
            scenario[section][key].insert(0, {"mkdir": fresh.relative_to(self.root).as_posix()})
            with self.subTest(call=name), self.environment(home, claude=str(fresh)):
                self.script("claude", scenario)
                result, rows = await self.recorded("claude", call)
                self.assertNotIsInstance(result, Exception)
                self.assertIsNone(getattr(result, "error", None))
                self.assertTrue(fresh.is_dir())
                self.assert_folder(rows, "claude", str(fresh), name)

    async def test_the_folder_changes_no_isolation_flag_and_no_private_profile(self):
        home = self.account("one")
        for provider, name, scenario, _ in self.calls(home):
            if name not in ("prompt_only", "workspace_read", "app tool run"):
                continue
            seen = []
            for folders in ({"claude": None, "codex": None}, {}):
                call = next(call for who, what, _, call in self.calls(home) if (who, what) == (provider, name))
                with self.environment(home, **folders):
                    self.script(provider, scenario)
                    _, rows = await self.recorded(provider, call)
                seen.append([_PRIVATE.sub("$private", json.dumps(row["argv"])) for row in rows])
                if provider == "claude":
                    profiles = {row["env"]["ANTHROPIC_CONFIG_DIR"] for row in rows if row["kind"] != "version"}
                    self.assertTrue(profiles - {None}, name)
                    self.assertNotIn(str(home / ".claude"), profiles)
            self.assertEqual(sorted(seen[0]), sorted(seen[1]), f"{provider} {name}")
