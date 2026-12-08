"""Run the `transport` cases of protocol/conformance/sdk through `_core`.

Each case starts fake-core (core/crates/fake-cli) as the core and drives one
`CoreTransport`. The runner asserts every obligation the case declares, as
docs/protocol.md "SDK cases" defines them, from the transport's private trace,
the stdin pipe's own `write` and `abort` calls, the sink's values and
fake-core's observations, and fails on an obligation it does not know.
`public` cases need the public queue and run through `Client` instead.
"""

import asyncio
import json
import os
import signal
import time
import unittest
import uuid
from asyncio import base_subprocess
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core
from _repository import SDK_CASES
from _scenarios import install_fake, install_sidecar, launches, read_observations
from agent_subprocess import Prompt, RunEvent, RunRequest, _core
from agent_subprocess._wire import CANCEL_FRAME, Finished
from test_conformance import PROVIDERS, _CaseMixin, provider_view, result_view

SCOPE = "transport"
RUN_DEADLINE = 10
INVENTORY_DEADLINE = 15
# How late a result may arrive after its watchdog period, for scheduling.
SLACK = 2.0
# How far apart a watchdog arm and the record of its trigger may be.
EPSILON = 0.05
# The bound for a case whose core the SDK must kill; the scenario's barrier
# waits longer, so a core that outlives the bound fails the case.
REAP_BOUND = 10.0
# How long a core or holder may take to exit once the runner released it.
CLOSE_BOUND = 20.0
# What a killed core reports: SIGKILL on POSIX, TerminateProcess(1) on Windows.
KILLED = 1 if os.name == "nt" else -signal.SIGKILL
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
# The trace record each watchdog trigger is checked against.
TRIGGER = {"deadline": "interrupt", "cancel": "cancel_write", "stdin_close": "stdin_closed", "core_exit": "exit"}
RAN: set[str] = set()
HELLO = {"emit": {"type": "hello", "protocol": 1, "core_version": "0.4.0"}}
STARTED = {"type": "event", "run_id": "{run_id}", "provider": "codex", "sequence": 1, "kind": "started"}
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


def kind_of(value: RunEvent | Finished) -> str:
    return "finished" if isinstance(value, Finished) else value.kind


def strict_json(data: bytes) -> dict:
    """Parse UTF-8 JSON that has no NaN or infinity."""

    def refuse(constant: str):
        raise ValueError(f"{constant} is not JSON")

    return json.loads(data.decode("utf-8"), parse_constant=refuse)


def process_alive(pid: int) -> bool:
    """Whether `pid` still runs; a process this test does not own on POSIX."""
    if os.name != "nt":
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        return True
    import ctypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.restype = ctypes.c_void_p
    synchronize = 0x00100000
    handle = kernel32.OpenProcess(synchronize, False, pid)
    if not handle:  # no such process any more
        return False
    try:
        return kernel32.WaitForSingleObject(ctypes.c_void_p(handle), 0) != 0
    finally:
        kernel32.CloseHandle(ctypes.c_void_p(handle))


async def wait_until(condition, bound: float) -> bool:
    """Poll `condition` until it holds or `bound` seconds passed."""
    give_up = time.monotonic() + bound
    while not condition():
        if time.monotonic() > give_up:
            return False
        await asyncio.sleep(0.01)
    return True


class RunnerTrace:
    """The transport's private trace, timed, with the stdin pipe observed.

    On `spawn` it wraps the pipe's `write` and `abort`, so the runner sees
    what the SDK attempted at the pipe and when it dropped it, not only what
    the transport reports.
    """

    def __init__(self, root: Path, control: dict):
        self.records: list[tuple[str, float, dict]] = []
        self._root = root
        self._first_write = control.get("touch_on_sdk_write", {}).get("first")
        self._held = control.get("hold_frame_until_exit", {}).get("held")
        self.exited = asyncio.Event()

    def record(self, event: str, **detail: object) -> None:
        self.records.append((event, time.monotonic(), detail))
        if event == "spawn":
            self._observe(detail.pop("stdin"))
        elif event == "exit":
            self.exited.set()

    def _observe(self, pipe) -> None:
        write, abort = pipe.write, pipe.abort

        def observed_write(data) -> None:
            data = bytes(data)
            self.record("cancel_write" if data == CANCEL_FRAME else "write", data=data)
            if self._first_write and len(self.records_of("write", "cancel_write")) == 1:
                (self._root / self._first_write).touch()
            write(data)

        def observed_abort() -> None:
            self.record("abort")
            abort()

        pipe.write, pipe.abort = observed_write, observed_abort

    async def frame(self, line: bytearray) -> None:
        # Holds the terminal frame at the validation boundary until the SDK
        # has seen the exit; the `held` file lets the fake exit only then.
        if self._held and is_finished(line):
            self.record("held")
            (self._root / self._held).touch()
            await self.exited.wait()
            self.record("released")

    def records_of(self, *events: str) -> list[tuple[int, float, dict]]:
        return [(index, at, detail) for index, (name, at, detail) in enumerate(self.records) if name in events]

    def first(self, event: str) -> tuple[int, float, dict] | None:
        found = self.records_of(event)
        return found[0] if found else None

    def writes(self) -> list[bytes]:
        return [detail["data"] for _, _, detail in self.records_of("write", "cancel_write")]


