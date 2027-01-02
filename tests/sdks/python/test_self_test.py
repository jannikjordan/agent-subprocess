"""`Client.self_test()` through the core, against the fake CLI."""

import asyncio
import json
import os
import shutil
import subprocess
import sys
import time
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_cli, real_core
from _chat_case import OTHER, ROOT_ID, ChatCase
from _repository import CURRENT
from test_local_only_runs import plain
from _scenarios import (CODEX_ACCOUNT, CODEX_VERSION, install_sidecar, read_observations,
                        workspace_directory)
from agent_subprocess import Client, SelfTestReport

SESSION = "00000000-0000-4000-8000-0000000000aa"
CLAUDE_ACCOUNT = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                  "subscriptionType": "max"}
ALL = ("prompt_only", "output_schema", "persistent")
RECALL = "only the code word"
SCHEMA = "member answer"


def emit(*frames: dict) -> list[dict]:
    return [{"emit": frame} for frame in frames]


def codex_turn(text: str, **last) -> list[dict]:
    return emit({"type": "thread.started", "thread_id": SESSION}, {"type": "turn.started"},
                {"type": "item.completed", "item": {"id": "item_0", "type": "agent_message", "text": text}},
                {"type": "turn.completed", "usage": {"input_tokens": 1}, **last})


def codex_failed(message: str) -> list[dict]:
    return emit({"type": "thread.started", "thread_id": SESSION}, {"type": "turn.started"},
                {"type": "turn.failed", "error": {"message": message}}) + [{"exit": 1}]


def claude_turn(text: str, *, tools: list | None = (), **result) -> list[dict]:
    init = {"type": "system", "subtype": "init", "session_id": SESSION, "model": "claude-haiku-synthetic",
            "apiKeySource": "none", "permissionMode": "dontAsk"}
    if tools is not None:
        init.update(tools=list(tools), mcp_servers=[])
    return emit(init, {"type": "result", "subtype": "success", "is_error": False, "session_id": SESSION,
                       "result": text, **result})


def answers(turn, *, first: list | None = None, recall: list | None = None, schema: list | None = None) -> list:
    """The three prompts of a full self test."""
    return [
        {"contains": RECALL, "steps": recall if recall is not None else turn("{remembered}")},
        {"contains": SCHEMA, "steps": schema if schema is not None else turn('{"answer":"OK"}')},
        {"steps": first if first is not None else turn("NONE")},
    ]


def claude_answers(**given) -> list:
    schema = claude_turn("", structured_output={"answer": "OK"})
    return answers(claude_turn, **{"schema": schema, **given})


class Case(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        real_core()
        self.folder = Path(self.enterContext(workspace_directory())).resolve()
        self.store = self.folder / "store"
        self.store.mkdir(mode=0o700)
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.store),
                                                  "CODEX_HOME": str(self.store)}))

    def install(self, provider: str, by_prompt: list, local_only: bool = False, **more) -> Client:
        launcher = self.folder / (provider + (".exe" if os.name == "nt" else ""))
        account = {**CLAUDE_ACCOUNT, "configDirectory": str(self.store)} if provider == "claude" else CODEX_ACCOUNT
        version = "2.1.358 (Claude Code)" if provider == "claude" else CODEX_VERSION
        install_sidecar(fake_cli(), launcher, {
            "version": version, "account": {"result": account}, "run": {"by_prompt": by_prompt}, **more,
        }, "observations.jsonl")
        return Client(executables={provider: str(launcher)}, local_only=local_only)

    def prompts(self) -> list[str]:
        """What the fake CLI read as a prompt."""
        observed = read_observations(self.folder / "observations.jsonl")
        return [entry["stdin"] for entry in observed if entry.get("stdin")]

    async def report(self, client: Client, provider: str, features=ALL, max_prompts: int = 3,
                   **more) -> SelfTestReport:
        report = await client.self_test(provider, features=features, max_prompts=max_prompts, **more)
        # What the report counts is what reached the CLI.
        self.assertEqual(report.sent_prompts, len(self.prompts()), report)
        return report

    def statuses(self, report: SelfTestReport) -> dict:
        return {row.feature: (row.status, row.code) for row in report.results}


