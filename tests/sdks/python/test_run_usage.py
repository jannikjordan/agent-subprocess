"""Public run usage and SDK-local metadata against fake peers."""

import asyncio
from collections.abc import Mapping
from dataclasses import asdict, replace
import json
import logging
import os
from pathlib import Path
import pickle
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _repository import CURRENT, OLDER_CORE
from _binaries import fake_core
from _refused import refused_run
from _scenarios import checked_steps, ScopedCoreTestMixin, install_sidecar, read_observations
from agent_subprocess import Client, CommandResult, Prompt, RunEvent, RunRequest, RunResult, RunUsage
from agent_subprocess import _client, _core, _protocol_tables
from agent_subprocess._wire import InboundFrames, WireError
from test_operation_discovery import entry, statuses


RUN = "usage-case"
HELLO = dict(type="hello", protocol=1, core_version="0.11.0", features=CURRENT)


def usage(sequence, **counts):
    return dict(type="event", run_id=RUN, provider="codex", sequence=sequence,
                kind="usage", usage_summary=counts)


def finished(**fields):
    return dict(type="finished", result=dict(run_id=RUN, provider="codex",
                status="succeeded", text="Ready.", error=None, **fields))


def request_read(root):
    reads = read_observations(root / "observed.jsonl")
    return b"".join(bytes.fromhex(item["hex"]) for item in reads if item["event"] == "read")


class UsageWireTest(unittest.TestCase):
    def decode(self, frame, negotiated=True):
        inbound = InboundFrames(RUN, "codex")
        inbound.accept(json.dumps(HELLO).encode())
        if negotiated:
            inbound.select_run_usage()
        return inbound.accept(json.dumps(frame).encode())

    def test_usage_requires_solicitation_and_its_own_payload(self):
        for frame in (usage(1, turns=1), finished(usage_summary={"turns": 1})):
            with self.assertRaises(WireError):
                self.decode(frame, negotiated=False)
        for value in (None, [], {"x": 1}, {"turns": True}, {"turns": -1},
                      {"turns": 2**64}, {"turns": 1.5}):
            for frame in ({**usage(1), "usage_summary": value}, finished(usage_summary=value)):
                with self.subTest(value=value), self.assertRaises(WireError):
                    self.decode(frame)
        for field in ("text", "activity", "report"):
            with self.assertRaises(WireError):
                self.decode({**usage(1), field: None})
        with self.assertRaises(WireError):
            self.decode(finished(usage_summary={"turns": None}))
        missing = usage(1)
        del missing["usage_summary"]
        with self.assertRaises(WireError):
            self.decode(missing)
        with self.assertRaises(WireError):
            self.decode({**usage(1), "kind": "started"})
        self.assertEqual(self.decode(usage(1, input_tokens=0, output_tokens=2**64 - 1)).usage_summary,
                         RunUsage(input_tokens=0, output_tokens=2**64 - 1))

    def test_discovery_qualifies_only_default_route_and_cadence(self):
        profile, retention = "prompt_only", "ephemeral"
        terminal = ("run_usage", profile, retention)
        live = ("live_usage", profile, retention)
        for hello, evidence, expected in (
            ((), [terminal, live], (False, False)),
            (("run_usage",), [], (False, False)),
            (("run_usage",), [terminal], (True, False)),
            (("run_usage",), [terminal, live], (True, True)),
        ):
            candidate = entry("claude", bits=("feature_checks", "output_schema", "answer_deltas", *hello))
            facts = dict(candidate._feature_checks)
            facts["run"] = tuple((key, tuple(evidence) if key == "evidence" else value)
                                 for key, value in facts["run"])
            object.__setattr__(candidate, "_feature_checks", tuple(facts.items()))
            checks = statuses(candidate)
            self.assertEqual(tuple(checks[name].available for name in ("run_usage", "live_usage")), expected)
            for option in ("output_schema", "answer_deltas", "auto_deny"):
                checks = statuses(candidate, selected=(option,))
                self.assertFalse(checks["run_usage"].available)
                self.assertFalse(checks["live_usage"].available)
            self.assertFalse(statuses(candidate, native_tools=("web_search",))["run_usage"].available)
            self.assertEqual(tuple(item.name for item in candidate.feature_status()), ("output_schema", "reports", "answer_deltas"))

    def test_discovery_names_missing_worker_receipts_when_packaged_rows_exist(self):
        candidate = entry("claude", bits=("feature_checks", "run_usage"), evidence=False)
        route = ("claude", "darwin", "prompt_only", "ephemeral")
        receipts = {("run_usage", *route), ("live_usage", *route)}
        with patch("agent_subprocess._run_rules.host_os", return_value="darwin"), patch.object(
            _protocol_tables, "RUN_EVIDENCE", _protocol_tables.RUN_EVIDENCE | receipts,
        ):
            checks = statuses(candidate, selected=("run_usage",))
        terminal = checks["run_usage"]
        self.assertFalse(terminal.available)
        self.assertEqual(terminal.code, "unsupported_setting")
        self.assertEqual(terminal.message, "Use a worker with verified run_usage for Claude prompt_only and ephemeral.")
        live = checks["live_usage"]
        self.assertFalse(live.available)
        self.assertEqual(live.code, "unsupported_setting")
        self.assertEqual(live.message, "Use a worker with verified run_usage and live_usage for Claude prompt_only and ephemeral.")

    def test_saved_inventory_reports_unavailable_usage_on_unsupported_host(self):
        candidate = entry("claude", bits=("feature_checks", "run_usage"), evidence=False)
        saved = pickle.loads(pickle.dumps(candidate))
        with patch("agent_subprocess._run_rules.sys.platform", "freebsd14"):
            result = statuses(saved)["run_usage"]
        self.assertFalse(result.available)
        self.assertEqual(result.code, "unsupported_setting")
        self.assertEqual(result.message, "Use a worker with verified run_usage for Claude prompt_only and ephemeral.")

    def test_older_pickle_state_uses_trailing_defaults(self):
        receipt = CommandResult(session_ref=RUN, provider="codex", sequence=1, turn_id=None,
                                command_id="reply", outcome="accepted", error=None)
        request = RunRequest("codex", ".", Prompt.text("Synthetic."))
        for item, new_count in ((request, 1), (RunEvent(RUN, "codex", 1, "started"), 2),
                                (RunResult(RUN, "codex", "failed"), 2), (receipt, 1)):
            restored = object.__new__(type(item))
            restored.__setstate__(item.__getstate__()[:-new_count])
            self.assertEqual(restored, item)


class RunMetadataTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def simulate(self, root, frames, advertised=True):
        binary = root / ("test-core.exe" if os.name == "nt" else "test-core")
        if advertised:
            steps = [{"emit": HELLO}, *checked_steps(RUN), {"read_stdin": {"lines": 1}},
                     *({"emit": frame} for frame in frames)]
        else:
            older = tuple(name for name in CURRENT if name != "run_usage")
            steps = [{"emit": {**HELLO, "features": older}}, {"read_stdin": {}}]
        install_sidecar(fake_core(), binary, {"stdin": "on_demand", "steps": steps}, "observed.jsonl")
        self.enterContext(patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}))
        self.enterContext(patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN)))
        return Client()

    async def test_old_core_receives_no_usage_flag_and_tags_stay_local(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            client = await self.simulate(root, [finished()], advertised=False)
            tags = {"opaque": "tag-secret"}
            logs = []
            handler = logging.Handler(logging.DEBUG)
            handler.emit = lambda record: logs.append(record.getMessage())
            logging.getLogger("agent_subprocess").addHandler(handler)
            self.addCleanup(logging.getLogger("agent_subprocess").removeHandler, handler)
            async with client.start(RunRequest("codex", root, Prompt.text("Synthetic."), tags=tags)) as run:
                tags["opaque"] = "changed"
                events = [event async for event in run.events()]
                result = await run.wait()
            self.assertEqual((result.error.code, result.error.message), ("core_error", OLDER_CORE))
            self.assertIsNone(result.usage_summary)
            self.assertEqual(dict(result.tags), {"opaque": "tag-secret"})
            self.assertIs(events[-1].tags, result.tags)
            self.assertIs(events[-1].result, result)
            with self.assertRaises(TypeError):
                result.tags["opaque"] = "changed"
            with self.assertRaises(AttributeError):
                result.tags.__init__((("opaque", "reinitialized"),))
            self.assertEqual(events[-1].tags["opaque"], "tag-secret")
            copied = asdict(result)
            self.assertEqual(copied["tags"], {"opaque": "tag-secret"})
            copied["tags"]["opaque"] = "detached"
            self.assertEqual(result.tags["opaque"], "tag-secret")
            self.assertEqual(pickle.loads(pickle.dumps(events[-1])), events[-1])
            for value in (events, logs, read_observations(root / "observed.jsonl")):
                self.assertNotIn("tag-secret", repr(value))
            self.assertEqual(request_read(root), b"", "an older core was sent something")

    async def test_overflow_preserves_latest_usage_for_synthetic_settlement(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            activity = [dict(type="event", run_id=RUN, provider="codex", sequence=i,
                             kind="activity", activity="working") for i in range(2, 133)]
            client = await self.simulate(root, [usage(1, turns=1), *activity,
                                                usage(133, input_tokens=2), usage(134, output_tokens=0)])
            async with client.start(RunRequest("codex", root, Prompt.text("Synthetic."), tags={"job": "1"})) as run:
                result = await run.wait()
                events = [event async for event in run.events()]
            self.assertEqual(result.error.code, "core_error")
            self.assertEqual(result.usage_summary, RunUsage(output_tokens=0))
            self.assertEqual([event.usage_summary for event in events if event.kind == "usage"],
                             [RunUsage(turns=1), RunUsage(input_tokens=2), RunUsage(output_tokens=0)])
            self.assertEqual([event.sequence for event in events], list(range(1, len(events) + 1)))
            self.assertEqual(events[-2].activity, "stream_truncated")
            self.assertTrue(all(event.tags is result.tags for event in events))
            self.assertIs(json.loads(request_read(root).splitlines()[-1])["run_usage"], True)

    async def test_usage_burst_coalesces_before_a_waiting_reader_resumes(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            frames = [
                *(usage(i, input_tokens=i) for i in range(1, 129)),
                dict(type="event", run_id=RUN, provider="codex", sequence=129,
                     kind="activity", activity="working"),
                usage(130, input_tokens=129),
                finished(usage_summary={"input_tokens": 130}),
            ]
            client = await self.simulate(root, frames)
            waiting = asyncio.Event()
            read_chunk = _core.CoreTransport._chunk

            async def buffered_chunk(transport):
                if transport.answer is None:  # the hello and the check's answer
                    return await read_chunk(transport)
                await waiting.wait()
                data = bytearray()
                while chunk := await read_chunk(transport):
                    data.extend(chunk)
                return bytes(data)

            with patch.object(_core.CoreTransport, "_chunk", buffered_chunk):
                async with client.start(RunRequest("codex", root, Prompt.text("Synthetic."))) as run:
                    wait_for_event = run._available.wait

                    async def observed_wait():
                        waiting.set()
                        await wait_for_event()

                    with patch.object(run._available, "wait", observed_wait):
                        events = [event async for event in run.events()]
                    result = await run.wait()

            self.assertEqual(result.status, "succeeded", result.error)
            self.assertEqual(result.usage_summary, RunUsage(input_tokens=130))
            self.assertEqual([event.usage_summary.input_tokens for event in events if event.kind == "usage"],
                             [*range(1, 128), 129])
            self.assertEqual([event.kind for event in events[-3:]], ["activity", "usage", "finished"])
            self.assertEqual([event.sequence for event in events], list(range(1, len(events) + 1)))
            self.assertIs(events[-1].result, result)

    async def test_core_result_remains_authoritative_and_null_sample_clears(self):
        for frames, expected in (
            ([usage(1, turns=1), finished()], None),
            ([usage(1, turns=1), finished(usage_summary={"output_tokens": 2})], RunUsage(output_tokens=2)),
            ([usage(1, turns=1), usage(2, turns=None)], None),
        ):
            with self.subTest(frames=frames):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    client = await self.simulate(root, frames)
                    async with client.start(RunRequest("codex", root, Prompt.text("Synthetic."))) as run:
                        events = [event async for event in run.events()]
                        result = await run.wait()
                    self.assertEqual(result.usage_summary, expected)
                    self.assertIs(events[-1].result, result)

    async def test_invalid_tags_never_spawn_and_iteration_is_bounded(self):
        class LargeTags(Mapping):
            visits = 0

            def __len__(self):
                raise AssertionError("Tag validation does not ask for a length.")

            def __getitem__(self, key):
                return ""

            def __iter__(self):
                for i in range(100):
                    self.visits += 1
                    yield str(i)

        oversized = LargeTags()
        request = RunRequest("codex", ".", Prompt.text("Synthetic."))
        invalid = (oversized, [("x", "y")], {"": ""}, {4: ""}, {"x": object()},
                   {"x": "\ud800"}, {"é" * 33: ""}, {"x": "é" * 129},
                   {str(i): "a" * 256 for i in range(8)})
        for tags in invalid:
            with refused_run(self) as executables:
                async with Client(executables=executables).start(replace(request, tags=tags)) as run:
                    events = [event async for event in run.events()]
                    result = await run.wait()
                    await run._transport.closed()
            self.assertEqual(result.error.code, "invalid_request", result)
            self.assertEqual(events, [RunEvent(run.run_id, "codex", 1, "finished", result=result)])
        self.assertEqual(oversized.visits, 17)

    async def test_concurrent_tag_snapshots_remain_distinct_on_pre_hello_failure(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            tags = {"é" * 32: "é" * 128}
            request = RunRequest("codex", root, Prompt.text("Synthetic."), tags=tags)
            with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(root / "missing")}):
                async with Client().start(request) as first:
                    tags["other"] = "second"
                    async with Client().start(request) as second:
                        a, b = await asyncio.gather(first.wait(), second.wait())
            self.assertEqual(dict(a.tags), {"é" * 32: "é" * 128})
            self.assertEqual(dict(b.tags), tags)
            self.assertEqual(a.error.code, "core_error")
            self.assertNotEqual(a.run_id, b.run_id)
