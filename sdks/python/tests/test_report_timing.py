"""Self-test and calibration of the local report timing observer (R2c.2).

A fake provider holds its final answer behind a barrier that the test
releases only after public iteration delivered the report. The observer
must then see report delivery < final forward on one shared monotonic
clock, and for Codex also intermediate forward < report delivery, so both
directions are checked. The same observer
must fail a report taken from the final Codex item and call a tie
inconclusive.
"""

import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import _report_timing
from _binaries import fake_cli, needs_debug_core, real_core
from _scenarios import install_fake
from agent_subprocess import Client, Prompt, RunRequest, _client
from agent_subprocess._core import CORE_PATH_VARIABLE
from test_conformance import fixture_preflight, CONFINE_HOOK, FIXTURE_ACCOUNTS, HOOK_PREFIX, report_scenario, report_spec

MARKER = '@@report {"name":"checks_finished","fields":{"passed":true,"count":2}}'
SPEC = report_spec({"reports": [{"name": "checks_finished", "fields": {"passed": "boolean", "count": "integer"}}]})
RELEASE = "release"


class VerdictTest(unittest.TestCase):
    def test_orders_ties_and_missing_reports(self):
        completions = [(1, 100), (2, 200)]
        self.assertEqual(_report_timing.verdict("claude", completions, [150]), _report_timing.PASS)
        self.assertEqual(_report_timing.verdict("claude", completions, [200]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing.verdict("claude", completions, [250]), _report_timing.FAIL)
        self.assertEqual(_report_timing.verdict("claude", completions, []), _report_timing.FAIL)
        self.assertEqual(_report_timing.verdict("codex", [(1, 200)], [150]), _report_timing.FAIL)

    def test_delta_verdict_requires_the_same_message_and_strict_order(self):
        self.assertEqual(_report_timing.delta_verdict([(1, 200)], [(1, 100)]), _report_timing.PASS)
        self.assertEqual(_report_timing.delta_verdict([(1, 200)], [(1, 200)]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing.delta_verdict([(1, 200)], [(1, 300)]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([(2, 200)], [(1, 100)]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([], [(1, 100)]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([(1, 200), (2, 300)], [(1, 100)]), _report_timing.FAIL)

    def test_messages_count_each_first_completion_once(self):
        messages = _report_timing.Messages()
        start = {"type": "stream_event", "parent_tool_use_id": None,
                 "event": {"type": "message_start", "message": {"id": "m"}}}
        stop = {"type": "stream_event", "parent_tool_use_id": None, "event": {"type": "message_stop"}}
        assistant = {"type": "assistant", "parent_tool_use_id": None, "message": {"id": "m"}}
        self.assertIsNone(messages.completion(start))
        delta = {"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Synthetic."}}}
        self.assertEqual(messages.delta(delta), 1)
        self.assertIsNone(messages.delta(delta | {"parent_tool_use_id": "nested"}))
        self.assertEqual([messages.completion(record) for record in (assistant, stop)], [1, None])
        self.assertIsNone(messages.delta(delta))
        unknown = _report_timing.Messages()
        self.assertIsNone(unknown.delta(delta))
        item = {"type": "item.completed", "item": {"type": "agent_message", "id": "a"}}
        self.assertEqual([messages.completion(item), messages.completion(item)], [2, None])


class LauncherTest(unittest.TestCase):
    def test_native_interpreter_launcher_preserves_arguments_and_stdin(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve() / "observer with spaces and café"
            root.mkdir()
            python = sys.executable
            child = [python, "-c", (
                "import json, sys; "
                "print(json.dumps({'argv': sys.argv[1:], 'stdin': sys.stdin.read()}))"
            )]
            windows_python = r"C:\Program Files\Python\python.exe"
            with patch.object(_report_timing.sys, "executable", windows_python):
                executable = _report_timing.install(root, child, root / "timing.jsonl")
            self.assertEqual(executable[0], windows_python)
            self.assertEqual(len(executable), 2)
            self.assertEqual(Path(executable[1]).parent, root)
            args = ["space value", 'double"quote', "trailing\\", "café", r"C:\folder with spaces\file"]
            # Run the identical entry point with this host's native interpreter.
            result = subprocess.run([python, *executable[1:], *args], input="Synthetic input.\n",
                                    capture_output=True, text=True, check=True, timeout=15)
            self.assertEqual(json.loads(result.stdout), {"argv": args, "stdin": "Synthetic input.\n"})
            self.assertEqual(result.stderr, "")


class BarrierCalibrationTest(unittest.IsolatedAsyncioTestCase):
    @needs_debug_core
    async def test_barrier_released_after_public_delivery_qualifies(self):
        for provider in ("claude", "codex"):
            with self.subTest(provider=provider):
                completions, reports = await self.observe(provider, final_only=False)
                if provider == "codex":
                    # The reverse direction: the core reads the report's item only after the proxy forwarded it.
                    self.assertLess(completions[0][1], reports[0], "the shared clock went backwards")
                self.assertEqual(_report_timing.verdict(provider, completions, reports), _report_timing.PASS)

    @needs_debug_core
    async def test_report_from_the_final_codex_item_fails(self):
        completions, reports = await self.observe("codex", final_only=True)
        self.assertEqual(len(reports), 1)
        self.assertEqual(_report_timing.verdict("codex", completions, reports), _report_timing.FAIL)

    async def observe(self, provider: str, *, final_only: bool):
        """Run the fixture route through the observer; return its log and report times."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            workspace = root / "workspace"
            workspace.mkdir()
            run = report_scenario(provider, MARKER)
            steps = run["steps"]
            if final_only:
                steps[:2] = [{"emit": {"type": "item.completed", "item": {
                    "id": "final", "type": "agent_message", "text": MARKER + "\nDone."}}}]
            else:
                # Hold the final completion until the test saw the report.
                # Claude reports from its delta, before the message's completed snapshot.
                steps.insert(-4 if provider == "claude" else -2,
                             {"wait_for_file": RELEASE, "timeout_ms": 15000})
            argv = list(install_fake(root, provider, {"account": {"result": FIXTURE_ACCOUNTS[provider]}, "run": run}))
            log = root / "observer.jsonl"
            executable = _report_timing.install(root, argv, log)
            hooks = {CORE_PATH_VARIABLE: str(real_core()), HOOK_PREFIX + "FIXTURE_CLI": executable[0],
                     CONFINE_HOOK: str(root)}
            request = RunRequest(provider, workspace, Prompt.text("Report the synthetic milestone."),
                                 deadline_seconds=20, reports=SPEC)
            reports = []
            with patch.dict(os.environ, hooks), patch.object(_client, "preflight", fixture_preflight):
                async with Client(executables={provider: tuple(executable)}).start(request) as session:
                    async for event in session.events():
                        if event.kind == "report":
                            reports.append(time.monotonic_ns())
                            (root / RELEASE).touch()
                    result = await session.wait()
            self.assertEqual((result.status, result.text), ("succeeded", "Done."), result.error)
            self.assertNotIn(str(fake_cli()), log.read_text("utf-8"))
            return _report_timing.read_log(log), reports
