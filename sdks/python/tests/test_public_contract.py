"""Pin the public behavior of run validation and sessions through the fake CLI.

Failures are asserted by error code and by "no provider launched", never by
message text, because wire-conversion checks may move from Python to the core.
These tests hold for every runtime behind `Client`, so they must pass
unchanged after the cutover to the Rust core.
"""

import asyncio
import math
import shutil
import sys
import tempfile
import unittest
from contextlib import chdir
from pathlib import Path

from _binaries import fake_cli, write_scenario
from _scenarios import ANSWER, READ_PROMPT, codex_scenario, install_codex, launches, observations
from agent_subprocess import Client, Prompt, RunRequest

MIB = 1_048_576
BAD_EXECUTABLE = "Use a trusted codex or claude command with an absolute executable path."
BAD_DEADLINE = "The deadline must be a finite number of seconds above zero."
FLOOD_MARKER = "PROVIDER-DIAGNOSTIC"
FLOOD = {"stderr": FLOOD_MARKER + "\n", "repeat": 200_000}
HOLD = [READ_PROMPT, {"emit": {"type": "turn.started"}}, {"sleep_ms": 60_000}]


class _FakeCodexTest(unittest.IsolatedAsyncioTestCase):
    """A temporary workspace and a fake Codex that runs the given steps."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.workspace = self.root / "workspace.with spaces"
        self.workspace.mkdir()
        self.fake = fake_cli()

    def client(self, *steps, **scenario):
        override = install_codex(self.root, codex_scenario(*steps, **scenario))
        return Client(executables={"codex": override})

    def request(self, **kwargs):
        kwargs.setdefault("cwd", self.workspace)
        kwargs.setdefault("prompt", Prompt.text("Follow the synthetic instructions."))
        kwargs.setdefault("deadline_seconds", 20)
        return RunRequest("codex", **kwargs)

    async def events_of(self, session):
        return [event async for event in session.events()]

    async def assert_rejected(self, request):
        """The run fails as invalid_request and the provider is never started."""
        result = await self.client(READ_PROMPT, *ANSWER).run(request)
        self.assertEqual(result.status, "failed", request)
        self.assertEqual(result.error.code, "invalid_request", request)
        self.assertEqual(observations(self.root), [], "a provider was launched")

    def assert_ran_in(self, directory):
        (run,) = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertTrue(Path(run["cwd"]).samefile(directory))

    async def assert_succeeds(self, client, request):
        result = await client.run(request)
        self.assertEqual((result.status, result.error), ("succeeded", None))
        return result


class RunValidationTest(_FakeCodexTest):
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

    async def test_path_and_tuple_overrides_are_accepted(self):
        scenario = codex_scenario(READ_PROMPT, *ANSWER)
        launcher = install_codex(self.root, scenario)
        binary = self.root / ("agent-codex.exe" if sys.platform == "win32" else "agent-codex")
        shutil.copy2(self.fake, binary)
        # A copy of the fake reads the sidecar scenario next to it.
        write_scenario(
            binary.with_name(binary.name + ".scenario.json"), scenario, "codex.observations.jsonl"
        )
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
        }
        for name, executables in invalid.items():
            with self.subTest(executables=name):
                with self.assertRaises(ValueError) as caught:
                    Client(executables=executables)
                self.assertEqual(str(caught.exception), BAD_EXECUTABLE)

    async def test_list_providers_rejects_bad_arguments_before_any_launch(self):
        client = self.client(READ_PROMPT, *ANSWER)
        for include_usage in (1, 0, "yes", None):
            with self.subTest(include_usage=include_usage):
                with self.assertRaises(ValueError) as caught:
                    await client.list_providers(include_usage=include_usage)
                self.assertEqual(str(caught.exception), "include_usage must be a boolean.")
        for deadline in (math.nan, math.inf, True, 0, -1, "1"):
            with self.subTest(deadline=deadline):
                with self.assertRaises(ValueError) as caught:
                    await client.list_providers(deadline_seconds=deadline)
                self.assertEqual(str(caught.exception), BAD_DEADLINE)
        self.assertEqual(observations(self.root), [])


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
            with self.assertRaises(RuntimeError):
                await self.events_of(session)
                await self.events_of(session)

    async def test_cancelling_one_waiter_leaves_the_session_and_other_waiters(self):
        gate = self.root / "gate"
        steps = [READ_PROMPT, {"wait_for_file": "gate", "timeout_ms": 30_000}, *ANSWER]
        async with self.client(*steps).start(self.request()) as session:
            cancelled = asyncio.create_task(session.wait())
            other = asyncio.create_task(session.wait())
            await asyncio.sleep(0.2)
            cancelled.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await cancelled
            # The provider is still held, so a propagated cancel would settle the other waiter.
            await asyncio.sleep(0.2)
            self.assertFalse(other.done())
            gate.touch()
            result = await asyncio.wait_for(other, 20)
            self.assertEqual((result.status, result.text), ("succeeded", "Ready."))
            self.assertIs(await session.wait(), result)

    async def test_provider_stderr_flood_neither_blocks_nor_leaks(self):
        outcomes = {
            "answer": [READ_PROMPT, FLOOD, *ANSWER],
            "failure": [READ_PROMPT, FLOOD, {"exit": 1}],
        }
        for name, steps in outcomes.items():
            with self.subTest(outcome=name):
                async with self.client(*steps).start(self.request()) as session:
                    events = await self.events_of(session)
                    result = await session.wait()
                self.assertEqual(result.status, "succeeded" if name == "answer" else "failed")
                self.assertNotIn(FLOOD_MARKER, repr((events, result)))

    async def test_cancellation_during_startup_settles_cancelled(self):
        scenario = codex_scenario(READ_PROMPT, *ANSWER)
        # The account check stalls, so the run is still in startup when it is cancelled.
        scenario["account"]["before"] = [{"sleep_ms": 60_000}]
        client = Client(executables={"codex": install_codex(self.root, scenario)})
        async with client.start(self.request()) as session:
            await self.wait_for_account_check()
            result = await session.cancel()
            events = await self.events_of(session)
        self.assertEqual((result.status, result.error.code), ("cancelled", "cancelled"))
        self.assertEqual([event.kind for event in events], ["finished"])
        self.assertIs(events[-1].result, result)
        self.assertNotIn("run", [entry["kind"] for entry in launches(self.root)])

    async def wait_for_account_check(self):
        for _ in range(200):
            if "account" in [entry["kind"] for entry in launches(self.root)]:
                return
            await asyncio.sleep(0.05)
        self.fail("the account check never started")


class PromptFromFileTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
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
        with self.assertRaises(ValueError):
            Prompt.from_file(path)

    def test_rejects_anything_but_a_utf8_regular_file(self):
        invalid = self.root / "invalid.md"
        invalid.write_bytes(b"\xff\xfe")
        for path in (self.root, self.root / "missing.md", invalid):
            with self.subTest(path=path.name), self.assertRaises(ValueError):
                Prompt.from_file(path)


if __name__ == "__main__":
    unittest.main()