class _CoreCase(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """A temporary directory, fake-core, and the cleanup every started core needs."""

    @classmethod
    def setUpClass(cls):
        cls.fake_core = fake_core()

    def install_scenario(self, scenario: dict) -> Path:
        binary = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        install_sidecar(self.fake_core, binary, scenario, CORE_OBSERVATIONS)
        return binary

    def observed(self) -> list[dict]:
        """Fake-core's records; a failed fake assertion fails the test."""
        entries = read_observations(self.root / CORE_OBSERVATIONS)
        failed = [entry["message"] for entry in entries if entry["event"] == "assertion_failed"]
        self.assertEqual(failed, [], "fake-core failed an assertion")
        return entries

    def start(self, core: Path, operation, sink=None, *, releases=(), **options):
        """Start a transport whose cleanup releases and ends everything."""
        transport = _core.CoreTransport(core, operation, sink or (lambda value: None), **options)
        self.addAsyncCleanup(self.stop, transport, releases)
        return transport

    async def stop(self, transport, releases) -> None:
        """Release the fixture's barriers and end the core.

        Runs after every test, so a failed one leaves no running process or
        open barrier, and the fixture is removed only once its holders exited.
        """
        for name in releases:
            (self.root / name).touch()
        if transport._process is not None:  # a core was started
            transport._kill()
            await asyncio.wait_for(asyncio.shield(transport._exited), CLOSE_BOUND)
        await self.wait_for_holders()

    async def wait_for_holders(self) -> None:
        if not (self.root / CORE_OBSERVATIONS).exists():
            return
        for entry in read_observations(self.root / CORE_OBSERVATIONS):
            if entry["event"] == "spawned":
                pid = entry["child_pid"]
                gone = await wait_until(lambda: not process_alive(pid), CLOSE_BOUND)
                self.assertTrue(gone, f"the holder {pid} did not exit")

    def run_operation(self, run_id: str, deadline: float = RUN_DEADLINE, executable=None):
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=deadline)
        return _core.RunOperation(run_id, request, executable or str(self.root / "missing-codex"))


