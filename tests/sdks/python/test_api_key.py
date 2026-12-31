"""A Claude run with an API key, through the public client.

The fake CLI answers as Claude Code 2.1.358 does for a key. Every test uses a
made-up key and looks for it in whatever the library shows.
"""

import asyncio
import copy
import dataclasses
import json
import logging
import os
import pickle
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _repository import CURRENT
from _scenarios import install_sidecar, workspace_directory
from agent_subprocess import (ApiKeyAuth, Client, Prompt, RunRequest, RunSettingError, Session)

KEY = "made-up-api-key-that-must-not-show"
MARK = "made-up-api-key"
PROMPT = "Synthetic."
SESSION = "00000000-0000-4000-8000-0000000000aa"
ACCOUNT = {"loggedIn": True, "authMethod": "api_key", "apiProvider": "firstParty",
           "apiKeySource": "ANTHROPIC_API_KEY"}
NAMED = {"tokenSource": "none", "apiKeySource": "ANTHROPIC_API_KEY", "apiProvider": "firstParty"}
VARIABLES = ["ANTHROPIC_API_KEY", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"]


def reported(state: str) -> dict:
    return {"send": {"type": "command_lifecycle", "command_uuid": {"$var": "prompt"}, "state": state,
                     "session_id": SESSION}}


def script(account: dict = NAMED, *, failure: tuple[str, int, str] | None = None) -> list:
    """The answering process; `failure` is (category, status, text) of a refused request."""
    init = {"type": "system", "subtype": "init", "session_id": SESSION, "model": "claude-haiku-synthetic",
            "tools": [], "mcp_servers": [], "apiKeySource": "ANTHROPIC_API_KEY", "permissionMode": "dontAsk",
            "slash_commands": [], "skills": [], "agents": ["general-purpose"], "plugins": []}
    result = {"type": "result", "subtype": "success", "is_error": False, "session_id": SESSION, "num_turns": 1,
              "result": "Synthetic answer", "user_message_uuid": {"$var": "prompt"}, "total_cost_usd": 0.001,
              "usage": {"input_tokens": 1, "output_tokens": 1,
                        "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
    answer = [{"send": init}]
    if failure is not None:
        category, status, text = failure
        answer.append({"send": {"type": "assistant", "error": category, "session_id": SESSION,
                                "parent_tool_use_id": None, "message": {
                                    "role": "assistant", "model": "<synthetic>",
                                    "content": [{"type": "text", "text": text}]}}})
        result.update(is_error=True, result=text, api_error_status=status)
    return [
        {"expect": {"type": "control_request", "request": {"subtype": "initialize"}},
         "capture": {"id": "/request_id"}},
        {"send": {"type": "system", "subtype": "ui_invalidate", "event": "ui.render"}},
        {"send": {"type": "control_response", "response": {
            "request_id": {"$var": "id"}, "subtype": "success",
            "response": {"remote_control_available": False, "commands": [], "account": account}}}},
        {"expect": {"type": "user"}, "capture": {"prompt": "/uuid"}},
        reported("queued"), reported("started"), *answer, {"send": result}, reported("completed"),
    ]


class Type(unittest.TestCase):
    def test_the_key_has_no_text_form(self):
        auth = ApiKeyAuth(KEY)
        run = RunRequest("claude", ".", Prompt.text(PROMPT), auth=auth)
        for shown in (repr(auth), str(auth), repr(run), str(dataclasses.asdict(run)), str(vars(type(auth)))):
            self.assertNotIn(MARK, shown)
        self.assertIs(copy.copy(auth), auth)
        self.assertIs(copy.deepcopy(auth), auth)
        for value in (auth, run):
            with self.assertRaises(TypeError) as raised:
                pickle.dumps(value)
            self.assertNotIn(MARK, str(raised.exception))

    def test_only_a_text_or_a_callable(self):
        for value in (None, 7, b"key"):
            with self.assertRaises(TypeError):
                ApiKeyAuth(value)

    def test_a_request_without_auth_runs_on_the_plan(self):
        self.assertEqual(RunRequest("claude", ".", Prompt.text(PROMPT)).auth, "subscription")


class OlderCore(unittest.IsolatedAsyncioTestCase):
    """A core without the feature would pass over `auth` and run on the plan."""

    @unittest.skipIf(os.name == "nt", "The stand-in core is a script.")
    async def test_it_is_refused_and_never_sees_the_key(self):
        with tempfile.TemporaryDirectory() as folder:
            core, seen = Path(folder, "core"), Path(folder, "seen")
            hello = {"type": "hello", "protocol": 1, "core_version": "0.24.0", "features": list(CURRENT)}
            core.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            f"print(json.dumps({hello!r}), flush=True)\n"
                            f"open({str(seen)!r}, 'a').write(sys.stdin.read())\n")
            core.chmod(0o700)
            request = RunRequest("claude", folder, Prompt.text(PROMPT), auth=ApiKeyAuth(KEY))
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(core)}):
                results = [await Client().run(request), await Session(request, None).wait()]
            for result in results:
                self.assertEqual((result.status, result.error.code), ("failed", "unsupported_setting"), result)
                self.assertIn("takes no API key", result.error.message)
            self.assertEqual(seen.read_text() if seen.exists() else "", "")


