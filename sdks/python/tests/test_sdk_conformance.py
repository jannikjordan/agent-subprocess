"""Run the `transport` cases of protocol/conformance/sdk through `_core`.

Each case starts fake-core (core/crates/fake-cli) as the core and drives one
`CoreTransport`. The runner asserts every obligation the case declares, as
docs/protocol.md "SDK cases" defines them, from the transport's private trace
and fake-core's observations, and fails on an obligation it does not know.
`public` cases need the public queue and run through `Client` instead.
"""

import asyncio
import json
import os
import time
import unittest
import uuid
from pathlib import Path

from _binaries import fake_core
from _repository import SDK_CASES
from _scenarios import install_fake, install_sidecar, launches, read_observations
from _schema import is_valid
from agent_subprocess import Prompt, RunRequest, _core
from agent_subprocess._wire import CANCEL_FRAME
from test_conformance import PROVIDERS, _CaseMixin, provider_view, result_view

SCOPE = "transport"
RUN_DEADLINE = 10
INVENTORY_DEADLINE = 15
# How late a result may arrive after its watchdog period, for scheduling.
SLACK = 2.0
# The bound for a case whose core the SDK must kill; the scenario's barrier
# waits longer, so a core that outlives the bound fails the case.
REAP_BOUND = 10.0
# How long the core may take to exit once the runner released it.
CLOSE_BOUND = 20.0
CORE_OBSERVATIONS = "core.observations.jsonl"
KNOWN = {
    "control": {
        "cancel", "touch_after_result", "watchdog_seconds", "touch_on_sdk_write",
        "hold_frame_until_exit",
    },
    "expect": {
        "result", "providers", "core", "sdk_first_write", "provider_launched", "settle",
        "sdk_frame", "transport_events",
    },
    "core": {"stdin", "stdin_closed", "flood", "reaped_by_sdk"},
    "settle": {
        "armed_by", "at", "core_alive", "stdout_closed", "once", "within_watchdog", "late_reply",
    },
}  # fmt: skip
RAN: set[str] = set()
HELLO = {"emit": {"type": "hello", "protocol": 1, "core_version": "0.4.0"}}
READY = {"run_id": "{run_id}", "provider": "codex", "status": "succeeded", "text": "Ready.", "error": None}


def load_cases(scope: str) -> list[tuple[str, dict]]:
    """(test name, case) pairs of one scope, in a stable order."""
    cases = []
    for path in sorted(SDK_CASES.rglob("*.json")):
        case = json.loads(path.read_text("utf-8"))
        if case["scope"] == scope:
            relative = path.relative_to(SDK_CASES).with_suffix("")
            cases.append(("test_" + "_".join(relative.parts), case))
    return cases


def unknown_obligations(case: dict) -> list[str]:
    """What the case asks for that this runner cannot check."""
    expect = case["expect"]
    found = [f"control.{key}" for key in case.get("control", {}) if key not in KNOWN["control"]]
    found += [f"expect.{key}" for key in expect if key not in KNOWN["expect"]]
    for group in ("core", "settle"):
        found += [f"{group}.{key}" for key in expect.get(group, {}) if key not in KNOWN[group]]
    return found


def with_run_id(value, run_id: str):
    """The scenario with every `{run_id}` replaced, so the core can echo the SDK's ID."""
    if isinstance(value, str):
        return value.replace("{run_id}", run_id)
    if isinstance(value, list):
        return [with_run_id(item, run_id) for item in value]
    if isinstance(value, dict):
        return {key: with_run_id(item, run_id) for key, item in value.items()}
    return value


def is_finished(line: bytearray) -> bool:
    try:
        return json.loads(line).get("type") == "finished"
    except (ValueError, AttributeError):
        return False


async def remove_when_free(binary: Path) -> None:
    """Remove the core's copy once no process runs it.

    Windows refuses to delete a running image, and a released `spawn` holder
    (a copy of fake-core) may still be exiting when the case ends.
    """
    give_up = time.monotonic() + CLOSE_BOUND
    while True:
        try:
            binary.unlink(missing_ok=True)
            return
        except PermissionError:
            if time.monotonic() > give_up:
                raise
            await asyncio.sleep(0.05)