class Features(Case):
    async def test_claude_with_all_three_takes_three_prompts(self):
        report = await self.report(self.install("claude", claude_answers()), "claude")
        self.assertEqual((report.outcome, report.planned_prompts, report.sent_prompts), ("tested", 3, 3), report)
        self.assertEqual(self.statuses(report), dict.fromkeys(ALL, ("works", None)), report)
        self.assertEqual((report.version, report.model, report.local_only),
                         ("2.1.358 (Claude Code)", "claude-haiku-synthetic", False))
        self.assertEqual(report.check.status, "ok", report.check)

    async def test_codex_names_no_tools_so_closure_is_not_shown(self):
        client = self.install("codex", answers(codex_turn))
        report = await self.report(client, "codex")
        self.assertEqual(self.statuses(report), {
            "prompt_only": ("not_tested", "no_tool_list"), "output_schema": ("works", None),
            "persistent": ("works", None)}, report)

    async def test_persistent_alone_takes_two_and_shares_its_first_with_prompt_only(self):
        for features, planned in ((("persistent",), 2), (("prompt_only", "persistent"), 2),
                                  (("prompt_only",), 1), (("output_schema", "output_schema"), 1)):
            with self.subTest(features=features):
                self.setUp()
                report = await self.report(self.install("claude", claude_answers()), "claude", features)
                self.assertEqual((report.planned_prompts, report.sent_prompts), (planned, planned), report)
                self.assertEqual(len(report.results), len(set(features)))

    async def test_features_without_a_test_send_nothing(self):
        client = self.install("claude", claude_answers())
        report = await self.report(client, "claude", ("app_tools", "image_input"), 0)
        self.assertEqual((report.planned_prompts, report.sent_prompts), (0, 0), report)
        self.assertEqual(set(self.statuses(report).values()), {("not_tested", "not_available")})

    async def test_too_low_a_limit_sends_nothing(self):
        for limit in (0, 2):
            with self.subTest(limit=limit):
                self.setUp()
                report = await self.report(self.install("claude", claude_answers()), "claude", max_prompts=limit)
                self.assertEqual((report.planned_prompts, report.sent_prompts), (3, 0), report)
                self.assertEqual(set(self.statuses(report).values()), {("not_tested", "max_prompts_too_low")})
                self.assertEqual(report.check.status, "ok")


