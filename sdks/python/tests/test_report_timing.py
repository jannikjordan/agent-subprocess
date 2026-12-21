"""Calibrate causal observation with producer barriers and coarse diagnostic clocks.

Native forwarding and public delivery share a cross-process sequence. The
same tests run with normal samples, 15.6 ms ticks and one constant tick.
Reports from the final Codex item still fail qualification.
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

import _report_timing
from _binaries import fake_cli, needs_debug_core, real_core
from _process_fixture import eventually
from _scenarios import install_fake, workspace_directory
from agent_subprocess import Client, Prompt, RunRequest, _client
from agent_subprocess._core import CORE_PATH_VARIABLE
from test_conformance import (
    CONFINE_HOOK, FIXTURE_ACCOUNTS, FIXTURE_SESSION_ID, HOOK_PREFIX,
    fixture_preflight, report_scenario, report_spec,
)

MARKER = '@@report {"name":"checks_finished","fields":{"passed":true,"count":2}}'
SPEC = report_spec({"reports": [{"name": "checks_finished", "fields": {"passed": "boolean", "count": "integer"}}]})
RELEASE = "release"


class VerdictTest(unittest.TestCase):
    def test_causal_orders_and_missing_reports_with_equal_clock_samples(self):
        stamp = lambda order: _report_timing.Observation("run", order, 0)
        completions = [(1, stamp(1)), (2, stamp(3))]
        for provider in ("claude", "codex"):
            self.assertEqual(_report_timing._verdict(provider, completions, [stamp(2)]), _report_timing.PASS)
            self.assertEqual(_report_timing._verdict(provider, completions, [stamp(3)]), _report_timing.INCONCLUSIVE)
            self.assertEqual(_report_timing._verdict(provider, completions, [stamp(4)]), _report_timing.FAIL)
            self.assertEqual(_report_timing._verdict(provider, completions, []), _report_timing.FAIL)
        self.assertEqual(_report_timing._verdict("codex", [(1, stamp(3))], [stamp(2)]), _report_timing.FAIL)
        self.assertEqual(_report_timing._verdict("codex", completions, [stamp(1)]), _report_timing.FAIL)

    def test_delta_verdict_requires_the_final_message_and_causal_order(self):
        stamp = lambda order: _report_timing.Observation("run", order, 0)
        self.assertEqual(_report_timing.delta_verdict([(1, stamp(2))], [(1, stamp(1))]), _report_timing.PASS)
        self.assertEqual(_report_timing.delta_verdict([(1, stamp(2))], [(1, stamp(2))]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing.delta_verdict([(1, stamp(2))], [(1, stamp(3))]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([(2, stamp(2))], [(1, stamp(1))]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([], [(1, stamp(1))]), _report_timing.FAIL)
        self.assertEqual(_report_timing.delta_verdict([(1, stamp(2)), (2, stamp(3))], [(1, stamp(1))]), _report_timing.FAIL)

    def test_unrelated_runs_and_legacy_timestamps_cannot_qualify(self):
        completed = [(1, _report_timing.Observation("one", 3, 100))]
        unrelated = _report_timing.Observation("two", 2, 0)
        self.assertEqual(_report_timing._verdict("claude", completed, [unrelated]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing.delta_verdict(completed, [(1, unrelated)]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing._verdict("claude", [(1, 200)], [100]), _report_timing.INCONCLUSIVE)
        self.assertEqual(_report_timing.delta_verdict([(1, 200)], [(1, 100)]), _report_timing.INCONCLUSIVE)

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
        self.assertEqual([messages.completion(record) for record in (assistant, stop, stop)], [None, 1, None])
        self.assertIsNone(messages.delta(delta))
        unknown = _report_timing.Messages()
        self.assertIsNone(unknown.completion(assistant))
        self.assertIsNone(unknown.completion(stop))
        self.assertIsNone(unknown.delta(delta))
        item = {"type": "item.completed", "item": {"type": "agent_message", "id": "a"}}
        self.assertEqual([messages.completion(item), messages.completion(item)], [2, None])

    def test_claude_completion_requires_the_primary_current_session(self):
        messages = _report_timing.Messages()
        init = {"type": "system", "subtype": "init", "session_id": FIXTURE_SESSION_ID}
        start = {"type": "stream_event", "session_id": FIXTURE_SESSION_ID,
                 "event": {"type": "message_start", "message": {"id": "current"}}}
        stop = start | {"event": {"type": "message_stop"}}
        self.assertIsNone(messages.completion(init))
        self.assertIsNone(messages.completion(start))
        for marker in ({"session_id": "foreign"}, {"isReplay": True}, {"agent_id": "nested"}):
            self.assertIsNone(messages.completion(stop | marker))
        self.assertEqual(messages.completion(stop), 1)
        replay = start | {"event": {"type": "message_start", "message": {"id": "stale"}}, "isReplay": True}
        self.assertIsNone(messages.completion(replay))
        self.assertIsNone(messages.completion(stop | {"isReplay": True}))


class LauncherTest(unittest.TestCase):
    def test_tool_turn_then_final_answer_uses_message_stop_not_block_snapshots(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            log = root / "timing.jsonl"
            child = [sys.executable, "-u", "-c", "import sys; [print(line, end='', flush=True) for line in sys.stdin]"]
            executable = _report_timing.install(root, child, log, clock_quantum_ns=10**30)
            stream = lambda event: {"type": "stream_event", "event": event}
            snapshot = lambda identity, content: {"type": "assistant", "message": {"id": identity, "content": [content]}}
            stop = stream({"type": "message_stop"})
            steps = [
                stream({"type": "message_start", "message": {"id": "tool-message"}}),
                stream({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call", "name": "Read"}}),
                snapshot("tool-message", {"type": "tool_use", "id": "call", "name": "Read", "input": {}}),
                stream({"type": "content_block_stop", "index": 0}),
                stop,
                {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "call", "content": "Synthetic."}]}},
                stream({"type": "message_start", "message": {"id": "final-message"}}),
                stream({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}}),
                snapshot("final-message", {"type": "thinking", "thinking": "Synthetic."}),
                stream({"type": "content_block_stop", "index": 0}),
                stream({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}),
                stream({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Done."}}),
                snapshot("final-message", {"type": "text", "text": "Done."}),
                stream({"type": "content_block_stop", "index": 1}),
                stop, stop,
            ]
            with (subprocess.Popen(executable, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as process,
                  ThreadPoolExecutor(max_workers=1) as reader):
                try:
                    delivered = []
                    for record in steps:
                        line = json.dumps(record) + "\n"
                        process.stdin.write(line)
                        process.stdin.flush()
                        self.assertEqual(reader.submit(process.stdout.readline).result(timeout=15), line)
                        if record.get("event", {}).get("type") == "content_block_delta":
                            self.assertEqual([message for message, _ in _report_timing.read_completions(log)], [1])
                            native = _report_timing.read_deltas(log)
                            self.assertEqual([message for message, _ in native], [2])
                            delivered.append((2, _report_timing.record_delivery(log, 2)))
                            self.assertTrue(_report_timing.precedes(native[-1][1], delivered[-1][1]))
                    process.stdin.close()
                    self.assertEqual(process.wait(timeout=15), 0)
                finally:
                    if process.poll() is None:
                        process.stdin.close()
                        process.kill()
            completions = _report_timing.read_completions(log)
            self.assertEqual([message for message, _ in completions], [1, 2])
            self.assertEqual(_report_timing.delta_verdict(completions, delivered), _report_timing.PASS)
            self.assertEqual(_report_timing.delta_verdict(completions, [(1, delivered[0][1])]), _report_timing.FAIL)
            self.assertEqual(_report_timing.verdict("claude", log, [delivered[0][1]]), _report_timing.FAIL)
            late = _report_timing.record_delivery(log, 2)
            self.assertEqual(_report_timing.delta_verdict(completions, [(2, late)]), _report_timing.FAIL)

    def test_claude_resume_verdict_uses_the_requested_invocations_final_message(self):
        for final_streamed, final_text, expected in (
            (False, "Final answer.", _report_timing.FAIL),
            (True, "Final answer.", _report_timing.PASS),
            (True, "Different answer.", _report_timing.FAIL),
        ):
            with self.subTest(final_streamed=final_streamed, expected=expected):
                self.check_claude_resume_verdict(final_streamed, final_text, expected)

    def check_claude_resume_verdict(self, final_streamed, final_text, expected):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            log = root / "timing.jsonl"
            child = [sys.executable, "-u", "-c", "import sys; sys.stdout.writelines(sys.stdin)"]
            executable = _report_timing.install(root, child, log)
            resumed_id = FIXTURE_SESSION_ID
            foreign_id = "11234567-89ab-cdef-0123-456789abcdef"
            init = {"type": "system", "subtype": "init", "session_id": resumed_id}
            result = {"type": "result", "subtype": "success", "session_id": resumed_id,
                      "is_error": False, "result": "Final answer."}
            stop = {"type": "stream_event", "session_id": resumed_id, "event": {"type": "message_stop"}}

            def start(identity, **scope):
                return (stop | {"event": {"type": "message_start", "message": {"id": identity}}}
                        | scope)

            def snapshot(identity, text, **scope):
                return ({"type": "assistant", "session_id": resumed_id,
                         "message": {"id": identity, "content": [{"type": "text", "text": text}]}}
                        | scope)

            with (subprocess.Popen([*executable, "--resume", resumed_id],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as process,
                  ThreadPoolExecutor(max_workers=1) as reader):
                def send(*records):
                    for record in records:
                        line = json.dumps(record) + "\n"
                        process.stdin.write(line)
                        process.stdin.flush()
                        self.assertEqual(reader.submit(process.stdout.readline).result(timeout=15), line)

                try:
                    send(init | {"session_id": foreign_id}, start("foreign", session_id=foreign_id),
                         stop | {"session_id": foreign_id}, result | {"session_id": foreign_id},
                         start("before-init"), stop, init | {"isReplay": True}, init,
                         start("intermediate"))
                    self.assertEqual(_report_timing.read_completions(log), [])
                    early = _report_timing.record_delivery(log)
                    send(snapshot("intermediate", "Checking."), stop)
                    if final_streamed:
                        send(start("final"))
                    send(snapshot("final", final_text))
                    if final_streamed:
                        send(stop)
                    send(stop)
                    late = _report_timing.record_delivery(log)
                    send(start("replay", isReplay=True), stop | {"isReplay": True},
                         start("nested", agent_id="child"), stop | {"agent_id": "child"},
                         start("foreign-again", session_id=foreign_id), stop | {"session_id": foreign_id},
                         snapshot("foreign", "Foreign.", session_id=foreign_id),
                         snapshot("replay", "Replay.", isReplay=True),
                         result | {"isReplay": True}, result | {"session_id": foreign_id})
                    self.assertEqual(_report_timing.verdict("claude", log, [early]), _report_timing.FAIL)
                    send(stop, result, start("after-result"), stop)
                    process.stdin.close()
                    self.assertEqual(process.wait(timeout=15), 0)
                finally:
                    if process.poll() is None:
                        process.stdin.close()
                        process.kill()
            self.assertEqual([message for message, _ in _report_timing.read_completions(log)],
                             [1, 2] if final_streamed else [1])
            self.assertEqual(_report_timing.verdict("claude", log, [early]), expected)
            self.assertEqual(_report_timing.verdict("claude", log, [late]), _report_timing.FAIL)
            self.assertNotIn(resumed_id, log.read_text("utf-8"))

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


class JournalTest(unittest.TestCase):
    def test_multiple_processes_share_one_order_with_constant_clock_samples(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            log = root / "order.jsonl"
            _report_timing.install(root, [sys.executable], log, clock_quantum_ns=10**30)
            script = (f"import sys; sys.path.insert(0, {str(Path(_report_timing.__file__).parent)!r}); "
                      "from pathlib import Path; import _report_timing; from _process_fixture import eventually; "
                      "Path(sys.argv[2]).touch(); assert eventually(Path(sys.argv[3]).exists, 10); "
                      "[_report_timing.record_delivery(Path(sys.argv[1])) for _ in range(32)]")
            ready = [root / f"ready-{index}" for index in range(2)]
            start = root / "start"
            with ThreadPoolExecutor(max_workers=2) as pool:
                children = [pool.submit(subprocess.run, [sys.executable, "-c", script, str(log), str(path), str(start)],
                                        capture_output=True, check=True, timeout=15) for path in ready]
                self.assertTrue(eventually(lambda: all(path.exists() for path in ready), 10))
                start.touch()
                for _ in range(32):
                    _report_timing.record_delivery(log)
                for child in children:
                    self.assertEqual(child.result().stdout, b"")
            entries = [json.loads(line) for line in log.read_text("utf-8").splitlines()]
            self.assertEqual([entry["order"] for entry in entries], list(range(1, 97)))
            self.assertEqual(len({entry["run"] for entry in entries}), 1)
            self.assertEqual({entry["t"] for entry in entries}, {0})


class BarrierCalibrationTest(unittest.IsolatedAsyncioTestCase):
    @needs_debug_core
    async def test_barrier_released_after_public_delivery_qualifies(self):
        for provider in ("claude", "codex"):
            for quantum in (1, 15_600_000, 10**30):
                with self.subTest(provider=provider, quantum=quantum):
                    completions, reports, verdict = await self.observe(provider, final_only=False, quantum=quantum)
                    if provider == "codex":
                        self.assertTrue(_report_timing.precedes(completions[0][1], reports[0]))
                    self.assertEqual(verdict, _report_timing.PASS)

    @needs_debug_core
    async def test_report_from_the_final_codex_item_fails(self):
        for quantum in (1, 15_600_000, 10**30):
            with self.subTest(quantum=quantum):
                _, reports, verdict = await self.observe("codex", final_only=True, quantum=quantum)
                self.assertEqual(len(reports), 1)
                self.assertEqual(verdict, _report_timing.FAIL)

    async def observe(self, provider: str, *, final_only: bool, quantum: int):
        """Run the fixture route through the observer; return its log and report times."""
        with workspace_directory() as directory:
            root = Path(directory).resolve()
            workspace = root / "workspace"
            workspace.mkdir()
            run = report_scenario(provider, MARKER)
            steps = run["steps"]
            if provider == "claude":
                # A completed thinking block must not end the report's message.
                for index in (2, 3, 5):
                    steps[index]["emit"]["event"]["index"] = 1
                steps[2:2] = [
                    {"emit": {"type": "stream_event", "event": {"type": "content_block_start", "index": 0,
                                                                     "content_block": {"type": "thinking"}}}},
                    {"emit": {"type": "assistant", "message": {"id": "primary", "content": [{"type": "thinking", "thinking": "Synthetic."}]}}},
                    {"emit": {"type": "stream_event", "event": {"type": "content_block_stop", "index": 0}}},
                ]
                for step in steps[2:5]:
                    step["emit"]["session_id"] = FIXTURE_SESSION_ID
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
            executable = _report_timing.install(root, argv, log, clock_quantum_ns=quantum)
            hooks = {CORE_PATH_VARIABLE: str(real_core()), HOOK_PREFIX + "FIXTURE_CLI": executable[0],
                     CONFINE_HOOK: str(root)}
            request = RunRequest(provider, workspace, Prompt.text("Report the synthetic milestone."),
                                 deadline_seconds=20, reports=SPEC)
            reports = []
            with patch.dict(os.environ, hooks), patch.object(_client, "preflight", fixture_preflight):
                async with Client(executables={provider: tuple(executable)}).start(request) as session:
                    async for event in session.events():
                        if event.kind == "report":
                            reports.append(_report_timing.record_delivery(log))
                            (root / RELEASE).touch()
                    result = await session.wait()
            self.assertEqual((result.status, result.text), ("succeeded", "Done."), result.error)
            self.assertNotIn(str(fake_cli()), log.read_text("utf-8"))
            completions = _report_timing.read_completions(log)
            diagnostics = _report_timing.read_log(log)
            self.assertEqual(diagnostics, [(message, stamp.timestamp_ns) for message, stamp in completions])
            self.assertEqual(_report_timing.verdict(provider, log, [stamp.timestamp_ns for stamp in reports]),
                             _report_timing.INCONCLUSIVE)
            if quantum == 10**30:
                self.assertEqual({stamp.timestamp_ns for _, stamp in completions} |
                                 {stamp.timestamp_ns for stamp in reports}, {0})
            return completions, reports, _report_timing.verdict(provider, log, reports)
