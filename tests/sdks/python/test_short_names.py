"""Codex short names in restricted runs and chats: the core resolves them from the CLI's list."""
import asyncio
import os
import unittest
from unittest.mock import patch

from agent_subprocess import Client, Prompt, RunRequest, SessionRequest, SessionState, TurnFinished
from _scenarios import (ANSWER, CODEX_ACCOUNT, ScopedCoreTestMixin, install_fake, launches, observations,
                        write_scenario)
from test_chat_check import ChatFixture, _HELLO
from test_conformance import CONFINE_HOOK
from test_native_sessions import (CODEX_ID, NativeSessionCase, codex_completed, codex_config, codex_opened,
                                  codex_preflight, codex_ready, codex_scenario, codex_turn, rpc)

NEWEST, OLDER = "gpt-9.2-sol", "gpt-9.1-sol"


def row(model):
    return {"id": model, "model": model, "displayName": model, "hidden": False,
            "supportedReasoningEfforts": [{"reasoningEffort": "low"}]}


def listed(*models, number=2):
    return rpc("model/list", number, {"data": [row(model) for model in models], "nextCursor": None})


def exec_fake(root, catalog):
    """A Codex whose account check is followed by `catalog` and a run that answers."""
    handshake = [
        {"expect": {"id": 1, "method": "initialize"}},
        {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": str(root / "home" / ".codex"),
                                      "platformFamily": "synthetic", "platformOs": "synthetic"}}},
        {"expect": {"method": "initialized"}},
    ]
    version = "codex-cli 0.180.0"
    run = {"steps": [{"read_stdin": {}}, *ANSWER]}
    after = {"version": version, "run": run, "session": {"script": [*handshake, *catalog]}}
    # Both reads use the same arguments, so the first leaves the second's script behind.
    account = [{"copy": ["catalog.json", "codex.scenario.json"]},
               {"expect": {"id": 2, "method": "account/read"}},
               {"send": {"id": 2, "result": CODEX_ACCOUNT}}]
    executable = install_fake(root, "codex", {"version": version, "run": run,
                                              "session": {"script": [*handshake, *account]}})
    write_scenario(root / "catalog.json", after, "codex.observations.jsonl")
    return executable


def exec_models(root):
    """The models the `exec` launches named."""
    return [launch["argv"][launch["argv"].index("--model") + 1] for launch in launches(root)
            if launch["kind"] == "run" and "--model" in launch["argv"]]


def methods(root):
    return [record.get("received", {}).get("method") for record in observations(root)]


class RestrictedShortNameTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def run_named(self, root, catalog, **values):
        (root / "home" / ".codex").mkdir(parents=True)
        (root / "workspace").mkdir()
        environment = {"HOME": str(root / "home"), "USERPROFILE": str(root / "home"),
                       "CODEX_HOME": str(root / "home" / ".codex")}
        client = Client(executables={"codex": exec_fake(root, catalog)})
        with patch.dict(os.environ, environment):
            return await client.run(RunRequest("codex", root / "workspace", Prompt.text("Synthetic"),
                                               **{"model": "sol", **values}))

    async def test_a_short_name_starts_exec_with_the_newest_id(self):
        for effort in (None, "low"):
            with self.subTest(effort=effort):
                async with self.case_directory() as root:
                    result = await self.run_named(root, listed(NEWEST, OLDER), effort=effort)
                    self.assertEqual((result.status, result.resolved_model), ("succeeded", NEWEST), result.error)
                    self.assertEqual(exec_models(root), [NEWEST])
                    self.assertNotIn("thread/start", methods(root))

    async def test_a_resumed_session_takes_the_id_too(self):
        async with self.case_directory() as root:
            # A restricted launch gets no CODEX_HOME, and Windows ignores USERPROFILE for Codex:
            # the confined core looks for the store here.
            (root / "elsewhere" / ".codex").mkdir(parents=True)
            with patch.dict(os.environ, {CONFINE_HOOK: str(root)}):
                result = await self.run_named(root, listed(NEWEST), session="persistent",
                                              resume_session_id=CODEX_ID)
            self.assertEqual(result.resolved_model, NEWEST, result.error)
            self.assertEqual(exec_models(root), [NEWEST])

    async def test_refusals_stop_before_the_prompt(self):
        for name, catalog, values, code in (
            ("unknown", listed(NEWEST), {"model": "luna"}, "unknown_model_family"),
            ("order", listed(OLDER, NEWEST), {}, "model_family_unverifiable"),
            ("effort", listed(NEWEST), {"effort": "high"}, "model_effort_unsupported"),
            ("unreadable", [{"expect": {"id": 2, "method": "model/list"}}, {"send": {"id": 2, "result": {}}}], {},
             "model_catalog_unavailable"),
        ):
            with self.subTest(name=name):
                async with self.case_directory() as root:
                    result = await self.run_named(root, catalog, **values)
                    self.assertEqual((result.status, result.error.code), ("failed", code), result.error)
                    self.assertIsNone(result.resolved_model)
                    self.assertEqual([launch for launch in launches(root) if launch["kind"] == "run"], [])

    async def test_an_id_and_a_literal_word_read_no_list(self):
        for model, literal in ((NEWEST, False), ("sol", True)):
            with self.subTest(model=model):
                async with self.case_directory() as root:
                    result = await self.run_named(root, [], model=model, model_literal=literal)
                    self.assertEqual(exec_models(root), [model], result.error)
                    self.assertNotIn("model/list", methods(root))

    async def test_cancel_and_deadline_end_a_list_that_never_comes(self):
        silent = [{"expect": {"id": 2, "method": "model/list"}}, {"expect_eof": True}]
        async with self.case_directory() as root:
            result = await self.run_named(root, silent, deadline_seconds=3)
            self.assertEqual(result.status, "timed_out", result.error)
            self.assertEqual(exec_models(root), [])
        async with self.case_directory() as root:
            (root / "home" / ".codex").mkdir(parents=True)
            (root / "workspace").mkdir()
            client = Client(executables={"codex": exec_fake(root, silent)})
            with patch.dict(os.environ, {"CODEX_HOME": str(root / "home" / ".codex")}):
                async with client.start(RunRequest("codex", root / "workspace", Prompt.text("Synthetic"),
                                                   model="sol")) as run:
                    async with asyncio.timeout(10):
                        while "model/list" not in methods(root):
                            await asyncio.sleep(0.01)
                    result = await run.cancel()
            self.assertEqual(result.status, "cancelled", result.error)
            self.assertEqual(exec_models(root), [])