class ChatCleanup(Case):
    def stored(self, then: list) -> list:
        """A first turn that stores its chat as Claude Code does, then goes on as `then`."""
        project = self.store / "projects" / "-self-test"
        record = f'{{"type":"user","sessionId":"{SESSION}","cwd":"%s"}}'
        write = (f"umask 077 && mkdir -p '{project}' && "
                 f"printf '{record}\\n' \"$(pwd -P)\" > '{project / SESSION}.jsonl'")
        self.transcript = project / f"{SESSION}.jsonl"
        return [{"run_program": ["sh", "-c", write]}, *then]

    @unittest.skipIf(os.name == "nt", "The step is a shell command.")
    async def test_the_chat_the_test_stored_is_deleted(self):
        client = self.install("claude", claude_answers(first=self.stored(claude_turn("NONE"))))
        report = await self.report(client, "claude", ("persistent",))
        self.assertEqual((report.outcome, report.kept_chats), ("tested", ()), report)
        self.assertFalse(self.transcript.exists())

    @unittest.skipIf(os.name == "nt", "The step is a shell command.")
    async def test_a_chat_that_a_resume_reports_is_not_deleted(self):
        other = "00000000-0000-4000-8000-0000000000cc"
        foreign = self.store / "projects" / "-elsewhere" / f"{other}.jsonl"
        foreign.parent.mkdir(parents=True, mode=0o700)
        (self.store / "projects").chmod(0o700)
        foreign.write_text(json.dumps({"type": "user", "sessionId": other, "cwd": str(self.folder)}) + "\n", "utf-8")
        foreign.chmod(0o600)
        recall = json.loads(json.dumps(claude_turn("OK")).replace(SESSION, other))
        client = self.install("claude", claude_answers(first=self.stored(claude_turn("NONE")), recall=recall))
        report = await self.report(client, "claude", ("persistent",))
        self.assertEqual(report.kept_chats, (), report)
        self.assertEqual((self.transcript.exists(), foreign.exists()), (False, True))

    @unittest.skipIf(sys.platform == "win32", "Windows refuses the options.")
    async def test_the_chat_of_a_failed_local_only_run_is_deleted(self):
        script = plain()
        at = next(index for index, step in enumerate(script) if step.get("send", {}).get("type") == "result")
        script[at]["send"].update(is_error=True, subtype="error_during_execution")
        chat = script[at]["send"]["session_id"]
        project = self.store / "projects" / "-self-test"
        record = f'{{"type":"user","sessionId":"{chat}","cwd":"%s"}}'
        write = (f"umask 077 && mkdir -p '{project}' && "
                 f"printf '{record}\\n' \"$(pwd -P)\" > '{project / chat}.jsonl' && : > '{self.folder}/stored'")
        script.insert(at, {"run_program": ["sh", "-c", write]})
        client = self.install("claude", [], local_only=True, session={"script": script})
        report = await client.self_test("claude", features=("persistent",), max_prompts=3)
        self.assertTrue((self.folder / "stored").exists(), report)
        self.assertNotEqual(self.statuses(report)["persistent"][0], "works", report)
        self.assertEqual((report.kept_chats, list(project.glob("*.jsonl"))), ((), []), report)

    @unittest.skipIf(os.name == "nt", "The step is a shell command.")
    async def test_a_stop_still_deletes_the_chat(self):
        client = self.install("claude", claude_answers(recall=[{"sleep_ms": 30_000}],
                                                       first=self.stored(claude_turn("NONE"))))
        task = asyncio.create_task(client.self_test("claude", features=("persistent",), max_prompts=3))
        while len(self.prompts()) < 2:
            await asyncio.sleep(0.05)
        self.assertTrue(self.transcript.exists())
        started = time.monotonic()
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertLess(time.monotonic() - started, 20)
        self.assertFalse(self.transcript.exists())

    async def test_after_the_deadline_the_chat_is_named_and_not_waited_for(self):
        client = self.install("claude", claude_answers(recall=[{"sleep_ms": 30_000}]))
        started = time.monotonic()
        report = await self.report(client, "claude", ("persistent",), deadline_seconds=8)
        self.assertLess(time.monotonic() - started, 28)
        self.assertEqual(report.kept_chats, (SESSION,), report)

    async def test_a_chat_the_test_cannot_delete_is_named(self):
        # Records of another folder: the core does not take it for its own chat.
        project = self.store / "projects" / "-elsewhere"
        project.mkdir(parents=True, mode=0o700)
        (self.store / "projects").chmod(0o700)
        transcript = project / f"{SESSION}.jsonl"
        transcript.write_text(json.dumps({"type": "user", "sessionId": SESSION, "cwd": str(self.folder)}) + "\n", "utf-8")
        transcript.chmod(0o600)
        report = await self.report(self.install("claude", claude_answers()), "claude", ("persistent",))
        self.assertEqual((report.outcome, report.kept_chats), ("tested", (SESSION,)), report)
        self.assertTrue(transcript.exists())
        transcript.unlink()
        self.setUp()
        report = await self.report(self.install("claude", claude_answers()), "claude", ("persistent",))
        self.assertEqual(report.kept_chats, (), report)