class TransportConformanceTest(_CoreCase):
    """Every transport case through `_core.CoreTransport` and fake-core."""

    async def check(self, name: str, case: dict) -> None:
        RAN.add(name)
        self.assertEqual(unknown_obligations(case), [], "the runner does not know these")
        control = case.get("control", {})
        expect = case["expect"]
        settle_expect = expect.get("settle", {})
        run_id = uuid.uuid4().hex
        executables = {
            provider: install_fake(self.root, provider, scenario)
            for provider, scenario in case.get("fake", {}).items()
        }
        trace = RunnerTrace(self.root, control)
        watchdog = control.get("watchdog_seconds", _core.WATCHDOG_SECONDS)
        operation = self.operation(case, run_id, executables)
        releases = [name for name in (control.get("touch_after_result"),) if name]
        started = time.monotonic()
        delivered: list = []
        transport = self.start(
            self.install_core(case["core"], run_id),
            operation,
            delivered.append,
            releases=releases,
            watchdog_seconds=watchdog,
            trace=trace,
        )
        # Registered later, so it runs first: the control task is joined
        # before the barriers open.
        controller = asyncio.create_task(self.cancel_when(transport, trace, control.get("cancel")))
        self.addAsyncCleanup(self.join, controller)
        reaped = expect.get("core", {}).get("reaped_by_sdk")
        bound = REAP_BOUND if reaped else operation.budget + watchdog + SLACK
        finished = await asyncio.wait_for(transport.result(), bound)
        if settle_expect.get("late_reply") == "refused" and os.name == "nt":
            # The barrier is still closed, so only the SDK's kill can end it.
            self.assertTrue(await wait_until(trace.exited.is_set, REAP_BOUND), "the core was not killed")
        for release in releases:
            (self.root / release).touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        await self.wait_for_holders()
        observed = self.observed() if "scenario" in case["core"] else []
        self.assert_fake_exit(trace, observed)
        self.assertEqual(len(trace.records_of("settle")), 1, "the operation settled exactly once")
        self.assert_outcome(case, finished.result)
        self.assert_core(expect.get("core", {}), trace, observed)
        self.assert_first_write(expect.get("sdk_first_write"), trace)
        if expect.get("provider_launched") is False:
            for provider in case["fake"]:
                self.assertEqual(launches(self.root, provider), [], provider)
        self.assert_settle(settle_expect, trace, observed, watchdog, started, operation)
        if control.get("hold_frame_until_exit"):
            order = [trace.first(event) for event in ("held", "exit", "released", "settle")]
            self.assertTrue(all(order), f"missing hold records: {order}")
            self.assertEqual(sorted(order), order, "held, exit seen, frame validated, settled")
        if "sdk_frame" in expect:
            self.assert_frame(expect["sdk_frame"], trace, observed)
        if "transport_events" in expect:
            self.assertEqual([kind_of(value) for value in delivered], expect["transport_events"])

    def install_core(self, spec: dict, run_id: str) -> Path:
        if spec.get("missing"):
            return self.root / "missing-core"
        if spec.get("not_executable"):
            path = self.root / "core-not-executable"
            path.write_bytes(b"not a program\n")
            path.chmod(0o644)
            return path
        return self.install_scenario(with_run_id(spec["scenario"], run_id))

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

    async def cancel_when(self, transport, trace: RunnerTrace, cancel: dict | None) -> None:
        if cancel is None:
            return
        if "after_file" in cancel:
            while not (self.root / cancel["after_file"]).exists():
                await asyncio.sleep(0.01)
            trace.record("cancel_file_seen")
        transport.cancel()

    @staticmethod
    async def join(task: asyncio.Task) -> None:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)

    def assert_fake_exit(self, trace: RunnerTrace, observed: list[dict]) -> None:
        """A fake the SDK did not kill ended its scenario and exited with 0."""
        if not observed:
            return
        exits = [entry["code"] for entry in observed if entry["event"] == "exit"]
        if trace.first("kill") is None:
            self.assertEqual(exits, [0], "fake-core did not end its scenario cleanly")
        else:
            self.assertIn(exits, ([], [0]))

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
            self.assertEqual(len(writes), 1, "one request attempt and nothing after it")
            self.assertIn("eof", events, "the core read to EOF")
            self.assertTrue(0 < len(reads) < len(writes[0]), "a nonempty strict prefix")
            self.assertTrue(writes[0].startswith(reads), "the core read the request's prefix")
            abort, seen = trace.first("abort"), trace.first("cancel_file_seen")
            self.assertIsNotNone(abort, "the SDK never aborted stdin")
            # The fake sleeps 3 s after the prefix before it reads again.
            self.assertLess(abort[1] - seen[1], 3.0, "the abort came after the fake resumed reading")
        if "stdin_closed" in expect:
            self.assertEqual("eof" in events, expect["stdin_closed"])
        if "flood" in expect:
            self.assertIn("flood_done", events)
        if "reaped_by_sdk" in expect:
            kill, exit, settle = (trace.first(event) for event in ("kill", "exit", "settle"))
            reaped = (
                kill is not None
                and exit is not None
                and kill[0] < exit[0] < settle[0]
                and exit[2]["code"] == KILLED
                and "exit" not in events  # the fake records its own end; a killed one never does
            )
            self.assertEqual(reaped, expect["reaped_by_sdk"], (kill, exit, settle))

    def assert_first_write(self, expected: str | None, trace: RunnerTrace) -> None:
        if expected is None:
            return
        write, hello = trace.first("write"), trace.first("hello")
        if expected == "none":
            self.assertEqual(trace.writes(), [], "the SDK attempted a write")
        else:
            self.assertIsNotNone(hello)
            self.assertIsNotNone(write)
            self.assertGreater(write[0], hello[0], "the SDK wrote before the complete hello")

    def assert_settle(self, expect, trace, observed, watchdog, started, operation) -> None:
        if not expect:
            return
        index, settled_at, settle = trace.first("settle")
        armed = trace.records_of("armed")
        if "armed_by" in expect:
            self.assertEqual(len(armed), 1, "the watchdog was armed exactly once")
            self.assert_trigger(expect["armed_by"], armed[0], trace, started, operation)
        if "at" in expect:
            self.assertEqual(settle["at"], expect["at"])
            if expect["at"] == "eof_and_exit":
                for event in ("eof", "exit"):
                    seen = trace.first(event)
                    self.assertTrue(seen is not None and seen[0] < index, f"settled before {event}")
            if expect["at"] == "expiry":
                expired = trace.first("expired")
                self.assertIsNotNone(expired)
                waited = expired[1] - armed[0][1]
                self.assertGreaterEqual(waited, watchdog - EPSILON, "expired early")
                self.assertLessEqual(waited, watchdog + SLACK, "expired late")
        if "core_alive" in expect:
            self.assertEqual(settle["alive"], expect["core_alive"])
        if "stdout_closed" in expect:
            closed = trace.first("stdout_closed")
            self.assertEqual(closed is not None and closed[0] < index, expect["stdout_closed"])
        if expect.get("within_watchdog"):
            abort = trace.first("abort")
            self.assertIsNotNone(abort, "the SDK never aborted stdin")
            self.assertLessEqual(settled_at - abort[1], watchdog + SLACK)
        if expect.get("late_reply") == "refused":
            if os.name == "nt":
                kill, exit = trace.first("kill"), trace.first("exit")
                self.assertTrue(kill is not None and kill[0] < exit[0], "the core was not killed")
                self.assertEqual(exit[2]["code"], KILLED)
            else:
                failed = [entry for entry in observed if entry["event"] == "write_failed"]
                self.assertEqual(
                    [(entry["step"], entry["error_kind"]) for entry in failed],
                    [("emit", "BrokenPipe")],
                )

    def assert_trigger(self, cause: str, armed, trace: RunnerTrace, started: float, operation) -> None:
        """The arm happened at its trigger, which the runner observed itself."""
        index, at, detail = armed
        self.assertEqual(detail["by"], cause)
        trigger = [record for record in trace.records_of(TRIGGER[cause]) if record[0] < index]
        self.assertTrue(trigger, f"no {TRIGGER[cause]} before the arm")
        self.assertLessEqual(at - trigger[-1][1], EPSILON, f"armed late after {TRIGGER[cause]}")
        if cause == "deadline":
            self.assertEqual(trigger[-1][2]["code"], "timeout")
            self.assertGreaterEqual(at - started, operation.budget - EPSILON, "armed before the deadline")

    def assert_frame(self, expect: dict, trace: RunnerTrace, observed: list[dict]) -> None:
        verdicts = [entry for entry in observed if entry["event"] == "frame_checked"]
        self.assertEqual([entry["valid"] for entry in verdicts], [True], verdicts)
        attempted = trace.writes()[0]
        received = b"".join(bytes.fromhex(entry["hex"]) for entry in observed if entry["event"] == "read")
        received = received[: received.find(b"\n") + 1]
        self.assertEqual(received, attempted, "the core received what the SDK wrote")
        self.assertTrue(attempted.endswith(b"\n") and attempted.count(b"\n") == 1, "one whole frame")
        frame = strict_json(attempted)
        self.assertEqual(frame["type"], expect["type"])
        for key, value in expect["fields"].items():
            self.assertIn(key, frame)
            self.assertEqual(frame[key], value, key)