class ChatShortNameTest(NativeSessionCase):
    def scenario(self, *steps, models=(NEWEST, OLDER), resume=False, opened=None, answered=True):
        """A chat that reads the list, opens its thread and runs `steps`."""
        opened = opened or {**codex_opened(self.workspace, resume=resume), "model": NEWEST}
        params = {"model": NEWEST, "approvalPolicy": "on-request"}
        start = [*listed(*models, number=4),
                 *rpc("thread/resume" if resume else "thread/start", 5, opened, **params)] if answered else []
        return codex_scenario(self.workspace, *codex_preflight(self.home),
                              *codex_config(self.workspace, 3, "trusted"), *start, *steps)

    def ready(self):
        config, probe, answer = codex_config(self.workspace, 6, "trusted"), *codex_ready(self.workspace)[-2:]
        probe["expect"]["id"] = answer["send"]["id"] = 7
        return [*config, probe, answer]

    def request(self, **values):
        return SessionRequest("codex", self.workspace, workspace_trusted=True,
                              **{"model": "sol", "effort": "low", **values})

    async def test_a_new_and_a_resumed_chat_open_with_the_newest_id(self):
        for resume in (False, True):
            with self.subTest(resume=resume):
                loaded = [*rpc("thread/read", 8, {"thread": codex_opened(self.workspace)["thread"]})] if resume else []
                scenario = self.scenario(*self.ready(), *loaded, resume=resume)
                async with self.client("codex", scenario) as client:
                    options = {"resume_session_id": CODEX_ID} if resume else {}
                    async with await client.open_session(self.request(**options)) as session:
                        events = session.events()
                        await self.until(events, SessionState, model=NEWEST)
                        await self.accepted(session.close())
                        await self.terminal(events, "closed", error=None)

    async def test_refusals_are_setting_errors_with_the_model_reason(self):
        for reason, values, models in (
            ("unknown_model_family", {"model": "luna"}, (NEWEST,)),
            ("model_family_unverifiable", {}, (OLDER, NEWEST)),
            ("model_effort_unsupported", {"effort": "high"}, (NEWEST,)),
        ):
            with self.subTest(reason=reason):
                scenario = self.scenario(models=models, answered=False)
                scenario["session"]["script"] += listed(*models, number=4)
                async with self.client("codex", scenario) as client:
                    async with await client.open_session(self.request(**values)) as session:
                        result = await self.terminal(session.events(), "failed")
                        self.assertEqual((result.error.code, result.error.reason), ("unsupported_setting", reason))
                        self.assertNotIn("thread/start", methods(self.root))

    async def test_a_thread_on_another_model_is_refused(self):
        other = {**codex_opened(self.workspace), "model": OLDER}
        async with self.client("codex", self.scenario(*self.ready(), opened=other)) as client:
            async with await client.open_session(self.request()) as session:
                result = await self.terminal(session.events(), "failed")
                self.assertEqual(result.error.reason, "model_selection_mismatch", result.error)

    async def test_a_mode_change_keeps_the_id_though_the_list_has_changed(self):
        reopened = codex_opened(self.workspace, resume=True, mode="plan")
        reopened["model"] = NEWEST
        reopened["sandbox"] = {"type": "readOnly", "networkAccess": False}
        # No `model/list` in this script: a reopen that asked again would fail.
        again = codex_scenario(
            self.workspace, *codex_preflight(self.home), *codex_config(self.workspace, 3, "trusted"),
            *rpc("thread/resume", 4, reopened, model=NEWEST),
            *codex_config(self.workspace, 5, "trusted"), *codex_ready(self.workspace)[-2:],
            *rpc("thread/read", 7, {"thread": codex_opened(self.workspace)["thread"]}), {"touch": "reopened"},
        )
        scenario = self.scenario(*self.ready(), *codex_turn(8, "Hello"), codex_completed())
        async with self.client("codex", scenario) as client:
            async with await client.open_session(self.request()) as session:
                events = session.events()
                await self.accepted(session.send("Hello"))
                await self.until(events, TurnFinished, outcome="completed")
                write_scenario(self.root / "codex.scenario.json", again, "codex.observations.jsonl")
                await self.accepted(session.set_approval_mode("plan"))
                await self.written("reopened")
                await self.accepted(session.close())
                await self.terminal(events, "closed", error=None)


class OlderCoreChatTest(ChatFixture, unittest.IsolatedAsyncioTestCase):
    async def test_a_core_without_chat_model_names_gets_no_request(self):
        older = {**_HELLO, "features": [name for name in _HELLO["features"] if name != "chat_model_names"]}
        with patch.dict(_HELLO, older):
            self.script()
        session = await self.opening(self.request(model="sol"))
        [finished] = [event async for event in session.events()]
        await self.transports[0].closed()
        self.assertEqual((finished.result.error.code, self.sent()), ("core_error", []))


if __name__ == "__main__":
    unittest.main()
