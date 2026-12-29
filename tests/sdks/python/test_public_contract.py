"""Pin the public behavior of run validation and sessions through the fake CLI.

Failures are asserted by error code and by "no provider launched", never by
message text, because wire-conversion checks may move from Python to the core.
These tests hold for every runtime behind `Client`, so they must pass
unchanged after the cutover to the Rust core.
"""

import asyncio
import dataclasses
import json
import math
import pickle
import sys
import tempfile
import time
import unittest
from contextlib import chdir
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import _scenarios
from _binaries import fake_cli, fake_core
from _process_fixture import RELEASE_BOUND
from _repository import host_os
from _scenarios import (
    ScopedCoreTestMixin,
    allowing,
    ANSWER,
    READ_PROMPT,
    codex_scenario,
    install_fake,
    install_sidecar,
    launches,
    observations,
    with_run_id,
    workspace_directory,
)
from agent_subprocess import (
    Client, ProviderInfo, Prompt, ReportSpec, ReportType, RunEvent, RunRequest, RunResult, RunSettingError, SessionRequest, TaskReport, _client, _protocol_tables,
)
from agent_subprocess._core import _BundledCore
from agent_subprocess._transport import core_transport as _core_transport

SPEC = ReportSpec((ReportType("checks_finished", {"passed": "boolean"}),))

MIB = 1_048_576
BAD_EXECUTABLE = "Use a trusted codex or claude command with an absolute executable path."
BAD_USAGE = "include_usage must be a boolean."
BAD_DEADLINE = "The deadline must be a finite number of seconds above zero."
FLOOD_MARKER = "PROVIDER-DIAGNOSTIC"
FLOOD = {"stderr": FLOOD_MARKER + "\n", "repeat": 200_000}
HOLD = [READ_PROMPT, {"emit": {"type": "turn.started"}}, {"sleep_ms": 60_000}]


class SessionRequestPickleTest(unittest.TestCase):
    def test_loads_a_0_5_0_request_as_persistent(self):
        # Protocol 4 output from 0.5.0, before the session slot was added.
        payload = (
            b"\x80\x04\x95x\x00\x00\x00\x00\x00\x00\x00"
            b"\x8c\x18agent_subprocess._models\x94\x8c\x0eSessionRequest\x94\x93\x94)\x81\x94]\x94("
            b"\x8c\x05codex\x94\x8c\x01.\x94\x8c\ntest-model\x94N\x88"
            b"\x8c\x08user_cli\x94\x8c\x03ask\x94N\x8c\nSaved chat\x94NNNNNN\x89eb."
        )
        request = pickle.loads(payload)
        self.assertEqual(request.session, "persistent")
        self.assertEqual(
            request, SessionRequest("codex", ".", workspace_trusted=True, model="test-model", title="Saved chat",
                                    model_literal=True),  # a stored model stays the literal ID
        )

    def test_preserves_an_explicit_ephemeral_request(self):
        request = SessionRequest("codex", ".", workspace_trusted=True, session="ephemeral")
        self.assertEqual(pickle.loads(pickle.dumps(request)), request)


class RunPickleTest(unittest.TestCase):
    def test_run_setting_error_preserves_its_constructor_arguments(self):
        error = RunSettingError("unsupported_setting", "Omit output_schema.")
        restored = pickle.loads(pickle.dumps(error))
        self.assertIs(type(restored), RunSettingError)
        self.assertEqual((restored.code, restored.message, str(restored)),
                         (error.code, error.message, str(error)))

    def test_pre_schema_state_gets_a_none_default(self):
        for original, name in (
            (RunRequest("claude", ".", Prompt.text("Synthetic.")), "output_schema"),
            (RunRequest("claude", ".", Prompt.text("Synthetic."), output_schema={}), "reports"),
            (RunResult("r1", "claude", "succeeded", "Ready."), "structured_output"),
            (RunEvent("r1", "claude", 1, "started"), "report"),
        ):
            with self.subTest(name=name):
                cls = type(original)
                restored = cls.__new__(cls)
                restored.__setstate__(original.__getstate__()[:[f.name for f in dataclasses.fields(original)].index(name)])
                self.assertIsNone(getattr(restored, name))
                self.assertEqual(restored, original)
                self.assertEqual(pickle.loads(pickle.dumps(original)), original)