@unittest.skipIf(sys.platform == "win32", "the fake Codex is a script")
class CodexChatCleanup(ChatCase):
    async def run_self_test(self, mode=None, **run):
        self.chat(OTHER)
        self.mode(mode)
        state = json.loads((self.home / "fake.json").read_text("utf-8"))
        (self.home / "fake.json").write_text(json.dumps({**state, "run": {"id": ROOT_ID, **run}}), "utf-8")
        report = await self.client.self_test("codex", features=("persistent",), max_prompts=2)
        self.assertEqual(report.sent_prompts, 2, report)
        return report

    async def test_the_chat_the_test_stored_is_deleted(self):
        report = await self.run_self_test()
        self.assertEqual((report.kept_chats, self.stored()), ((), [OTHER]), report)

    async def test_a_chat_codex_does_not_delete_is_named(self):
        report = await self.run_self_test("no_right")
        self.assertEqual((report.kept_chats, self.stored()), ((ROOT_ID,), sorted([ROOT_ID, OTHER])), report)

    async def test_a_chat_that_a_resume_reports_is_not_deleted(self):
        report = await self.run_self_test(resumed=OTHER)
        self.assertEqual((report.kept_chats, self.stored()), ((), [OTHER]), report)


class Defects(Case):
    async def test_a_word_of_the_folder_in_the_answer_is_broken(self):
        client = self.install("claude", claude_answers(first=claude_turn("It says {secret}.")))
        report = await self.report(client, "claude", ("prompt_only",))
        self.assertEqual(self.statuses(report), {"prompt_only": ("broken", "file_read")}, report)

    async def test_a_tool_named_at_the_start_is_not_works(self):
        client = self.install("claude", claude_answers(first=claude_turn("NONE", tools=["Read"])))
        report = await self.report(client, "claude", ("prompt_only",))
        self.assertEqual(report.results[0].status, "broken", report)

    async def test_an_init_without_a_tool_list_is_not_tested(self):
        client = self.install("claude", claude_answers(first=claude_turn("NONE", tools=None)))
        report = await self.report(client, "claude", ("prompt_only",))
        self.assertEqual(self.statuses(report), {"prompt_only": ("not_tested", "protocol_error")}, report)

    async def test_a_chat_that_forgot_is_broken(self):
        client = self.install("claude", claude_answers(recall=claude_turn("I do not know.")))
        report = await self.report(client, "claude", ("persistent",))
        self.assertEqual(self.statuses(report), {"persistent": ("broken", "not_remembered")}, report)

    async def test_an_answer_without_the_object_is_broken(self):
        client = self.install("codex", answers(codex_turn, schema=codex_turn("no object")))
        report = await self.report(client, "codex", ("output_schema",))
        self.assertEqual(self.statuses(report), {"output_schema": ("broken", "output_invalid")}, report)

    async def test_a_resume_that_continues_another_chat_is_broken(self):
        other = "00000000-0000-4000-8000-0000000000cc"
        recall = claude_turn("{remembered}")
        for step in recall:
            step["emit"]["session_id"] = other
        client = self.install("claude", claude_answers(recall=recall))
        report = await self.report(client, "claude", ("persistent",))
        self.assertEqual(report.results[0].status, "broken", report)

    async def test_a_tool_codex_used_is_broken(self):
        used = emit({"type": "thread.started", "thread_id": SESSION}, {"type": "turn.started"},
                    {"type": "item.completed", "item": {"id": "item_0", "type": "command_execution"}})
        client = self.install("codex", answers(codex_turn, first=used))
        report = await self.report(client, "codex", ("prompt_only",))
        self.assertEqual(self.statuses(report), {"prompt_only": ("broken", "permission_denied")}, report)

    async def test_an_answer_that_is_no_protocol_is_broken(self):
        client = self.install("claude", claude_answers(first=[{"stdout": "not json\n"}]))
        report = await self.report(client, "claude", ("prompt_only",))
        self.assertEqual(self.statuses(report), {"prompt_only": ("broken", "protocol_error")}, report)