class RunnerTrace(_core.Trace):
    """The transport's private trace, timed, plus the runner's own controls."""

    def __init__(self, root: Path, control: dict):
        self.records: list[tuple[str, float, dict]] = []
        self._root = root
        self._first_write = control.get("touch_on_sdk_write", {}).get("first")
        self._hold = control.get("hold_frame_until_exit", False)
        self._exited = asyncio.Event()

    def record(self, event: str, **detail: object) -> None:
        self.records.append((event, time.monotonic(), detail))
        if event == "write" and self._first_write and len(self.all("write")) == 1:
            (self._root / self._first_write).touch()
        if event == "exit":
            self._exited.set()

    async def frame(self, line: bytearray) -> None:
        # Holds the terminal frame at the validation boundary until the SDK
        # has seen the exit, so the frame is buffered before the exit is known.
        if self._hold and is_finished(line):
            await self._exited.wait()
            self.record("released")

    def all(self, event: str) -> list[tuple[int, float, dict]]:
        return [(index, at, detail) for index, (name, at, detail) in enumerate(self.records) if name == event]

    def first(self, event: str) -> tuple[int, float, dict] | None:
        found = self.all(event)
        return found[0] if found else None

    def writes(self) -> list[bytes]:
        return [detail["data"] for _, _, detail in self.all("write")]