class ReportTypesTest(unittest.TestCase):
    def test_report_types_snapshot_their_input_once(self):
        fields = {"passed": "boolean"}
        kinds = [ReportType("checks_finished", fields)]
        spec = ReportSpec(kinds)
        fields["count"] = "integer"
        kinds.append(ReportType("other", {"n": "number"}))
        self.assertEqual(spec, SPEC)
        with self.assertRaises(TypeError):
            spec.reports[0].fields["count"] = "integer"

    def test_report_requests_and_events_pickle_for_worker_processes(self):
        report = TaskReport("checks_finished", {"passed": True})
        for original in (
            RunRequest("claude", ".", Prompt.text("Synthetic."), reports=SPEC),
            RunEvent("r1", "claude", 1, "report", report=report),
        ):
            with self.subTest(kind=type(original).__name__):
                restored = pickle.loads(pickle.dumps(original))
                self.assertEqual(restored, original)
        with self.assertRaises(TypeError):
            pickle.loads(pickle.dumps(report)).fields["passed"] = False

    def test_equal_reports_hash_equal(self):
        claims = {TaskReport("done", {"count": 2}), TaskReport("done", {"count": 2}), TaskReport("done", {"count": 3})}
        self.assertEqual(len(claims), 2)
        self.assertEqual(hash(SPEC), hash(ReportSpec([ReportType("checks_finished", {"passed": "boolean"})])))

    def test_reprs_hide_report_requests_and_payloads(self):
        report = TaskReport("checks_finished", {"secret": "synthetic-private"})
        event = RunEvent("r1", "claude", 1, "report", report=report)
        request = RunRequest("claude", ".", Prompt.text("Synthetic."), reports=SPEC)
        for value in (report, event, request):
            self.assertNotIn("synthetic-private", repr(value))
            self.assertNotIn("passed", repr(value))


class _FakeCodexTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    """A temporary workspace and a fake Codex that runs the given steps."""

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.workspace = self.root / "workspace.with spaces"
        self.workspace.mkdir()
        self.fake = fake_cli()

    def client(self, *steps):
        return self.client_for(codex_scenario(*steps))

    def client_for(self, scenario):
        return Client(executables={"codex": install_fake(self.root, "codex", scenario)})

    def request(self, **kwargs):
        kwargs.setdefault("cwd", self.workspace)
        kwargs.setdefault("prompt", Prompt.text("Follow the synthetic instructions."))
        kwargs.setdefault("deadline_seconds", 20)
        return RunRequest("codex", **kwargs)

    async def wait_for_marker(self, name, timeout=20):
        """Wait for a file the fake creates once it reached a known state."""
        deadline = time.monotonic() + timeout
        while not (self.root / name).exists():
            if time.monotonic() > deadline:
                self.fail(f"the fake never created {name}")
            await asyncio.sleep(0.01)

    async def events_of(self, session):
        return [event async for event in session.events()]

    async def assert_rejected(self, request):
        """The run fails as invalid_request and the provider is never started."""
        try:
            result = await self.client(READ_PROMPT, *ANSWER).run(request)
        except RunSettingError as error:
            self.assertEqual(error.code, "invalid_request")
        else:
            self.assertEqual(result.status, "failed", request)
            self.assertEqual(result.error.code, "invalid_request", request)
        self.assertEqual(observations(self.root), [], "a provider was launched")

    def assert_ran_in(self, directory):
        (run,) = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertTrue(Path(run["cwd"]).samefile(directory))

    async def assert_succeeds(self, client, request):
        start = _client.CoreTransport
        transport = None

        def capture(*args, **kwargs):
            nonlocal transport
            transport = start(*args, **kwargs)
            return transport

        try:
            with patch.object(_client, "CoreTransport", capture):
                result = await client.run(request)
        finally:
            if transport is not None:
                # The core inherits the host cwd. Windows keeps it open until the core exits.
                await asyncio.wait_for(transport.closed(), RELEASE_BOUND)
        self.assertEqual((result.status, result.error), ("succeeded", None))
        return result