class CoreTransportTest(_CoreCase):
    """How the transport starts the core, treats its stderr and fails safely."""

    def scenario(self, steps: list[dict]) -> tuple[str, Path]:
        run_id = uuid.uuid4().hex
        return run_id, self.install_scenario({"stdin": "on_demand", "steps": with_run_id(steps, run_id)})

    @unittest.skipIf(os.name == "nt", "a process group is a POSIX notion")
    async def test_the_core_leads_its_own_process_group(self):
        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"touch": "ready"}, {"wait_for_file": "release"}]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id), releases=["release"], trace=trace)
        self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
        pid = trace.first("spawn")[2]["pid"]
        self.assertEqual(os.getpgid(pid), pid)
        self.assertNotEqual(os.getpgid(pid), os.getpgid(0))
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_stderr_flood_neither_blocks_nor_reaches_the_result(self):
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"bytes": 1}},
                {"stderr": "secret " * 9362, "repeat": 256},
                {"emit": {"type": "finished", "result": READY}},
            ]
        )
        transport = self.start(core, self.run_operation(run_id))
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual((finished.result.status, finished.result.text), ("succeeded", "Ready."))
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_the_request_is_encoded_once_before_the_core_starts(self):
        class Changing:
            """A caller's path whose every conversion differs."""

            calls = 0

            def __fspath__(self):
                Changing.calls += 1
                return f"/opt/codex-{Changing.calls}"

        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"lines": 1}}, {"emit": {"type": "finished", "result": READY}}]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id, executable=Changing()), trace=trace)
        await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(Changing.calls, 1)
        self.assertIn(b"/opt/codex-1", trace.writes()[0])

    async def test_expiry_crossed_while_validating_finished_wins(self):
        # The deadline arms a 1 s watchdog; validation of `finished` then
        # outlasts it before the timer can run, so the frame must not count.
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"bytes": 1}},
                {"sleep_ms": 1500},
                {"emit": {"type": "finished", "result": READY}},
                {"wait_for_file": "release", "timeout_ms": 20000},
            ]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(
            core, self.run_operation(run_id, deadline=1), releases=["release"], watchdog_seconds=1, trace=trace
        )

        async def slow_validation(line):
            if is_finished(line):
                self.assertIsNotNone(transport._expiry, "the deadline did not arm the watchdog")
                time.sleep(max(0.0, transport._expiry - transport._loop.time()) + 0.1)

        trace.frame = slow_validation
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")

    async def test_a_failing_sink_settles_once_and_closes(self):
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"bytes": 1}},
                {"emit": STARTED},
                {"read_stdin": {}},
            ]
        )

        def sink(value):
            raise RuntimeError("the caller's sink failed")

        with self.assertLogs("agent_subprocess", "ERROR"):
            transport = self.start(core, self.run_operation(run_id), sink)
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(
            (finished.result.error.code, finished.result.error.message), ("core_error", _core._INTERNAL)
        )

    async def test_a_cancelled_lifecycle_settles_and_closes_the_pipes(self):
        run_id, core = self.scenario([HELLO, {"read_stdin": {"bytes": 1}}, {"touch": "ready"}, {"read_stdin": {}}])
        transport = self.start(core, self.run_operation(run_id))
        self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
        transport._task.cancel()
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "cancelled")
        for fd in (0, 1, 2):
            pipe = transport._process.get_pipe_transport(fd)
            self.assertTrue(pipe is None or pipe.is_closing(), fd)
        # stdin EOF ends the fake; the exit then closes the process handle.
        await asyncio.wait_for(asyncio.shield(transport._exited), CLOSE_BOUND)
        await asyncio.sleep(0)
        self.assertTrue(transport._process.is_closing())

    async def test_a_kill_the_os_refuses_still_settles(self):
        run_id, core = self.scenario([{"stdout": "[]\n"}, {"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        with patch.object(base_subprocess.BaseSubprocessTransport, "kill", side_effect=PermissionError):
            transport = self.start(
                core, self.run_operation(run_id), releases=["release"], watchdog_seconds=1, trace=trace
            )
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertIsNotNone(trace.first("kill_failed"))
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    @unittest.skipIf(os.name == "nt", "the core here is a POSIX shell script")
    async def test_stdin_closed_by_the_core_still_arms_the_watchdog(self):
        hello = '{"type":"hello","protocol":1,"core_version":"0.4.0"}'
        endings = {"invalid frame": "printf '[]\\n'", "stdout EOF": "exec 1>&-"}
        for index, (name, ending) in enumerate(endings.items()):
            with self.subTest(name):
                core = self.root / f"core-{index}"
                # stdin goes first, so the request write fails at the pipe.
                core.write_text(f"#!/bin/sh\nexec 0<&-\nprintf '{hello}\\n'\nsleep 0.3\n{ending}\nexec sleep 30\n")
                core.chmod(0o755)
                trace = RunnerTrace(self.root, {})
                transport = self.start(core, self.run_operation("run-1"), watchdog_seconds=1, trace=trace)
                finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
                self.assertEqual(finished.result.error.code, "core_error")
                armed = trace.records_of("armed")
                self.assertEqual([detail["by"] for _, _, detail in armed], ["stdin_close"])
                self.assertEqual(trace.first("settle")[2]["at"], "expiry")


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