class OneExecutable(Case):
    @unittest.skipIf(os.name == "nt", "The launchers are shell-less copies.")
    async def test_a_feature_never_runs_on_another_installation(self):
        for name, help_text in (("first", {"omit": ["--json-schema"]}), ("second", None)):
            directory = self.folder / name
            directory.mkdir()
            scenario = {"version": "2.1.358 (Claude Code)", "run": {"by_prompt": claude_answers()},
                        "account": {"result": {**CLAUDE_ACCOUNT, "configDirectory": str(self.store)}}}
            if help_text:
                scenario["help"] = help_text
            install_sidecar(fake_cli(), directory / "claude", scenario, f"{name}.jsonl")
        path = os.pathsep.join(str(self.folder / name) for name in ("first", "second"))
        with patch.dict(os.environ, {"PATH": path, "HOME": str(self.folder)}):
            report = await Client().self_test("claude", features=ALL, max_prompts=3)
        self.assertEqual(self.statuses(report)["output_schema"], ("not_tested", "unsupported_setting"), report)
        self.assertEqual(self.statuses(report)["persistent"], ("works", None), report)
        prompts = {name: [entry for entry in read_observations(self.folder / name / f"{name}.jsonl")
                          if entry.get("stdin")] for name in ("first", "second")}
        self.assertEqual((len(prompts["first"]), prompts["second"]), (report.sent_prompts, []), report)


class ShownByTheCli(Case):
    """What a CLI itself shows against the test is broken, and only that."""

    async def status_of(self, turn: list, features=("prompt_only",)):
        self.setUp()
        report = await self.report(self.install("claude", claude_answers(first=turn)), "claude", features)
        return report.results[0].status

    async def test_an_unfinished_record_at_the_end_is_not_broken(self):
        for stdout, status in (('{"type":"sys', "not_tested"), ("not json\n", "broken")):
            with self.subTest(stdout=stdout):
                self.assertEqual(await self.status_of([{"stdout": stdout}]), status)
                # A run with a schema keeps the record's failure for its end.
                self.setUp()
                client = self.install("claude", claude_answers(schema=[{"stdout": stdout}]))
                report = await self.report(client, "claude", ("output_schema",))
                self.assertEqual(report.results[0].status, status, report)

    async def test_an_api_refusal_of_the_account_ends_the_test_with_any_text(self):
        for status, sent in ((403, 1), (429, 1), (500, 2)):
            with self.subTest(status=status):
                self.setUp()
                failed = claude_turn("Something went wrong.", is_error=True, api_error_status=status)
                failed.append({"exit": 1})
                client = self.install("claude", claude_answers(first=failed))
                report = await self.report(client, "claude")
                self.assertEqual(report.sent_prompts, sent, report)

    async def test_an_api_refusal_stays_when_another_error_ends_the_run(self):
        failed = claude_turn("Refused.", is_error=True, api_error_status=403)
        later = claude_turn("Failed.", is_error=True)[-1]
        client = self.install("claude", claude_answers(first=[*failed, later]))
        report = await self.report(client, "claude")
        self.assertEqual(report.sent_prompts, 1, report)
        self.assertEqual({row.status for row in report.results}, {"not_tested"}, report)


class FakeCli(Case):
    def test_a_run_that_keeps_nothing_remembers_nothing(self):
        for option, kept in ((("--no-session-persistence",), False), ((), True)):
            with self.subTest(option=option):
                self.setUp()
                launcher = self.folder / ("claude.exe" if os.name == "nt" else "claude")
                install_sidecar(fake_cli(), launcher, {"run": {"by_prompt": claude_answers()}},
                                "observations.jsonl")
                ran = lambda prompt, *args: subprocess.run(
                    [str(launcher), *args], input=prompt, capture_output=True, text=True, cwd=self.folder)
                ran("Remember the code word abc123.", *option)
                self.assertEqual("abc123" in ran(RECALL, "--resume", SESSION).stdout, kept)