class RunValidationTest(_FakeCodexTest):
    async def test_malformed_schema_run_selector_is_invalid_request(self):
        await self.assert_rejected(self.request(permissions=123, output_schema={}))

    async def test_report_specs_the_sdk_cannot_encode_fail_before_any_launch(self):
        # The core checks names, counts and kinds once a route is eligible.
        for reports in (
            {"reports": []},
            ReportSpec(({"name": "ok", "fields": {"n": "integer"}},)),
            ReportSpec((ReportType("ok", {1: "integer"}),)),
            ReportSpec((ReportType("ok", {"n": 1}),)),
            ReportSpec((ReportType(1, {"n": "integer"}),)),
        ):
            with self.subTest(reports=reports):
                await self.assert_rejected(self.request(reports=reports))

    async def test_refused_reports_raise_before_any_launch(self):
        # Where fresh prompt_only Codex reports have evidence, the refused
        # route is workspace_read and the remedy names the verified one.
        verified = ("reports", "codex", host_os(), "prompt_only", "ephemeral") in _protocol_tables.RUN_EVIDENCE
        request = self.request(reports=SPEC, permissions="workspace_read" if verified else "prompt_only")
        with self.assertRaises(RunSettingError) as refusal:
            async with self.client(READ_PROMPT, *ANSWER).start(request):
                self.fail("preflight yielded a handle")
        self.assertEqual(refusal.exception.code, "unsupported_setting")
        self.assertIn("reports", refusal.exception.message)
        self.assertTrue(refusal.exception.message.endswith("omit output_schema, keep reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds."))
        self.assertEqual(observations(self.root), [], "a provider was launched")

    async def test_invalid_deadlines_fail_before_any_launch(self):
        for deadline in (math.nan, math.inf, -math.inf, True, 0, -1, "1", None):
            with self.subTest(deadline=deadline):
                await self.assert_rejected(self.request(deadline_seconds=deadline))

    async def test_invalid_prompts_fail_before_any_launch(self):
        prompts = {
            "unencodable": Prompt("\ud800"),
            "over 1 MiB": Prompt("a" * (MIB + 1)),
            "over 1 MiB in UTF-8": Prompt("é" * (MIB // 2 + 1)),
            "over 8 MiB": Prompt("a" * (8 * MIB + 1)),
            "empty": Prompt(""),
            "blank": Prompt(" \n\t"),
            "NUL": Prompt("a\0b"),
            "not text": Prompt(b"bytes"),
            "not a Prompt": "plain text",
        }
        for name, prompt in prompts.items():
            with self.subTest(prompt=name):
                await self.assert_rejected(self.request(prompt=prompt))

    async def test_prompt_of_exactly_one_mebibyte_runs(self):
        client = self.client(READ_PROMPT, *ANSWER)
        await self.assert_succeeds(client, self.request(prompt=Prompt("a" * MIB)))

    async def test_invalid_workspaces_fail_before_any_launch(self):
        file = self.root / "file"
        file.write_text("not a directory")
        workspaces = {
            "missing": self.root / "missing",
            "a file": file,
            "unrepresentable": "\udc80workspace",
            "not a path": 42,
            "none": None,
        }
        for name, cwd in workspaces.items():
            with self.subTest(cwd=name):
                await self.assert_rejected(self.request(cwd=cwd))

    async def test_invalid_session_fields_fail_before_any_launch(self):
        fields = {
            "unknown mode": {"session": "durable"},
            "no mode": {"session": None},
            "ID not text": {"resume_session_id": 5},
            "ID not canonical": {
                "session": "persistent",
                "resume_session_id": "00000000-0000-4000-8000-00000000000A",
            },
            "ID empty": {"session": "persistent", "resume_session_id": ""},
        }
        for name, extra in fields.items():
            with self.subTest(fields=name):
                await self.assert_rejected(self.request(**extra))

    async def test_relative_workspace_resolves_against_the_host_directory(self):
        client = self.client(READ_PROMPT, *ANSWER)
        with chdir(self.root):
            await self.assert_succeeds(client, self.request(cwd="workspace.with spaces"))
        self.assert_ran_in(self.workspace)

    async def test_empty_workspace_selects_the_current_directory(self):
        client = self.client(READ_PROMPT, *ANSWER)
        with chdir(self.workspace):
            await self.assert_succeeds(client, self.request(cwd=""))
        self.assert_ran_in(self.workspace)

    async def test_workspace_run_drains_the_core_after_receiving_a_result(self):
        from test_sdk_conformance import HELLO, READY

        fake = fake_core()
        binary = self.root / fake.name
        release = self.root / "release"
        transport = None
        closed = _core_transport.CoreTransport.closed
        drained = False

        def held_core(_, operation, sink, **options):
            nonlocal transport
            steps = [
                HELLO, {"read_stdin": {"lines": 1}},
                {"emit": {"type": "finished", "result": READY}},
                {"wait_for_file": release.name, "timeout_ms": 60000},
            ]
            scenario = with_run_id(allowing({"stdin": "on_demand", "steps": steps}, operation.run_id), operation.run_id)
            install_sidecar(fake, binary, scenario, "core.observations.jsonl")
            transport = _core_transport.CoreTransport(binary, operation, sink, **options)
            return transport

        async def release_on_cleanup(owner):
            nonlocal drained
            self.assertIsNone(owner._process.returncode, "the core exited before cleanup began")
            release.touch()
            await closed(owner)
            drained = True

        client = Client(executables={"codex": self.root / "missing-codex"})
        try:
            with chdir(self.workspace), patch.object(_client, "CoreTransport", held_core), patch.object(
                _core_transport.CoreTransport, "closed", release_on_cleanup,
            ):
                await self.assert_succeeds(client, self.request(cwd=""))
            self.assertTrue(drained, "the fixture returned while the core still held the workspace")
        finally:
            if transport is not None and not drained:
                release.touch()
                await asyncio.wait_for(closed(transport), RELEASE_BOUND)

    async def test_path_and_tuple_overrides_are_accepted(self):
        scenario = codex_scenario(READ_PROMPT, *ANSWER)
        launcher = install_fake(self.root, "codex", scenario)
        binary = self.root / ("agent-codex.exe" if sys.platform == "win32" else "agent-codex")
        install_sidecar(self.fake, binary, scenario, "codex.observations.jsonl")
        overrides = {
            "Path": binary,
            "str": str(binary),
            "tuple of Paths": tuple(map(Path, launcher)),
            "tuple of strings": launcher,
        }
        for name, override in overrides.items():
            with self.subTest(override=name):
                client = Client(executables={"codex": override})
                await self.assert_succeeds(client, self.request())


class ClientValidationTest(_FakeCodexTest):
    def test_constructor_rejects_untrusted_executables(self):
        absolute = str(self.root / "codex")
        invalid = {
            "relative string": {"codex": "codex"},
            "relative Path": {"codex": Path("codex")},
            "relative launcher": {"codex": ("codex", absolute)},
            "unknown provider": {"gemini": absolute},
            "empty tuple": {"codex": ()},
            "non-path argument": {"codex": (absolute, 3)},
            "NUL character": {"codex": absolute + "\0"},
            "not a command": {"codex": 5},
            "no mapping": 1,
            "pairs, not a mapping": [("codex", absolute)],
        }
        for name, executables in invalid.items():
            with self.subTest(executables=name):
                with self.assertRaises(ValueError) as caught:
                    Client(executables=executables)
                self.assertEqual(str(caught.exception), BAD_EXECUTABLE)

    async def test_list_providers_rejects_bad_arguments_before_any_launch(self):
        # Both providers are faked, so a probe of either would be recorded, never run for real.
        client = Client(
            executables={
                provider: install_fake(self.root, provider, scenario)
                for provider, scenario in (
                    ("codex", codex_scenario(READ_PROMPT, *ANSWER)),
                    ("claude", {"version": "2.1.330 (Claude Code)"}),
                )
            }
        )
        calls = [
            *({"include_usage": value} for value in (1, 0, "yes", None)),
            *({"deadline_seconds": value} for value in (math.nan, math.inf, True, 0, -1, "1")),
        ]
        for arguments in calls:
            with self.subTest(arguments=arguments):
                with self.assertRaises(ValueError) as caught:
                    await client.list_providers(**arguments)
                expected = BAD_DEADLINE if "deadline_seconds" in arguments else BAD_USAGE
                self.assertEqual(str(caught.exception), expected)
                for provider in ("codex", "claude"):
                    self.assertEqual(observations(self.root, provider), [], provider)


class SessionBehaviorTest(_FakeCodexTest):
    async def test_repeated_cancel_returns_the_identical_result(self):
        async with self.client(*HOLD).start(self.request()) as session:
            stream = session.events()
            self.assertEqual((await anext(stream)).kind, "started")
            first = await session.cancel()
            second = await session.cancel()
            self.assertIs(first, second)
            self.assertIs(await session.wait(), first)
            self.assertEqual((first.status, first.error.code), ("cancelled", "cancelled"))
        self.assertIs(await session.cancel(), first)

    async def test_cancel_after_the_result_returns_the_result(self):
        async with self.client(READ_PROMPT, *ANSWER).start(self.request()) as session:
            result = await session.wait()
            self.assertEqual(result.status, "succeeded")
            self.assertIs(await session.cancel(), result)

    async def test_a_second_event_iterator_raises(self):
        async with self.client(READ_PROMPT, *ANSWER).start(self.request()) as session:
            first = session.events()
            head = await asyncio.wait_for(anext(first), 20)
            with self.assertRaises(RuntimeError):
                await asyncio.wait_for(anext(session.events()), 20)
            # The refused iterator leaves the first one intact.
            events = [head, *[event async for event in first]]
            self.assertEqual(events[-1].kind, "finished")

    async def test_run_id_correlates_the_session_events_and_result(self):
        async with self.client(READ_PROMPT, *ANSWER).start(self.request()) as session:
            events = await self.events_of(session)
            result = await session.wait()
        self.assertIsInstance(session.run_id, str)
        self.assertTrue(session.run_id)
        self.assertEqual({event.run_id for event in events}, {session.run_id})
        self.assertEqual(result.run_id, session.run_id)

    async def test_cancelling_one_waiter_leaves_the_session_and_other_waiters(self):
        gate = self.root / "gate"
        steps = [
            READ_PROMPT,
            {"touch": "held"},
            {"wait_for_file": "gate", "timeout_ms": 30_000},
            *ANSWER,
        ]
        async with self.client(*steps).start(self.request()) as session:
            waiting = [asyncio.Event(), asyncio.Event()]

            async def wait_after(entered):
                entered.set()
                return await session.wait()

            cancelled, other = (asyncio.create_task(wait_after(event)) for event in waiting)
            for entered in waiting:
                await entered.wait()
            await self.wait_for_marker("held")
            cancelled.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await cancelled
            # A cancel that reached the session would settle the run as cancelled.
            gate.touch()
            result = await asyncio.wait_for(other, 20)
            self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
            self.assertIs(await session.wait(), result)

    async def test_provider_stderr_flood_neither_blocks_nor_leaks(self):
        outcomes = {
            "answer": (ANSWER, "succeeded", "Ready."),
            "failure": ([{"exit": 1}], "failed", None),
        }
        for name, (tail, status, text) in outcomes.items():
            with self.subTest(outcome=name):
                # Each outcome has its own fake and observation file, so the
                # marker proves that this run, not another one, got past the flood.
                home = self.root / name
                home.mkdir()
                scenario = codex_scenario(READ_PROMPT, FLOOD, {"touch": "flooded"}, *tail)
                client = Client(executables={"codex": install_fake(home, "codex", scenario)})
                async with client.start(self.request()) as session:
                    events = await self.events_of(session)
                    result = await session.wait()
                self.assertEqual((result.status, result.text), (status, text))
                if name == "failure":
                    self.assertEqual(result.error.code, "protocol_error")
                # Serialize every public field, including the ones repr hides.
                public = json.dumps([dataclasses.asdict(item) for item in (*events, result)])
                self.assertNotIn(FLOOD_MARKER, public)
                self.assertTrue((home / "flooded").exists())
                self.assertIn("run", [entry["kind"] for entry in launches(home)])

    async def test_cancellation_during_startup_settles_cancelled(self):
        scenario = codex_scenario(READ_PROMPT, *ANSWER)
        # The account check marks itself and holds on a gate that is never opened,
        # so the run is in startup when it is cancelled.
        scenario["account"]["before"] = [
            {"touch": "account-check"},
            {"wait_for_file": "never-opened", "timeout_ms": 60_000},
        ]
        async with self.client_for(scenario).start(self.request()) as session:
            await self.wait_for_marker("account-check")
            result = await session.cancel()
            events = await self.events_of(session)
        self.assertEqual((result.status, result.error.code), ("cancelled", "cancelled"))
        self.assertEqual([event.kind for event in events], ["finished"])
        self.assertIs(events[-1].result, result)
        self.assertNotIn("run", [entry["kind"] for entry in launches(self.root)])

    async def test_deadline_after_early_pipe_close_leaves_the_loop_handler_silent(self):
        loop = asyncio.get_running_loop()
        original = loop.get_exception_handler()
        contexts = []
        loop.set_exception_handler(lambda _loop, context: contexts.append(context))
        try:
            client = self.client(
                READ_PROMPT,
                {"ignore_sigterm": True},
                {"close_stdio": True},
                # Written after the pipes closed, so the deadline can only have
                # fired once the SDK's readers had already seen EOF.
                {"touch": "pipes-closed"},
                {"sleep_ms": 60_000},
            )
            result = await client.run(self.request(deadline_seconds=3))
        finally:
            loop.set_exception_handler(original)
        self.assertTrue((self.root / "pipes-closed").exists(), "the deadline beat the pipe closure")
        self.assertEqual((result.status, result.error.code), ("timed_out", "timeout"))
        self.assertEqual(contexts, [])


class InventoryTypeTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_list_providers_returns_provider_info_for_both_providers_in_order(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            signed_in = {
                "codex": codex_scenario(),
                "claude": {
                    "version": "2.1.330 (Claude Code)",
                    "account": {
                        "result": {
                            "loggedIn": True,
                            "authMethod": "claude.ai",
                            "apiProvider": "firstParty",
                            "subscriptionType": "max",
                        }
                    },
                },
            }
            client = Client(
                executables={name: install_fake(root, name, scenario) for name, scenario in signed_in.items()}
            )
            entries = await client.list_providers()
        self.assertEqual([entry.provider for entry in entries], ["codex", "claude"])
        for entry in entries:
            self.assertIsInstance(entry, ProviderInfo)
            self.assertEqual((entry.auth_status, entry.error), ("signed_in", None))
        self.assertEqual([entry.plan for entry in entries], ["prolite", "max"])


class PromptFromFileTest(unittest.TestCase):
    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def test_loads_utf8_text_from_a_path_or_string(self):
        path = self.root / "task.md"
        path.write_bytes("A Unicode ✓ prompt".encode())
        self.assertEqual(Prompt.from_file(path), Prompt("A Unicode ✓ prompt"))
        self.assertEqual(Prompt.from_file(str(path)), Prompt("A Unicode ✓ prompt"))

    def test_accepts_exactly_one_mebibyte_and_rejects_more(self):
        path = self.root / "task.md"
        path.write_bytes(b"a" * MIB)
        self.assertEqual(len(Prompt.from_file(path).content), MIB)
        path.write_bytes(b"a" * (MIB + 1))
        with self.assertRaisesRegex(ValueError, "1 MiB"):
            Prompt.from_file(path)

    def test_rejects_anything_but_a_utf8_regular_file(self):
        invalid = self.root / "invalid.md"
        invalid.write_bytes(b"\xff\xfe")
        for path in (self.root, self.root / "missing.md", invalid):
            with self.subTest(path=path.name), self.assertRaises(ValueError):
                Prompt.from_file(path)
        # The old assertion names the decoding error itself, not any ValueError.
        with self.assertRaises(UnicodeError):
            Prompt.from_file(invalid)


class PickledClientTest(unittest.TestCase):
    def test_a_client_pickled_before_the_module_split_still_loads(self):
        data = (b"\x80\x02cagent_subprocess._client\nClient\nq\x00)\x81q\x01}q\x02(X\x0c\x00\x00\x00_executablesq\x03}q\x04"
                b"X\x05\x00\x00\x00_coreq\x05cagent_subprocess._core\n_BundledCore\nq\x06K\x01\x85q\x07Rq\x08ub.")
        # The default core, whatever CORE_PATH the environment of this test sets.
        self.assertEqual(vars(pickle.loads(data)), {"_executables": {}, "_core": _BundledCore.DEFAULT})


class CaseFolderTest(unittest.TestCase):
    """The removal of a case folder that Windows still holds, on a patched clock."""

    def remove(self, windows: bool, *failures: str) -> int:
        """Remove a folder whose first removals fail as `failures` say; return the attempts.

        A "refused" one detaches the finalizer, removes a part and raises; a
        "silent" one returns although the folder is left.
        """
        real = tempfile.TemporaryDirectory.cleanup
        attempts, now = [], [0.0]

        def cleanup(folder):
            attempts.append(folder)
            if len(attempts) > len(failures):
                return real(folder)
            if failures[len(attempts) - 1] == "refused":
                folder._finalizer.detach()
                (Path(folder.name) / "part").unlink(missing_ok=True)
                raise PermissionError(32, "in use")

        def sleep(seconds):
            now[0] += seconds

        folder = workspace_directory()
        self.addCleanup(real, folder)
        (Path(folder.name) / "part").touch()
        with (
            patch.object(_scenarios, "WINDOWS", windows),
            patch.object(_scenarios, "time", SimpleNamespace(monotonic=lambda: now[0], sleep=sleep)),
            patch.object(tempfile.TemporaryDirectory, "cleanup", cleanup),
        ):
            folder.cleanup()
        self.assertFalse(Path(folder.name).exists())
        return len(attempts)

    def test_windows_retries_until_the_folder_is_gone(self):
        self.assertEqual(self.remove(True, "refused", "silent"), 3)

    def test_a_folder_that_stays_fails(self):
        for windows, failure, raised in (
            (True, "refused", PermissionError), (True, "silent", OSError),
            (False, "refused", PermissionError), (False, "silent", OSError),
        ):  # fmt: skip
            with self.subTest(windows=windows, failure=failure), self.assertRaises(raised):
                self.remove(windows, *[failure] * 1000)


if __name__ == "__main__":
    unittest.main()