class TransportConformanceTest(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """Every transport case through `_core.CoreTransport` and fake-core."""

    @classmethod
    def setUpClass(cls):
        cls.fake_core = fake_core()

    async def check(self, name: str, case: dict) -> None:
        RAN.add(name)
        self.assertEqual(unknown_obligations(case), [], "the runner does not know these")
        control = case.get("control", {})
        expect = case["expect"]
        run_id = uuid.uuid4().hex
        executables = {
            provider: install_fake(self.root, provider, scenario)
            for provider, scenario in case.get("fake", {}).items()
        }
        trace = RunnerTrace(self.root, control)
        watchdog = control.get("watchdog_seconds", _core.WATCHDOG_SECONDS)
        operation = self.operation(case, run_id, executables)
        transport = _core.CoreTransport(
            self.install_core(case["core"], run_id),
            operation,
            (delivered := []).append,
            watchdog_seconds=watchdog,
            trace=trace,
        )
        self.addAsyncCleanup(self.stop, transport)
        canceller = asyncio.create_task(self.cancel_when(transport, control.get("cancel")))
        reaped = expect.get("core", {}).get("reaped_by_sdk")
        bound = REAP_BOUND if reaped else operation.budget + watchdog + SLACK
        finished = await asyncio.wait_for(transport.result(), bound)
        if release := control.get("touch_after_result"):
            (self.root / release).touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        canceller.cancel()
        observed = []
        if "scenario" in case["core"]:
            observed = read_observations(self.root / CORE_OBSERVATIONS)
        self.assertEqual(len(trace.all("settle")), 1, "the operation settled exactly once")
        self.assert_outcome(case, finished.result)
        self.assert_core(expect.get("core", {}), trace, observed)
        self.assert_first_write(expect.get("sdk_first_write"), trace)
        if expect.get("provider_launched") is False:
            for provider in case["fake"]:
                self.assertEqual(launches(self.root, provider), [], provider)
        self.assert_settle(expect.get("settle", {}), trace, observed, watchdog)
        if control.get("hold_frame_until_exit"):
            order = [trace.first(event) for event in ("exit", "released", "settle")]
            self.assertTrue(all(order), "the held frame was never released")
            self.assertEqual(sorted(order), order, "exit seen, then the frame validated")
        if "sdk_frame" in expect:
            self.assert_frame(expect["sdk_frame"], trace)
        if "transport_events" in expect:
            kinds = [detail["kind"] for _, _, detail in trace.all("deliver")]
            self.assertEqual(kinds, expect["transport_events"])
            self.assertEqual(len(delivered), len(kinds))

    def install_core(self, spec: dict, run_id: str) -> Path:
        if spec.get("missing"):
            return self.root / "missing-core"
        if spec.get("not_executable"):
            path = self.root / "core-not-executable"
            path.write_bytes(b"not a program\n")
            path.chmod(0o644)
            return path
        binary = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        install_sidecar(self.fake_core, binary, with_run_id(spec["scenario"], run_id), CORE_OBSERVATIONS)
        self.addAsyncCleanup(remove_when_free, binary)
        return binary

    def operation(self, case: dict, run_id: str, executables: dict) -> _core.Operation:
        """The case's operation; a provider without a scenario gets a missing path."""
        overrides = {
            provider: executables.get(provider, str(self.root / f"missing-{provider}"))
            for provider in PROVIDERS
        }
        request = case["request"]
        if case["operation"] == "list_providers":
            return _core.InventoryOperation(
                request.get("include_usage", False),
                request.get("deadline_seconds", INVENTORY_DEADLINE),
                overrides,
            )
        prompt = request["prompt"]
        text = prompt["text"] if "text" in prompt else prompt["repeat"]["text"] * prompt["repeat"]["count"]
        provider = request["provider"]
        run = RunRequest(
            provider,
            self.root,
            Prompt.text(text),
            deadline_seconds=request.get("deadline_seconds", RUN_DEADLINE),
        )
        return _core.RunOperation(run_id, run, overrides[provider])

    async def cancel_when(self, transport: _core.CoreTransport, cancel: dict | None) -> None:
        if cancel is None:
            return
        if "after_file" in cancel:
            while not (self.root / cancel["after_file"]).exists():
                await asyncio.sleep(0.01)
        transport.cancel()

    async def stop(self, transport: _core.CoreTransport) -> None:
        """After a failed case, end a core the runner left running."""
        if not transport._task.done():
            transport._kill()
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    def assert_outcome(self, case: dict, result) -> None:
        expect = case["expect"]
        if case["operation"] == "list_providers":
            views = [provider_view(info, None, self.root) for info in result]
            self.assertEqual([view["provider"] for view in views], list(PROVIDERS))
            for view, expected in zip(views, expect["providers"]):
                for key, value in expected.items():
                    if key == "error":
                        self.assert_error(view["error"], value, view["provider"])
                    else:
                        self.assertEqual(view[key], value, f"{view['provider']} {key}")
            return
        view, expected = result_view(result), expect["result"]
        self.assertEqual(view["status"], expected["status"], view["error"])
        if "error" in expected:
            self.assert_error(view["error"], expected["error"], view["status"])
        if "text" in expected:
            self.assertEqual(view["text"], expected["text"])
        if repeat := expected.get("text_repeat"):
            self.assertEqual(view["text"], repeat["text"] * repeat["count"])

    def assert_core(self, expect: dict, trace: RunnerTrace, observed: list[dict]) -> None:
        events = [entry["event"] for entry in observed]
        reads = b"".join(bytes.fromhex(entry["hex"]) for entry in observed if entry["event"] == "read")
        writes = trace.writes()
        if expect.get("stdin") == "untouched":
            self.assertEqual((writes, reads), ([], b""), "the SDK wrote to the core")
        if expect.get("stdin") == "request_prefix":
            self.assertIn("eof", events, "the core read to EOF")
            self.assertTrue(0 < len(reads) < len(writes[0]), "a nonempty strict prefix")
            self.assertTrue(writes[0].startswith(reads), "the core read the request's prefix")
            self.assertNotIn(CANCEL_FRAME, writes)
            self.assertNotIn(CANCEL_FRAME, reads)
        if "stdin_closed" in expect:
            self.assertEqual("eof" in events, expect["stdin_closed"])
        if "flood" in expect:
            self.assertIn("flood_done", events)
        if "reaped_by_sdk" in expect:
            kill, exit, settle = (trace.first(event) for event in ("kill", "exit", "settle"))
            killed = kill is not None and exit is not None and kill < exit < settle
            # The fake records its own end; a reaped core never does.
            self.assertEqual(killed and "exit" not in events, expect["reaped_by_sdk"])

    def assert_first_write(self, expected: str | None, trace: RunnerTrace) -> None:
        if expected is None:
            return
        write, hello = trace.first("write"), trace.first("hello")
        if expected == "none":
            self.assertIsNone(write, "the SDK attempted a write")
        else:
            self.assertIsNotNone(hello)
            self.assertIsNotNone(write)
            self.assertGreater(write[0], hello[0], "the SDK wrote before the complete hello")

    def assert_settle(self, expect: dict, trace: RunnerTrace, observed: list[dict], watchdog: float) -> None:
        if not expect:
            return
        index, settled_at, settle = trace.first("settle")
        armed = trace.first("armed")
        armed = armed if armed is not None and armed[0] < index else None
        if "armed_by" in expect:
            self.assertIsNotNone(armed, "the watchdog was never armed")
            self.assertEqual(armed[2]["by"], expect["armed_by"])
        if "at" in expect:
            self.assertEqual(settle["at"], expect["at"])
            if expect["at"] == "expiry":
                self.assertGreaterEqual(settled_at - armed[1], watchdog - 0.05, "expired early")
        if "core_alive" in expect:
            self.assertEqual(settle["alive"], expect["core_alive"])
        if "stdout_closed" in expect:
            closed = trace.first("stdout_closed")
            self.assertEqual(closed is not None and closed[0] < index, expect["stdout_closed"])
        if expect.get("within_watchdog"):
            self.assertIsNotNone(armed, "the watchdog was never armed")
            self.assertLessEqual(settled_at - armed[1], watchdog + SLACK)
        if expect.get("late_reply") == "refused":
            if os.name == "nt":
                kill = trace.first("kill")
                self.assertTrue(kill is not None and kill[0] < index, "the core was not killed")
            else:
                failed = [entry for entry in observed if entry["event"] == "write_failed"]
                self.assertEqual(
                    [(entry["step"], entry["error_kind"]) for entry in failed],
                    [("emit", "BrokenPipe")],
                )

    def assert_frame(self, expect: dict, trace: RunnerTrace) -> None:
        request = trace.writes()[0]
        self.assertTrue(request.endswith(b"\n") and request.count(b"\n") == 1, "one whole frame")
        frame = json.loads(request)
        self.assertTrue(is_valid(frame), "the frame matches the message schema")
        self.assertEqual(frame["type"], expect["type"])
        self.assertEqual({key: frame.get(key) for key in expect["fields"]}, expect["fields"])


class CoreProcessTest(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """How the transport starts the core and treats its stderr."""

    @classmethod
    def setUpClass(cls):
        cls.fake_core = fake_core()

    async def run_scenario(self, steps: list[dict], trace: _core.Trace | None = None):
        run_id = uuid.uuid4().hex
        binary = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        scenario = {"stdin": "on_demand", "steps": with_run_id(steps, run_id)}
        install_sidecar(self.fake_core, binary, scenario, CORE_OBSERVATIONS)
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=10)
        operation = _core.RunOperation(run_id, request, str(self.root / "missing-codex"))
        return _core.CoreTransport(binary, operation, lambda frame: None, trace=trace)

    @unittest.skipIf(os.name == "nt", "a process group is a POSIX notion")
    async def test_the_core_leads_its_own_process_group(self):
        trace = RunnerTrace(self.root, {})
        transport = await self.run_scenario(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"touch": "ready"}, {"wait_for_file": "release"}],
            trace,
        )
        while not (self.root / "ready").exists():
            await asyncio.sleep(0.01)
        pid = trace.first("spawn")[2]["pid"]
        self.assertEqual(os.getpgid(pid), pid)
        self.assertNotEqual(os.getpgid(pid), os.getpgid(0))
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_stderr_flood_neither_blocks_nor_reaches_the_result(self):
        transport = await self.run_scenario(
            [
                HELLO,
                {"read_stdin": {"bytes": 1}},
                {"stderr": "secret " * 9362, "repeat": 256},
                {"emit": {"type": "finished", "result": READY}},
            ]
        )
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual((finished.result.status, finished.result.text), ("succeeded", "Ready."))
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)



class CaseCoverageTest(unittest.TestCase):
    def test_every_transport_case_has_a_test(self):
        names = {name for name, _ in load_cases(SCOPE)}
        self.assertTrue(names)
        self.assertEqual({name for name in vars(TransportConformanceTest) if name.startswith("test_")}, names)


def tearDownModule():
    """A run that started the transport cases must have run all of them."""
    expected = {name for name, _ in load_cases(SCOPE)}
    if RAN and RAN != expected:
        raise AssertionError(f"transport cases that did not run: {sorted(expected - RAN)}")


def _case_test(name: str, case: dict):
    async def test(self):
        await self.check(name, case)

    test.__doc__ = case["description"]
    return test


for _name, _case in load_cases(SCOPE):
    setattr(TransportConformanceTest, _name, _case_test(_name, _case))
del _name, _case