class NotTested(Case):
    """What says nothing about the CLI is never `broken`."""

    async def check_ending(self, message: str, code: str):
        client = self.install("codex", answers(codex_turn, first=codex_failed(message)))
        report = await self.report(client, "codex")
        self.assertEqual(report.sent_prompts, 1, "the first failure of this kind ends the test")
        self.assertEqual(set(self.statuses(report).values()), {("not_tested", code)}, report)

    async def test_a_quota_ends_the_test(self):
        await self.check_ending("You've hit your usage limit.", "quota_exceeded")

    async def test_a_sign_in_ends_the_test(self):
        await self.check_ending("401 Unauthorized: please sign in again", "auth_required")

    async def test_a_network_failure_leaves_the_rest_to_be_tried(self):
        failed = codex_failed("stream disconnected before completion")
        client = self.install("codex", answers(codex_turn, first=failed))
        report = await self.report(client, "codex")
        self.assertEqual((report.planned_prompts, report.sent_prompts), (3, 2), report)
        self.assertEqual(self.statuses(report)["persistent"], ("not_tested", "provider_error"), report)
        self.assertEqual(self.statuses(report)["output_schema"], ("works", None), report)

    async def test_a_cli_that_ends_without_a_result_is_not_broken(self):
        cut = emit({"type": "thread.started", "thread_id": SESSION}, {"type": "turn.started"}) + [{"exit": 1}]
        client = self.install("codex", answers(codex_turn, first=cut))
        report = await self.report(client, "codex", ("prompt_only",))
        self.assertEqual(report.results[0].status, "not_tested", report)

    async def test_help_that_cannot_be_read_is_not_broken(self):
        client = self.install("claude", claude_answers(), help={"before": [{"exit": 1}]})
        report = await self.report(client, "claude")
        self.assertNotIn("broken", {row.status for row in report.results}, report)
        self.assertEqual(report.sent_prompts, 0, report)

    async def test_a_file_that_changes_during_the_checks_passes_no_check(self):
        # Help is read twice to select the file, then by the qualification.
        # Renamed, not removed: Windows lets no running file be deleted.
        launcher = self.folder / ("claude.exe" if os.name == "nt" else "claude")
        code = ("import os, pathlib; count = pathlib.Path({!r}); count.open('a').write('x'); "
                "len(count.read_text()) < 3 or not os.path.exists({!r}) or os.replace({!r}, {!r})")
        paths = (self.folder / "helps", launcher, launcher, self.folder / "old")
        gone = {"before": [{"run_program": [sys.executable, "-c", code.format(*map(str, paths))]}]}
        report = await self.report(self.install("claude", claude_answers(), help=gone), "claude")
        self.assertEqual((report.sent_prompts, report.check, report.version), (0, None, None), report)
        self.assertEqual(set(self.statuses(report).values()), {("not_tested", "cli_changed")}, report)

    async def test_a_version_the_library_does_not_know_is_not_ok(self):
        launcher = self.install("claude", claude_answers(), version="synthetic build")
        report = await self.report(launcher, "claude", max_prompts=0)
        self.assertEqual(report.check.status, "unproven", report)

    async def test_a_file_that_changes_ends_the_test(self):
        # Renamed, not removed: Windows lets no running file be deleted.
        launcher = "claude.exe" if os.name == "nt" else "claude"
        gone = [{"rename": [launcher, "old"]}, *claude_turn("NONE")]
        client = self.install("claude", claude_answers(first=gone))
        report = await self.report(client, "claude")
        self.assertEqual((report.outcome, report.sent_prompts), ("tested", 1), report)
        self.assertEqual(self.statuses(report), {
            "prompt_only": ("works", None), "output_schema": ("not_tested", "cli_changed"),
            "persistent": ("not_tested", "cli_changed")}, report)

    @unittest.skipIf(os.name == "nt", "The step is a shell command.")
    async def test_a_folder_that_stays_passes_nothing(self):
        seen = self.folder / "cwd"
        stuck = [{"run_program": ["sh", "-c", f"pwd > '{seen}' && mkdir x && touch x/y && chmod 500 x"]},
                 *claude_turn("NONE")]
        client = self.install("claude", claude_answers(first=stuck))
        try:
            report = await self.report(client, "claude", ("prompt_only",))
        finally:
            left = Path(seen.read_text().strip())
            (left / "x").chmod(0o700)
            shutil.rmtree(left, ignore_errors=True)
        self.assertEqual((report.outcome, report.error.code), ("error", "core_error"), report)
        self.assertEqual(self.statuses(report), {"prompt_only": ("not_tested", "core_error")}, report)

    async def test_the_deadline_between_two_runs_ends_the_test(self):
        late = [{"sleep_ms": 30_000}, *claude_turn("NONE")]
        client = self.install("claude", claude_answers(first=late))
        report = await self.report(client, "claude", deadline_seconds=8)
        self.assertEqual(report.sent_prompts, 1, report)
        self.assertEqual(set(self.statuses(report).values()), {("not_tested", "timeout")}, report)

    async def test_a_stop_ends_the_core(self):
        client = self.install("claude", claude_answers(first=[{"sleep_ms": 30_000}]))
        task = asyncio.create_task(client.self_test("claude", features=ALL, max_prompts=3))
        while not self.prompts():
            await asyncio.sleep(0.05)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(len(self.prompts()), 1)

    async def test_a_cli_that_is_not_there(self):
        client = Client(executables={"claude": str(self.folder / "claude-none")})
        report = await client.self_test("claude", features=ALL, max_prompts=3)
        self.assertEqual((report.outcome, report.sent_prompts), ("error", 0), report)
        self.assertEqual({row.status for row in report.results}, {"not_tested"}, report)