class _Runs(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        real_core()
        self.folder = Path(self.enterContext(workspace_directory())).resolve()
        self.workspace, self.store = self.folder / "workspace", self.folder / "store"
        self.workspace.mkdir()
        self.store.mkdir(mode=0o700)
        self.launcher = self.folder / ("claude.exe" if os.name == "nt" else "claude")
        # A key or proxy of the surrounding environment must not reach Claude.
        self.enterContext(patch.dict(os.environ, {
            "CLAUDE_CONFIG_DIR": str(self.store), "ANTHROPIC_API_KEY": "surrounding-value",
            "ANTHROPIC_AUTH_TOKEN": "surrounding-value", "ANTHROPIC_BASE_URL": "http://127.0.0.1:9"}))

    def install(self, steps: list, account: dict = ACCOUNT) -> Client:
        install_sidecar(fake_cli(), self.launcher, {
            "version": "2.1.358 (Claude Code)",
            "account": {"result": {**account, "configDirectory": str(self.store)}},
            "session": {"script": steps}, "record_env": [*VARIABLES, "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"],
        }, "observations.jsonl")
        return Client(executables={"claude": str(self.launcher)})

    def request(self, **more) -> RunRequest:
        more.setdefault("auth", ApiKeyAuth(KEY))
        return RunRequest("claude", str(self.workspace), Prompt.text(PROMPT), **more)

    def observed(self) -> list[dict]:
        path = self.folder / "observations.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def prompts(self) -> int:
        return sum(row.get("received", {}).get("type") == "user" for row in self.observed())

    async def run_once(self, client: Client, request: RunRequest):
        """The result, after the key was searched for in everything the run left."""
        with self.assertLogs("agent_subprocess", logging.DEBUG) as logs:
            logging.getLogger("agent_subprocess").debug("start")
            async with client.start(request) as session:
                events = [event async for event in session.events()]
                result = await session.wait()
        shown = [repr(result), repr(events), repr(session), *logs.output, *map(repr, logs.records)]
        for text in shown:
            self.assertNotIn(MARK, text)
        self.assert_isolated()
        return result

    def assert_isolated(self):
        """Only the status check and the answering process hold the key, and no argument or file does."""
        for row in self.observed():
            if "argv" not in row:
                continue
            self.assertNotIn(MARK, json.dumps(row["argv"]))
            probe = {"--help", "--version"} & set(row["argv"])
            env = row.get("env", {})
            self.assertEqual(env.get("ANTHROPIC_API_KEY") == KEY, not probe, row)
            self.assertNotEqual(env.get("ANTHROPIC_API_KEY"), "surrounding-value")
            self.assertIsNone(env.get("ANTHROPIC_AUTH_TOKEN"))
            self.assertIsNone(env.get("ANTHROPIC_BASE_URL"))
        for path in self.folder.rglob("*"):
            if path.is_file() and path.name != "observations.jsonl":
                self.assertNotIn(MARK.encode(), path.read_bytes(), path)


class Runs(_Runs):
    async def test_a_run_uses_the_key(self):
        result = await self.run_once(self.install(script()), self.request())
        self.assertEqual((result.status, result.error), ("succeeded", None))
        self.assertEqual((result.auth_source, result.text), ("api_key", "Synthetic answer"))
        self.assertEqual(result.usage_readings, ())
        self.assertEqual(self.prompts(), 1)

    async def test_a_callable_is_asked_once_for_each_run(self):
        asked = []

        def key():
            asked.append(True)
            return KEY

        client = self.install(script())
        await self.run_once(client, self.request(auth=ApiKeyAuth(key)))
        self.assertEqual(len(asked), 1)

    async def test_a_callable_that_fails_tells_nothing(self):
        def key():
            raise RuntimeError(KEY)

        client = self.install(script())
        with self.assertRaises(RunSettingError) as raised:
            await client.run(self.request(auth=ApiKeyAuth(key)))
        self.assertNotIn(MARK, f"{raised.exception!r} {raised.exception.__cause__!r}")
        self.assertIsNone(raised.exception.__context__)
        self.assertEqual(self.observed(), [])

    async def test_a_persistent_run_and_its_resume_name_the_key(self):
        client = self.install(script())
        first = await self.run_once(client, self.request(session="persistent"))
        self.assertEqual(first.status, "succeeded", first.error)
        again = self.request(session="persistent", resume_session_id=first.native_session_id)
        second = await self.run_once(client, again)
        self.assertEqual((second.status, second.auth_source), ("succeeded", "api_key"), second.error)

    async def test_every_opt_in_of_a_run(self):
        schema = {"type": "object", "properties": {"n": {"type": "integer"}},
                  "required": ["n"], "additionalProperties": False}
        steps = script()
        for step in steps:
            record = step.get("send", {})
            if record.get("subtype") == "init":
                record["tools"] = ["StructuredOutput"]
            if record.get("type") == "result":
                record["structured_output"] = {"n": 1}
        result = await self.run_once(self.install(steps), self.request(output_schema=schema, tags={"a": "b"}))
        self.assertEqual((result.status, result.structured_output), ("succeeded", {"n": 1}), result.error)

    async def test_another_sign_in_sends_no_prompt(self):
        plan = {"apiProvider": "firstParty", "subscriptionType": "Claude Max"}
        client = self.install(script(plan))
        result = await self.run_once(client, self.request())
        self.assertEqual((result.status, result.error.code, result.auth_source), ("failed", "auth_mismatch", None))
        self.assertEqual(self.prompts(), 0)

    async def test_a_refusal_of_the_provider(self):
        cases = (("authentication_failed", 401, "Invalid API key", "credentials_refused"),
                 ("billing_error", 402, "Credit balance is too low", "credit_exhausted"),
                 ("unknown", 402, "API Error: 402 status code (no body)", "provider_error"))
        for category, status, text, code in cases:
            with self.subTest(code):
                client = self.install(script(failure=(category, status, text)))
                result = await self.run_once(client, self.request())
                self.assertEqual((result.error.code, result.auth_source), (code, "api_key"), result.error)

    async def test_a_stop_and_a_timeout(self):
        silent = [script()[0], {"sleep_ms": 30_000}]
        client = self.install(silent)
        result = await self.run_once(client, self.request(deadline_seconds=5))
        self.assertEqual(result.status, "timed_out", result.error)
        async with client.start(self.request()) as session:
            await asyncio.sleep(2)
            await session.cancel()
            result = await session.wait()
        self.assertEqual(result.status, "cancelled", result.error)
        self.assertEqual(self.prompts(), 0)
        self.assert_isolated()

    async def test_a_key_that_is_no_key_starts_nothing_and_is_not_repeated(self):
        client = self.install(script())
        for value in (KEY + "\n", " " + KEY, KEY + " ", KEY + "\x00", KEY + "\u00e9", "", MARK * 500):
            with self.subTest(length=len(value), end=ascii(value[-1:])):
                result = await client.run(self.request(auth=ApiKeyAuth(value)))
                self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"), result.error)
                self.assertIn("printable ASCII", result.error.message)
                self.assertNotIn(MARK, repr(result))
        self.assertEqual(self.observed(), [])

    async def test_a_key_that_no_frame_can_hold_is_not_repeated(self):
        client = self.install(script())
        for name, value in (("surrogate", KEY + "\udcff"), ("too long for a frame", MARK * 700_000)):
            with self.subTest(name):
                result = await client.run(self.request(auth=ApiKeyAuth(value)))
                self.assertEqual((result.status, result.error.code), ("failed", "invalid_request"), result.error)
                self.assertNotIn(MARK, repr(result))
        self.assertEqual(self.observed(), [])

    async def test_local_calls_only_refuses_a_key_before_a_start(self):
        self.install(script())
        client = Client(executables={"claude": str(self.launcher)}, local_only=True)
        result = await client.run(self.request())
        self.assertEqual(result.error.code, "local_only_refused", result.error)
        self.assertEqual(self.observed(), [])

    async def test_other_routes_are_refused_before_a_start(self):
        client = self.install(script())
        refused = (
            {"max_used_percent": {"weekly": 50}},
            {"permissions": "workspace_read"},
            {"permissions": "user_cli", "workspace_trusted": True},
            {"native_tools": ("web_search",)},
        )
        codex = dataclasses.replace(self.request(), provider="codex")
        for request in (*(self.request(**more) for more in refused), codex):
            with self.subTest(request=request):
                with self.assertRaises(RunSettingError) as raised:
                    await client.run(request)
                self.assertEqual(raised.exception.code, "unsupported_setting")
                self.assertIn("API key", str(raised.exception))
        self.assertEqual(self.observed(), [])

    async def test_feature_status_follows_the_start(self):
        client = self.install(script())
        entries = await client.list_providers(operation="run")
        rows = {entry.provider: {row.name: row for row in entry.feature_status(operation="run")}
                for entry in entries}
        self.assertFalse(rows["codex"]["api_key_auth"].available)
        self.assertIn("Codex", rows["codex"]["api_key_auth"].message)
        claude = next(entry for entry in entries if entry.provider == "claude")
        chosen = claude.feature_status(operation="run", selected=("api_key_auth", "usage_headroom"))
        row = next(row for row in chosen if row.name == "api_key_auth")
        self.assertEqual((row.available, row.code), (False, "unsupported_setting"), row)
        self.assertIn("usage guard", row.message)


if __name__ == "__main__":
    unittest.main()