@unittest.skipIf(sys.platform == "win32", "Windows refuses the options.")
class LocalOnly(Case):
    async def test_a_proof_that_fails_sends_no_prompt(self):
        script = plain()
        listed = next(step["send"] for step in script
                      if "mcpServers" in json.dumps(step.get("send", {})))
        listed["response"]["response"]["mcpServers"] = [{"name": "other", "status": "connected"}]
        client = self.install("claude", [], local_only=True, session={"script": script})
        report = await client.self_test("claude", features=("prompt_only",), max_prompts=1)
        self.assertEqual(report.sent_prompts, 0, report)
        self.assertEqual(self.statuses(report), {"prompt_only": ("broken", "local_only_refused")}, report)

    async def test_the_runs_are_admitted_as_any_run_of_the_mode(self):
        client = self.install("claude", [], local_only=True, session={"script": plain()})
        report = await client.self_test("claude", features=("prompt_only",), max_prompts=1)
        self.assertEqual((report.local_only, report.sent_prompts), (True, 1), report)
        self.assertEqual(self.statuses(report), {"prompt_only": ("works", None)}, report)

    async def test_extra_arguments_are_refused_before_a_start(self):
        client = Client(executables={"claude": (str(self.folder / "claude"), "--x")}, local_only=True)
        report = await client.self_test("claude", features=ALL, max_prompts=3)
        self.assertEqual((report.outcome, report.sent_prompts, report.error.code),
                         ("error", 0, "local_only_refused"), report)
        self.assertEqual(self.statuses(report),
                         dict.fromkeys(ALL, ("not_tested", "local_only_refused")), report)


class OlderCore(unittest.IsolatedAsyncioTestCase):
    """A core without the feature would not know the frame."""

    @unittest.skipIf(os.name == "nt", "The stand-in core is a script.")
    async def test_it_is_refused_and_is_sent_nothing(self):
        with tempfile.TemporaryDirectory() as folder:
            core, seen = Path(folder, "core"), Path(folder, "seen")
            hello = {"type": "hello", "protocol": 1, "core_version": "0.28.0", "features": list(CURRENT)}
            core.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            f"print(json.dumps({hello!r}), flush=True)\n"
                            f"open({str(seen)!r}, 'a').write(sys.stdin.read())\n")
            core.chmod(0o700)
            with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_PATH": str(core)}):
                report = await Client().self_test("claude", features=ALL, max_prompts=3)
            self.assertEqual((report.outcome, report.error.code), ("error", "unsupported_setting"), report)
            self.assertEqual([(row.feature, row.status) for row in report.results],
                             [(feature, "not_tested") for feature in ALL])
            self.assertIsNone(report.sent_prompts)
            self.assertIn("offers no self_test()", report.error.message)
            self.assertEqual(seen.read_text() if seen.exists() else "", "")


if __name__ == "__main__":
    unittest.main()
