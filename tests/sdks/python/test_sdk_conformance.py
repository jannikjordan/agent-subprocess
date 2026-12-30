"""Run the cases of tests/conformance/sdk: `transport` through `_transport`, `public` through `Client`.

Each case starts fake-core (src/core/crates/fake-cli) as the core. A `transport`
case drives one `CoreTransport`; a `public` case runs through `Client` with
fake-core as the deployment's core. The runner asserts every obligation the
case declares, as docs/protocol/sdk-cases.md defines them, from the
transport's private trace, the stdin pipe's own `write` and `abort` calls,
the sink's values, the public events and fake-core's observations, and fails
on an obligation it does not know. The complete discovered set is checked
once, at import and before any case is routed to a runner, against
src/protocol/schema/sdk-case.schema.json by fake-core's validator (the one the
Rust schema tests use) and against what the runners exercise, so a member,
value or scope either does not know fails every run of this module, a
targeted one included, instead of being routed or skipped.

A public case runs in a worker process of its own (`_public_worker`), so a
case task that absorbs cancellation cannot hang the test: teardown stops
the worker, which kills its core and cancels the task, and kills a worker
that does not close in time, then confirms through a handle held since the
core's launch that the core is gone.
"""

import asyncio
import dataclasses
import errno
import json
import multiprocessing
import os
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
import uuid
from pathlib import Path
from unittest.mock import PropertyMock, patch

import _case_outcomes
import _public_worker
from _binaries import FixtureMissing, fake_core
from _exact_run_fixture import MUTATED, PAYLOAD, assert_exact_request, exact_run_case
from _process_fixture import ProcessHandle
from _repository import RUNNER, SDK_CASES, CORE_FEATURES, CURRENT
from _scenarios import allowing, install_fake, install_sidecar, launches, read_observations, wait_for_path, wait_until, with_run_id
from _transport_clock import TransportClock
from agent_subprocess import Client, Prompt, RunEvent, RunRequest, SessionFinished, _session_api
from agent_subprocess._codec import (
    errors as _errors,
    fields as _fields,
    frame_reader as _frame_reader,
    run_request as _run_request,
)
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import (
    core_transport as _core_transport,
    deciding as _deciding,
    decision as _decision,
    locate as _locate,
    core_process as _process,
    spawn as _spawn,
    startup as _startup,
)
from agent_subprocess._codec.outbound import CANCEL_FRAME
from agent_subprocess._codec.results import Finished
from _session_cases import SessionScript, session_request, subset
from test_conformance import PROVIDERS, _CaseMixin, exact_schema_fields, exact_vectors, opt_in_fields

RUN_DEADLINE = RUNNER["run_deadline_seconds"]
INVENTORY_DEADLINE = RUNNER["inventory_deadline_seconds"]
# How late a result may arrive after its watchdog period, for scheduling.
SLACK = RUNNER["slack_seconds"]
# How far apart a watchdog arm and the record of its trigger may be.
EPSILON = RUNNER["epsilon_seconds"]
# The bound for a case whose core the SDK must kill; the scenario's barrier
# waits longer, so a core that outlives the bound fails the case.
REAP_BOUND = RUNNER["reap_bound_seconds"]
# How long a core or holder may take to exit once the runner released it.
CLOSE_BOUND = RUNNER["close_bound_seconds"]
# How long a public worker process may take to start serving.
WORKER_START_BOUND = CLOSE_BOUND
# What a killed core reports: SIGKILL on POSIX, TerminateProcess(1) on Windows.
KILLED = 1 if os.name == "nt" else -signal.SIGKILL
CORE_OBSERVATIONS = "core.observations.jsonl"


def keys(*leaves: str, **nested) -> dict:
    """A case object the runner supports: leaf members it checks and nested objects."""
    return {**dict.fromkeys(leaves), **nested}


def one_of(*values) -> frozenset:
    """A member whose value the runner supports only from `values`."""
    return frozenset(values)


# What each runner exercises, member by member, over the whole case: a
# member, value or variant missing here fails the case instead of passing
# unchecked. Lists apply their spec to each item.
ERROR = keys("code", "message", "message_contains", "reason", "tool", "remedy")
RESULT = keys("status", "text", "text_repeat", "structured_output_json", error=ERROR)
EVENT = keys("kind", "text", "activity", "report")
CANCEL = keys("at", "after_file")
CASE = ("$schema", "description", "scope", "requires")


SUPPORTED = {
    "transport": keys(
        *CASE,
        operation=one_of("run", "list_providers"),
        request=keys(
            "provider", "deadline_seconds", "include_usage", "opt_in", "session", "resume_session_id", "output_schema_json",
            "reports", "answer_deltas", "native_tools", "on_unavailable",
            max_used_percent=keys("session", "weekly"), images=keys("data"),
            prompt=keys("text", repeat=keys("text", "count")),
        ),
        core=keys("scenario", "missing", "not_executable"),
        fake=keys("codex", "claude"),
        control=keys(
            "touch_after_result", "watchdog_seconds", "touch_on_sdk_abort",
            cancel=CANCEL, touch_on_sdk_write=keys("first"), hold_frame_until_exit=keys("held"),
            deadline_after_started=keys("seconds", "touch_on_deadline"),
            deadline_after_file=keys("file", "seconds"),
        ),
        expect=keys(
            "sdk_first_write", "provider_launched", "transport_events",
            result=RESULT,
            providers=keys(
                "provider", "executable", "version", "compatible", "auth_status", "plan", "limits",
                "usage_status", error=ERROR,
            ),
            core=keys("stdin", "stdin_closed", "flood", "reaped_by_sdk"),
            settle=keys("armed_by", "at", "core_alive", "stdout_closed", "once", "within_watchdog", "late_reply"),
            sdk_frame=keys("type", "fields", "output_schema_json"),
        ),
    ),
    # Public cases run through `Client.start` with fake-core as the core.
    "public": keys(
        *CASE,
        operation=one_of("run"),
        request=keys(
            "provider", "deadline_seconds", "session", "resume_session_id", "output_schema_json", "reports", "answer_deltas",
            prompt=keys("text"),
        ),
        core=keys("scenario"),
        control=keys(cancel=CANCEL, consume=one_of("stream", "after_result")),
        expect=keys(
            result=RESULT,
            events=keys("kinds", "texts", "contains_kinds", "min_count", "max_count", head=EVENT, tail=EVENT),
            truncation=keys("live_events"),
        ),
    ),
}  # fmt: skip
# Session cases use their own commands, events and handshake assertions.
PUBLIC_SESSION = keys(
    *CASE,
    operation=one_of("session"),
    script=None,
    request=keys("provider", "approval_mode", "permissions", "session", "app_tools"),
    core=keys("scenario"),
    fake=keys("codex", "claude"),
    control=keys("touch_after_result"),
    expect=keys(
        "sdk_first_write", "provider_launched", "events",
        result=keys("status", "auth_source", error=keys("code", "reason")),
        core=keys("stdin", "reaped_by_sdk"),
    ),
)
# The trace record each watchdog trigger is checked against.
TRIGGER = {"deadline": "deadline", "cancel": "cancel_write", "stdin_close": "stdin_closed", "core_exit": "exit"}
# A `terminate` arm stands for the handshake cause the transport names.
CAUSE = {"cancelled": "interrupt", "timeout": "deadline", "core_error": "handshake_failed"}
# The case outcomes of this process, per scope.
OUTCOMES = {scope: _case_outcomes.Outcomes(f"{scope} SDK conformance") for scope in ("transport", "public")}
HELLO = {"emit": {"type": "hello", "protocol": 1, "core_version": "0.4.0",
                  "features": CORE_FEATURES["release"]}}
STARTED = {"type": "event", "run_id": "{run_id}", "provider": "codex", "sequence": 1, "kind": "started"}
READY = {"run_id": "{run_id}", "provider": "codex", "status": "succeeded", "text": "Ready.", "error": None}


class InadmissibleCases(ValueError):
    """Discovered cases no runner may take; `rejected` maps each case path to its problems."""

    def __init__(self, rejected: dict[str, list[str]]):
        super().__init__(f"SDK cases no runner may take: {rejected}")
        self.rejected = rejected


def admitted_cases(root: Path) -> dict[str, list[tuple[str, str, dict]]]:
    """Every case under `root`, validated as one set, then routed to its scope's runner.

    Returns (test name, case path, case) triples per scope, in a stable
    order. Raises `InadmissibleCases` naming every case the schema rejects
    or no runner can exercise, an unknown scope included, before any is
    routed.
    """
    cases = _case_outcomes.load(root)
    try:
        schemas = schema_problems([case for _, _, case in cases])
    except FixtureMissing:
        # Optional mode without fake-core: no case can run, and each one
        # records its fixture skip by ID when it asks for fake-core.
        schemas = [[] for _ in cases]
    rejected = {
        path: problems
        for (_, path, case), schema in zip(cases, schemas, strict=True)
        if (problems := admission_problems(case, schema))
    }
    if rejected:
        raise InadmissibleCases(rejected)
    return {scope: [entry for entry in cases if entry[2]["scope"] == scope] for scope in SUPPORTED}


def schema_problems(cases: list[dict]) -> list[list[str]]:
    """The sdk-case.schema.json errors of each case, by fake-core's validator."""
    checked = subprocess.run(
        [str(fake_core()), "--check-sdk-cases"],
        input=json.dumps(cases).encode("utf-8"),
        capture_output=True,
        timeout=60,
        check=True,
    )
    report = json.loads(checked.stdout)
    assert isinstance(report, list) and len(report) == len(cases), report
    return report


def admission_problems(case: dict, schema: list[str]) -> list[str]:
    """Why a runner must not route `case`: schema errors, then what no runner can exercise.

    `schema` is the case's entry from `schema_problems`.
    """
    if schema:
        return [f"schema: {problem}" for problem in schema]
    return unknown_obligations(case)


def unknown_obligations(case: dict) -> list[str]:
    """Every member, value or variant of the case the runner of its scope cannot exercise.

    The obligations a missing feature gates (`GATED`) are deferred until the
    SDK supports it; every other member is checked now.
    """
    if case.get("scope") not in SUPPORTED:
        return [f"scope={case.get('scope')!r}"]
    expect = case.get("expect")
    frame = expect.get("sdk_frame") if isinstance(expect, dict) else None
    if isinstance(frame, dict) and "output_schema_json" in frame and (
        case.get("operation") != "run" or frame.get("type") != "run"
    ):
        return ["expect.sdk_frame.output_schema_json requires a run frame"]
    if case["scope"] == "public" and case.get("operation") == "session":
        return _unsupported(case, PUBLIC_SESSION, "")
    return _unsupported(case, SUPPORTED[case["scope"]], "")


def _unsupported(value, spec, path: str) -> list[str]:
    if isinstance(spec, frozenset):
        return [] if value in spec else [f"{path}={value!r}"]
    if spec is None:
        return []
    if isinstance(value, list):
        return [found for item in value for found in _unsupported(item, spec, path)]
    if not isinstance(value, dict):
        return []
    found = []
    for key, item in value.items():
        member = f"{path}.{key}" if path else key
        found += [member] if key not in spec else _unsupported(item, spec[key], member)
    return found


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


async def unlink_when_released(path: Path, bound: float) -> None:
    """Delete `path`, retrying while Windows still locks it, for at most `bound` seconds.

    Fails with the path and the last `PermissionError` once the bound passed.
    """
    give_up = time.monotonic() + bound
    while True:
        try:
            path.unlink(missing_ok=True)
            return
        except PermissionError as error:
            if time.monotonic() > give_up:
                raise AssertionError(f"{path} stayed locked for {bound} s: {error}") from error
        await asyncio.sleep(0.01)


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
        self._aborted = control.get("touch_on_sdk_abort")
        self._deadline_release = control.get("deadline_after_started", {}).get("touch_on_deadline")
        self.exited = asyncio.Event()

    def record(self, event: str, **detail: object) -> None:
        self.records.append((event, time.monotonic(), detail))
        if event == "spawn":
            self._observe(detail.pop("stdin"))
        elif event == "exit":
            self.exited.set()
        elif event == "deadline" and self._deadline_release:
            (self._root / self._deadline_release).touch()

    def _observe(self, pipe) -> None:
        write, abort = pipe.write, pipe.abort

        def observed_write(data) -> None:
            data = bytes(data)
            self.record("cancel_write" if data == CANCEL_FRAME else "write", data=data)
            if self._first_write and len(self.records_of("write", "cancel_write")) == 1:
                (self._root / self._first_write).touch()
            write(data)

        def observed_abort() -> None:
            abort()
            self.record("abort")
            if self._aborted:  # the scenario resumes reading only now
                (self._root / self._aborted).touch()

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

    @staticmethod
    def instant(record: tuple[int, float, dict]) -> float:
        """When it happened: the transport's own instant if it gave one."""
        return record[2].get("at", record[1])


class _CoreCase(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """A temporary directory, fake-core, and the cleanup every started core needs."""

    @property
    def fake_core(self) -> Path:
        """Located per test, so a missing fixture is recorded by case ID."""
        return fake_core()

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
            # The fake resumes reading only once the runner saw the abort.
            self.assertLess(seen[0], abort[0], "the abort came before the cancel was ready")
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

    def install_scenario(self, scenario: dict) -> Path:
        binary = self.expect_scenario(scenario)
        install_sidecar(self.fake_core, binary, scenario, CORE_OBSERVATIONS)
        return binary

    def expect_scenario(self, scenario: dict) -> Path:
        """Record the holders `scenario` spawns; return where its fake core goes."""
        binary = self.root / ("fake-core" + (".exe" if os.name == "nt" else ""))
        spawns = [step["spawn"] for step in scenario["steps"] if "spawn" in step]
        # A holder outlives the core; only its done file shows it let go.
        self.assertTrue(all("done" in spawn for spawn in spawns), "every holder needs a done file")
        self._holders = [spawn["done"] for spawn in spawns]
        self._binary = binary
        return binary

    def observed(self) -> list[dict]:
        """Fake-core's records; a failed fake assertion fails the test."""
        entries = read_observations(self.root / CORE_OBSERVATIONS)
        failed = [entry["message"] for entry in entries if entry["event"] == "assertion_failed"]
        self.assertEqual(failed, [], "fake-core failed an assertion")
        return entries

    def start(self, core: Path, operation, sink=None, *, releases=(), **options):
        """Start a transport whose cleanup releases and ends everything."""
        transport = _core_transport.CoreTransport(core, operation, sink or (lambda value: None), **options)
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
            transport._kill("test cleanup")
            await asyncio.wait_for(asyncio.shield(transport._exited), CLOSE_BOUND)
        await asyncio.wait({transport._task}, timeout=CLOSE_BOUND)
        self.assertTrue(transport._task.done(), "the transport did not finish")
        await self.wait_for_holders()

    # Windows refuses to delete a running image, so a holder's copy of the
    # fixture binary is deleted only once the holder is gone.
    image_locked_while_running = os.name == "nt"

    async def wait_for_holders(self) -> None:
        """Wait for each spawned holder's done file, then free the fixture's binary.

        The test body and the cleanup both call it; only the first call
        waits, so a persistent lock costs one bound and one failure.
        """
        if getattr(self, "_holders_checked", False):
            return
        self._holders_checked = True
        spawned = [entry for entry in self.fake_records() if entry["event"] == "spawned"]
        for done in getattr(self, "_holders", [])[: len(spawned)]:
            freed = await wait_until((self.root / done).exists, CLOSE_BOUND)
            self.assertTrue(freed, f"a holder never created {done}")
        if spawned and self.image_locked_while_running:
            await unlink_when_released(self._binary, CLOSE_BOUND)

    async def wait_for_cancel_file(self, cancel: dict) -> None:
        """Wait until the core created `control.cancel.after_file`, if the case names one.

        A scenario that never creates it fails the case after `REAP_BOUND`.
        """
        if "after_file" in cancel:
            created = await wait_for_path(self.root / cancel["after_file"], REAP_BOUND)
            self.assertTrue(created, f"the core never created {cancel['after_file']}")

    @staticmethod
    async def join(task: asyncio.Task) -> None:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)

    @staticmethod
    def arm_deadline(transport, remaining: float = 1.0) -> float:
        """Set the short test deadline after the fixture reaches the stage under test."""
        started = transport._loop.time()
        transport._facts.deadline = started + remaining
        transport._evaluate()
        return started

    def fake_records(self) -> list[dict]:
        path = self.root / CORE_OBSERVATIONS
        return read_observations(path) if path.exists() else []

    def run_operation(self, run_id: str, deadline: float = RUN_DEADLINE, executable=None):
        request = RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=deadline)
        return _requests.RunOperation(run_id, request, executable or str(self.root / "missing-codex"), tags_fit=None)


@dataclasses.dataclass(frozen=True, slots=True)
class OptInRunOperation(_requests.RunOperation):
    """A run that carries the case's opt-in fields, synthetic features included."""

    fields: frozenset[str] = frozenset()

    def prepare(self, seconds, host_cwd=None):
        frame, _ = _requests.RunOperation.prepare(self, seconds, host_cwd)
        return frame, self.fields


class _TransportCase(_CoreCase):
    """Every transport case through `_core_transport.CoreTransport` and fake-core."""

    async def check(self, case: dict) -> None:
        control = case.get("control", {})
        expect = case["expect"]
        settle_expect = expect.get("settle", {})
        run_id = uuid.uuid4().hex
        executables = {
            provider: install_fake(self.root, provider, scenario)
            for provider, scenario in case.get("fake", {}).items()
        }
        trace = RunnerTrace(self.root, control)
        watchdog = control.get("watchdog_seconds", _core_transport.WATCHDOG_SECONDS)
        operation = self.operation(case, run_id, executables)
        releases = [name for name in (control.get("touch_after_result"),) if name]
        budget = operation.budget
        deadline_at = time.monotonic() + budget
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
        deadline = control.get("deadline_after_started")
        if deadline:
            acknowledged = await wait_until(
                lambda: any(kind_of(event) == "started" for event in delivered), REAP_BOUND,
            )
            self.assertTrue(acknowledged, "the core never acknowledged the request")
        elif deadline := control.get("deadline_after_file"):
            # Give launch and pipe attachment the normal budget. This short
            # deadline exercises a running core that is still withholding hello.
            ready = self.root / deadline["file"]
            self.assertTrue(
                await wait_until(lambda: trace.first("spawn") is not None and ready.exists(), REAP_BOUND),
                f"the SDK never attached a core that created {ready.name}",
            )
        if deadline:
            budget = deadline["seconds"]
            deadline_at = self.arm_deadline(transport, budget) + budget
        reaped = expect.get("core", {}).get("reaped_by_sdk")
        bound = REAP_BOUND if reaped else budget + watchdog + SLACK
        finished = await asyncio.wait_for(transport.result(), bound)
        if settle_expect.get("late_reply") == "refused" and os.name == "nt":
            # The barrier is still closed, so only the SDK's kill can end it.
            self.assertTrue(await wait_until(trace.exited.is_set, REAP_BOUND), "the core was not killed")
        for release in releases:
            (self.root / release).touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        await self.wait_for_holders()
        observed = []
        if "scenario" in case["core"]:
            observed = self.observed()
            self.assert_fake_exit(trace, observed)
        self.assertEqual(len(trace.records_of("settle")), 1, "the operation settled exactly once")
        self.assert_outcome(case, finished.result)
        self.assert_core(expect.get("core", {}), trace, observed)
        self.assert_first_write(expect.get("sdk_first_write"), trace)
        if expect.get("provider_launched") is False:
            for provider in case["fake"]:
                self.assertEqual(launches(self.root, provider), [], provider)
        self.assert_settle(settle_expect, trace, observed, watchdog, deadline_at)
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

    def operation(self, case: dict, run_id: str, executables: dict) -> _requests.Operation:
        """The case's operation; a provider without a scenario gets a missing path."""
        overrides = {
            provider: executables.get(provider, str(self.root / f"missing-{provider}"))
            for provider in PROVIDERS
        }
        request = case["request"]
        if case["operation"] == "list_providers":
            return _requests.InventoryOperation(
                request.get("include_usage", False),
                request.get("deadline_seconds", INVENTORY_DEADLINE),
                overrides,
            )
        prompt = request["prompt"]
        text = prompt["text"] if "text" in prompt else prompt["repeat"]["text"] * prompt["repeat"]["count"]
        provider = request["provider"]
        from base64 import b64decode
        from agent_subprocess import ImageInput

        images = tuple(ImageInput.from_bytes(b64decode(item["data"], validate=True))
                       for item in request.get("images", ()))
        run = RunRequest(
            provider,
            self.root,
            Prompt.text(text, images=images),
            deadline_seconds=request.get("deadline_seconds", RUN_DEADLINE),
            **opt_in_fields(request),
        )
        if "opt_in" in request:
            return OptInRunOperation(run_id, run, overrides[provider], frozenset(request["opt_in"]), tags_fit=None)
        return _requests.RunOperation(run_id, run, overrides[provider], tags_fit=None)

    async def cancel_when(self, transport, trace: RunnerTrace, cancel: dict | None) -> None:
        if cancel is None:
            return
        await self.wait_for_cancel_file(cancel)
        trace.record("cancel_file_seen")
        transport.cancel()

    def assert_fake_exit(self, trace: RunnerTrace, observed: list[dict]) -> None:
        """The core's exit status matches fake-core's own exit record.

        The one exception is a termination the runner saw the SDK cause: a
        kill, then an exit with the killed status, and no fake exit record.
        """
        exit, kill = trace.first("exit"), trace.first("kill")
        self.assertIsNotNone(exit, "the core's exit was never observed")
        fake_exits = [entry["code"] for entry in observed if entry["event"] == "exit"]
        if kill is not None and kill[0] < exit[0] and exit[2]["code"] == KILLED:
            self.assertEqual(fake_exits, [], "a killed fake recorded its own exit")
        else:
            self.assertEqual((exit[2]["code"], fake_exits), (0, [0]), "fake-core did not end cleanly")

    def assert_outcome(self, case: dict, result) -> None:
        if case["operation"] == "list_providers":
            self.assert_providers(case["expect"]["providers"], result, None)
        else:
            self.assert_result(case["expect"]["result"], result)

    def assert_settle(self, expect, trace, observed, watchdog, deadline_at) -> None:
        if not expect:
            return
        index, settled_at, settle = trace.first("settle")
        armed = trace.records_of("armed")
        if "armed_by" in expect:
            self.assertEqual(len(armed), 1, "the watchdog was armed exactly once")
            self.assert_trigger(expect["armed_by"], armed[0], trace, deadline_at)
        if "at" in expect:
            self.assertEqual(settle["at"], expect["at"])
            if expect["at"] == "eof_and_exit":
                for event in ("eof", "exit"):
                    seen = trace.first(event)
                    self.assertTrue(seen is not None and seen[0] < index, f"settled before {event}")
            if expect["at"] == "expiry":
                self.assert_expiry(trace, armed, watchdog)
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

    def assert_trigger(self, cause: str, armed, trace: RunnerTrace, deadline_at: float) -> None:
        """The arm is at the instant of its trigger, which was recorded first."""
        index, _, detail = armed
        self.assertEqual(detail["by"], cause)
        name = CAUSE[detail["cause"]] if cause == "terminate" else TRIGGER[cause]
        trigger = [record for record in trace.records_of(name) if record[0] < index]
        self.assertTrue(trigger, f"no {name} before the arm")
        offset = trace.instant(armed) - trace.instant(trigger[0])
        self.assertLessEqual(abs(offset), EPSILON, f"armed {offset:.3f} s from {name}")
        if cause == "deadline":
            self.assertGreaterEqual(trace.instant(armed), deadline_at, "armed before the deadline")

    def assert_expiry(self, trace: RunnerTrace, armed, watchdog: float) -> None:
        """Arm, then expiry one watchdog period later, then settlement.

        The arm's instant was checked against its trigger's observation; the
        expiry, the stdout close and the settlement count at the times the
        runner observed them, never at times the transport claims.
        """
        expired, settle = trace.first("expired"), trace.first("settle")
        self.assertIsNotNone(expired)
        due = trace.instant(armed[0]) + watchdog
        self.assertAlmostEqual(trace.instant(expired), due, delta=1e-6)
        self.assertLess(armed[0][0], expired[0])
        self.assertLess(expired[0], settle[0])
        self.assertGreaterEqual(expired[1], due, "expired before the watchdog ran out")
        closed = trace.first("stdout_closed")
        if closed is not None:
            self.assertGreaterEqual(closed[1], due, "stdout closed before the watchdog ran out")
        self.assertGreaterEqual(settle[1], due, "settled before the watchdog ran out")
        self.assertLessEqual(settle[1] - due, SLACK, "expired late")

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
        if "output_schema_json" in expect:
            self.assert_schema_frame(attempted[:-1], expect)

    def assert_schema_frame(self, line: bytes, expect: dict) -> None:
        """Check the schema from the untouched frame instead of the JSON view."""
        expected = exact_schema_fields(expect)["output_schema"]
        field = _fields.Field(lambda value: isinstance(value, dict), inner=_fields.ExactPayload(_run_request.MAX_SCHEMA_BYTES))
        tables = {"run": {"output_schema": field}}
        frame = _frame_reader.parse_frame(line, tables=tables)
        self.assertIn("output_schema", frame)
        self.assert_json(frame["output_schema"].value(), expected, "output_schema")


class TransportConformanceTest(_TransportCase):
    """JSON fixtures are routed here by scope."""


class ExactSdkFixtureTest(_TransportCase):
    """Exercise exact fixture support independently of feature activation."""

    async def test_exact_run_preserves_wire_and_result(self):
        for result, schema in ((PAYLOAD, PAYLOAD), (MUTATED, PAYLOAD), (PAYLOAD, MUTATED)):
            with self.subTest(result=result, schema=schema):
                async with self.case_directory() as root:
                    case = exact_run_case(result)
                    case["expect"]["sdk_frame"] = {"type": "run", "fields": {}, "output_schema_json": schema}
                    if result == schema == PAYLOAD:
                        await self.check(case)
                    else:
                        message = "structured_output exact values" if result == MUTATED else "output_schema"
                        with self.assertRaisesRegex(AssertionError, message):
                            await self.check(case)
                    assert_exact_request(self, self.observed())

    def test_exact_sdk_frame_assertion_checks_bytes(self):
        for vector in exact_vectors()["accept"]:
            with self.subTest(vector=vector["name"]):
                line = ('{"type":"run","output_schema":' + vector["input"] + "}").encode("utf-8")
                self.assert_schema_frame(line, {"output_schema_json": vector["equal"]})
                with self.assertRaises(AssertionError):
                    self.assert_schema_frame(line, {"output_schema_json": vector["unequal"]})
        line = br'{"type":"run","output_schema":{},"\u006futput_schema":{"n":1}}'
        with self.assertRaises(_errors.WireError):
            self.assert_schema_frame(line, {"output_schema_json": '{"n":1}'})


class PublicWorker:
    """One public case in a worker process the test can always end (`_public_worker`).

    A reader thread takes the worker's reports off the test's loop, so a
    partial message never blocks a bound. It holds each core by identity
    (`ProcessHandle`) before acknowledging its launch, so the core cannot be
    reaped, nor its PID reused, before the test holds it. Construct it, then
    register `end` and only then `start` it, so a failing start is still
    torn down. `end` stops the worker, kills it if it does not close in time,
    and confirms every exit.

    Two locks order the reader against `end`: `_acquiring` covers opening a
    core's handle and, in `end`, killing the worker and closing its
    commands, either of which can free the core's PID; `_sending` covers
    every write to the commands and their close.
    """

    def __init__(self, spec: dict):
        context = multiprocessing.get_context("spawn")
        self._child_commands, self._commands = context.Pipe(duplex=False)
        self._reports, self._child_reports = context.Pipe(duplex=False)
        self._process = context.Process(
            target=_public_worker.serve,
            args=(self._child_commands, self._child_reports, spec),
            name="public-case",
            daemon=True,
        )
        self.cores: list[ProcessHandle] = []
        self.problems: list[str] = []
        self._sending = threading.Lock()
        self._acquiring = threading.Lock()
        self._released = False  # set under `_acquiring` once `end` may free the cores' PIDs
        self._inbox: queue.Queue[tuple[str, object]] = queue.Queue()
        self._messages: dict[str, object] = {}
        self._ended: tuple[list[str], str | None] | None = None
        self._closed = False
        self._reader = threading.Thread(target=self._read, name="public-case-reports", daemon=True)

    def start(self) -> None:
        """Start the reader, then the worker; the worker's ends close either way."""
        try:
            self._reader.start()
            self._process.start()
        finally:
            # Once these close, the reader sees EOF when the worker is gone,
            # or at once if it never started.
            self._child_commands.close()
            self._child_reports.close()

    def _started(self) -> bool:
        return self._process.pid is not None

    def _send(self, kind: str, value: object = None) -> None:
        """Write a command unless `end` closed them; the reader's way to answer."""
        with self._sending:
            if not self._commands.closed:
                self._commands.send((kind, value))

    def _hold(self, pid: int) -> ProcessHandle:
        return ProcessHandle(pid)

    def _read(self) -> None:
        """Receive every report until the worker's end closes the connection."""
        while True:
            try:
                kind, value = self._reports.recv()
            except (EOFError, OSError):
                self._inbox.put(("gone", None))
                return
            if kind == "core":
                answer = self._adopt(value)
                try:
                    if answer is not None:
                        self._send(answer, value)
                except OSError:
                    pass  # the worker is gone; `end` confirms its exit
            elif kind == "unheld":
                self.problems.append(f"the worker gave up waiting for the test to hold core {value}")
            self._inbox.put((kind, value))

    def _adopt(self, pid: int) -> str | None:
        """Hold core `pid` for the teardown; the answer for the worker, None once released.

        Once `end` released the worker the PID may be another process's, so
        it is not opened.
        """
        with self._acquiring:
            if self._released:
                return None
            try:
                self.cores.append(self._hold(pid))
            except OSError as error:
                self.problems.append(f"the test could not hold core {pid}: {error!r}")
                return "refused"
            return "held"

    async def receive(self, *kinds: str, bound: float) -> tuple[str, object]:
        """The first of `kinds` the worker reports within `bound`; TimeoutError otherwise."""
        give_up = time.monotonic() + bound
        while True:
            while not self._inbox.empty():
                kind, value = self._inbox.get_nowait()
                self._messages[kind] = value
            for kind in kinds:
                if kind in self._messages:
                    return kind, self._messages[kind]
            if "gone" in self._messages:
                try:
                    code = self._process.exitcode
                except (OSError, ValueError) as refused:
                    code = f"unknown ({refused!r})"
                raise AssertionError(f"the public worker ended with exit code {code}")
            if time.monotonic() > give_up:
                raise TimeoutError(f"the public worker reported none of {kinds} within {bound} s")
            await asyncio.sleep(0.01)

    def alive(self) -> bool:
        """Whether the worker process still runs; False once `end` confirmed its exit."""
        return not self._closed and self._started() and self._process.is_alive()

    def core_alive(self) -> bool:
        return any(not core.exited() for core in self.cores)

    async def end(self, bound: float) -> tuple[list[str], str | None]:
        """Stop the worker, killing it if it does not close within `bound`; once it finished.

        Returns everything that went wrong (a worker killed for absorbing the
        stop, a process outliving its teardown, a kill, wait or close the OS
        refused) and the worker's own shutdown error, if any. Every step runs
        whatever the steps before it did, except that the worker is never
        released (killed or its commands ended) while the reader may still
        open a core's handle or write to the commands: then `end` returns
        what went wrong so far and a later call carries on.
        """
        if self._ended is not None:
            return self._ended
        problems: list[str] = []
        error = None

        def holds(condition, failure: str) -> bool:
            try:
                return condition()
            except (OSError, ValueError) as refused:
                problems.append(f"{failure}: {refused!r}")
                return False

        async def settled(condition, failure: str, report: bool = True) -> bool:
            try:
                if await wait_until(condition, bound):
                    return True
                if report:
                    problems.append(failure)
            except (OSError, ValueError) as refused:
                problems.append(f"{failure}: {refused!r}")
            return False

        stopped = True
        if self._started():
            if await self._take(self._sending, bound):
                try:
                    if not self._commands.closed:
                        self._commands.send(("stop", None))
                except (OSError, ValueError):
                    pass  # the worker is gone already
                finally:
                    self._sending.release()
            else:
                problems.append("the reader kept the commands busy")
            try:
                _, error = await self.receive("closed", bound=bound)
            except TimeoutError:
                problems.append("the public case's task absorbed every cancellation")
            except AssertionError as gone:
                problems.append(str(gone))
            stopped = await settled(lambda: not self.alive(), "the public worker did not stop", report=False)
        # Killing the worker or ending its commands (EOF, which also covers a
        # kill the OS refused) can free its cores' PIDs, so it waits for a
        # handle being opened, and no handle is opened after it.
        if not await self._take(self._acquiring, bound):
            problems.append("the reader never finished opening a core's handle")
            return self.problems + problems, error
        try:
            self._released = True
            if not stopped:
                try:
                    self._process.kill()
                except (OSError, ValueError) as refused:
                    problems.append(f"killing the public worker failed: {refused!r}")
            if not await self._take(self._sending, bound):
                problems.append("the reader kept the commands from closing")
                return self.problems + problems, error
            try:
                self._close("commands", self._commands.close, problems)
            finally:
                self._sending.release()
        finally:
            self._acquiring.release()
        if self._started():
            await settled(lambda: not self.alive(), "the public worker survived its kill")
        # The reader adds a handle for each core it hears of, so it ends
        # before the cores are checked. A killed worker closes the core's
        # stdin, so the core ends on its own.
        await settled(lambda: not self._reader.is_alive(), "the worker's reports never ended")
        await settled(lambda: not self.core_alive(), "the public case's core outlived its teardown")
        # Only what is confirmed ended is closed; anything else is reported above.
        for core in self.cores:
            if holds(core.exited, f"checking core {core.pid}"):
                self._close(f"core {core.pid}", core.close, problems)
        if self._started() and holds(lambda: not self.alive(), "checking the public worker"):
            self._close("worker", self._process.close, problems)
            self._closed = True
        if holds(lambda: not self._reader.is_alive(), "checking the reader"):
            self._close("reports", self._reports.close, problems)
        self._ended = self.problems + problems, error
        return self._ended

    @staticmethod
    async def _take(lock: threading.Lock, bound: float) -> bool:
        """Acquire `lock` within `bound` without blocking the loop; True once held."""
        return await wait_until(lambda: lock.acquire(blocking=False), bound)

    @staticmethod
    def _close(name: str, close, problems: list[str]) -> None:
        try:
            close()
        except (OSError, ValueError) as failure:
            problems.append(f"closing the {name} handle failed: {failure!r}")


class _PublicCase(_CoreCase):
    """Runs one public operation through `Client`, with fake-core as the deployment's core."""

    async def check_public_session(self, case: dict) -> None:
        """Drive a session against the scripted core and check its handshake and events."""
        control, expect = case.get("control", {}), case["expect"]
        scenario = case["core"]["scenario"]
        if "script" in case:  # such a case reaches its session, so the core is asked first
            scenario = allowing(scenario, "session-synthetic")
        binary = self.install_scenario(scenario)
        fake = case.get("fake", {})
        executables = {provider: install_fake(self.root, provider, spec) for provider, spec in fake.items()}
        executables.update({provider: self.root / "absent.exe" for provider in PROVIDERS if provider not in executables})
        trace = RunnerTrace(self.root, control)

        def start(core, operation, sink, **options):
            return self.start(core, operation, sink, trace=trace, **options)

        # The credit follows the pace of the reader, so the fake core, which reads
        # line by line, gets none.
        with patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(binary)}), patch.object(
            _session_api, "CoreTransport", start,
        ), patch.object(_session_api._ReceiptDispatcher, "acknowledge", lambda *_: None):
            client = Client(executables=executables)
            request = session_request(self.root, case["request"])
            if "script" in case:
                checked = {key: expect[key] for key in ("result", "events") if key in expect}
                script = SessionScript(self, {**case, "expect": checked})
                await script.drive(client, request, session_ref="session-synthetic")
                terminal = script.events[-1]
            else:
                async with asyncio.timeout(REAP_BOUND):
                    session = await client.open_session(request)
                    terminal, = [event async for event in session.events()]
        if release := control.get("touch_after_result"):
            (self.root / release).touch()
        self.assertIsInstance(terminal, SessionFinished)
        self.assertTrue(subset(dataclasses.asdict(terminal.result), expect["result"], {}), terminal.result)
        entries = self.observed()
        self.assert_core(expect.get("core", {}), trace, entries)
        if any(step.get("check_frame") for step in case["core"]["scenario"]["steps"]):
            checked, = [entry for entry in entries if entry["event"] == "frame_checked"]
            self.assertTrue(checked["valid"], checked["errors"])
        self.assert_first_write(expect.get("sdk_first_write"), trace)
        if expect.get("provider_launched") is False:
            for provider in fake:
                self.assertEqual(launches(self.root, provider), [], provider)

    async def run_public(
        self, request: RunRequest, scenario: dict, control: dict, bound: float, **options,
    ):
        """Return the run ID, events and result within `bound` after worker startup."""
        worker = await self.start_public(request, scenario, control, **options)
        kind, value = await worker.receive("case", "failed", bound=bound)
        if kind == "failed":
            raise AssertionError(f"the public case failed in its worker:\n{value}")
        run_id, events, result = value
        return types.SimpleNamespace(run_id=run_id), events, result

    async def start_public(
        self,
        request: RunRequest,
        scenario: dict,
        control: dict,
        fault: str | None = None,
        worker_type: type[PublicWorker] = PublicWorker,
        **options,
    ) -> PublicWorker:
        """Register teardown before starting the worker, then wait for it to serve."""
        spec = {
            "core": str(self.expect_scenario(scenario)),
            "fake_core": str(self.fake_core),
            "root": str(self.root),
            "request": request,
            "scenario": scenario,
            "control": control,
            "fault": fault,
            **options,
        }
        self.worker = worker_type(spec)
        self.addAsyncCleanup(self.abandon, self.worker)
        self.worker.start()
        await self.worker.receive("started", bound=WORKER_START_BOUND)
        return self.worker

    async def abandon(self, worker: PublicWorker, bound: float = CLOSE_BOUND) -> None:
        """End the worker and its core within `bound`, then fail on what went wrong."""
        problems, error = await worker.end(bound)
        self.assertEqual(problems, [])
        self.assertIsNone(error, "the public worker's loop failed to shut down")
        await self.wait_for_holders()


class _PublicRunCase(_PublicCase):
    """Every public case through `Client`, with fake-core as the deployment's core."""

    async def check(self, case: dict, **worker_options) -> None:
        control, expect, spec = case.get("control", {}), case["expect"], case["request"]
        if case["operation"] == "session":
            await self.check_public_session(case)
            return
        request = RunRequest(
            spec["provider"],
            self.root,
            Prompt.text(spec["prompt"]["text"]),
            deadline_seconds=spec.get("deadline_seconds", RUN_DEADLINE),
            **opt_in_fields(spec),
        )
        bound = request.deadline_seconds + _core_transport.WATCHDOG_SECONDS + SLACK
        session, events, result = await self.run_public(
            request, case["core"]["scenario"], control, bound, **worker_options,
        )
        self.observed()
        self.assert_stream(session, request, events, result)
        self.assert_result(expect["result"], result)
        self.assert_events(expect["events"], events)
        if "truncation" in expect:
            self.assert_truncation(expect["truncation"], events)

    def assert_truncation(self, expect: dict, events: list[RunEvent]) -> None:
        """One `stream_truncated`, right before `finished`, after the retained live events."""
        markers = [index for index, event in enumerate(events) if event.activity == "stream_truncated"]
        self.assertEqual(markers, [len(events) - 2], "one marker, right before finished")
        self.assertEqual(markers[0], expect["live_events"], "live events before the marker")



class PublicConformanceTest(_PublicRunCase):
    """JSON fixtures are routed here by scope."""


class PublicFixtureTest(_PublicRunCase):
    """The public runner's own bounds and teardown."""

    async def test_exact_run_preserves_wire_and_result(self):
        for expected in (PAYLOAD, MUTATED):
            with self.subTest(expected=expected):
                async with self.case_directory() as root:
                    case = exact_run_case(expected)
                    case["expect"]["events"] = {"kinds": ["finished"]}
                    if expected == PAYLOAD:
                        await self.check(case)
                    else:
                        with self.assertRaisesRegex(AssertionError, "structured_output exact values"):
                            await self.check(case)
                    assert_exact_request(self, self.observed())

    async def test_exact_vectors_on_the_public_terminal_path(self):
        vectors = exact_vectors()
        for accepted in ("accept", "reject"):
            entries = vectors[accepted]
            for vector in entries:
                with self.subTest(vector=vector["name"]), tempfile.TemporaryDirectory(dir=self.root) as directory:
                    case = exact_run_case(vector.get("equal"))
                    step = case["core"]["scenario"]["steps"][-1]
                    step["emit_raw"] = step["emit_raw"].replace(PAYLOAD, vector["input"])
                    case["expect"]["events"] = {"kinds": ["finished"]}
                    if accepted == "reject":
                        case["expect"]["result"].update(status="failed", error={"code": "core_error"})
                    else:
                        case["request"]["output_schema_json"] = vector["input"]
                    with patch.object(self, "root", Path(directory)):
                        await self.check(case)
                        await self.abandon(self.worker)

    async def test_structured_output_survives_queue_overflow(self):
        case = exact_run_case(PAYLOAD)
        core = case["core"]["scenario"]["steps"]
        core[-1:-1] = [
            {"emit": {"type": "event", "run_id": "{run_id}", "provider": "codex",
                      "sequence": sequence, "kind": "activity", "activity": "working"}}
            for sequence in range(1, 150)
        ]
        core[-1]["emit_raw"] = core[-1]["emit_raw"][:-1] + ',"truncated":true}'
        case["control"] = {"consume": "after_result"}
        case["expect"]["events"] = {"tail": [
            {"kind": "activity", "activity": "stream_truncated"}, {"kind": "finished"}
        ]}
        case["expect"]["truncation"] = {"live_events": 128}
        await self.check(case)

    async def test_explicit_d_preserves_result_after_queue_overflow(self):
        case = {
            "operation": "run", "requires": ["answer_deltas"],
            "request": {"provider": "claude", "prompt": {"text": "Synthetic."}, "answer_deltas": True},
            "core": {"scenario": {"stdin": "on_demand", "steps": [
                {"emit": {"type": "hello", "protocol": 1, "core_version": "0.6.0", "features": CURRENT}},
                {"read_stdin": {"lines": 1}},
                *[{"emit": {"type": "event", "run_id": "{run_id}", "provider": "claude",
                            "sequence": sequence, "kind": "answer_delta", "text": "."}}
                  for sequence in range(1, 301)],
                {"emit": {"type": "event", "run_id": "{run_id}", "provider": "claude",
                          "sequence": 301, "kind": "answer_snapshot", "text": "Done."}},
                {"emit": {"type": "finished", "truncated": True, "result": {
                    "run_id": "{run_id}", "provider": "claude", "status": "succeeded", "text": "Done.", "error": None}}},
            ]}},
            "control": {"consume": "after_result"},
            "expect": {"result": {"status": "succeeded", "text": "Done.", "error": None},
                       "events": {"tail": [{"kind": "activity", "activity": "stream_truncated"}, {"kind": "finished"}]},
                       "truncation": {"live_events": 128}},
        }
        await self.check(case)

    SCENARIO = {
        "stdin": "on_demand",
        "steps": [
            HELLO,
            {"read_stdin": {"lines": 1}},
            {"emit": {"type": "finished", "result": READY}},
            {"wait_for_file": "release", "timeout_ms": 20000},
        ],
    }

    def request(self) -> RunRequest:
        self.addCleanup((self.root / "release").touch)
        return RunRequest("codex", self.root, Prompt.text("Synthetic."), deadline_seconds=RUN_DEADLINE)

    async def fail_within(self, bound: float, fault: str, control: dict, **worker_options) -> None:
        """The faulty case times out within its bound while its core is confirmed alive."""
        worker = await self.start_public(self.request(), self.SCENARIO, control, fault=fault, **worker_options)
        # A worker can report startup before the core is spawned or its handle is held.
        kind, value = await worker.receive("case", "failed", "core", bound=WORKER_START_BOUND)
        self.assertEqual(kind, "core", f"the case ended before reporting its core: {value}")
        started = time.monotonic()
        with self.assertRaises(TimeoutError):
            await worker.receive("case", "failed", bound=bound)
        elapsed = time.monotonic() - started
        self.assertLess(elapsed, bound + SLACK, "the bound did not cover the context exit")
        self.assertTrue(self.worker.cores, "no core was launched")
        self.assertTrue(self.worker.core_alive(), "the core ended before the teardown")

    async def test_case_timeout_starts_after_core_adoption(self):
        adopting = threading.Event()
        release = threading.Event()

        class DelayedAdoption(PublicWorker):
            def _hold(self, pid):
                adopting.set()
                if not release.wait(WORKER_START_BOUND):
                    raise TimeoutError("the test never released core adoption")
                return super()._hold(pid)

            async def receive(self, *kinds, bound):
                if "core" in kinds:
                    if not await wait_until(adopting.is_set, bound):
                        raise TimeoutError("the reader never attempted core adoption")
                    release.set()
                return await super().receive(*kinds, bound=bound)

        try:
            # With no result budget, the old helper timed out while adoption was still blocked.
            await self.fail_within(0.0, "never_publish", {}, worker_type=DelayedAdoption)
        finally:
            release.set()

    async def test_session_handshake_without_a_provider_fixture(self):
        _, _, original = next(entry for entry in CASES["public"] if entry[2]["operation"] == "session")
        case = {key: value for key, value in original.items() if key != "fake"}
        case["expect"] = {key: value for key, value in original["expect"].items() if key != "provider_launched"}
        [problems] = schema_problems([case])
        self.assertEqual(admission_problems(case, problems), [])
        await self.check_public_session(case)

    async def test_public_worker_preserves_run_opt_ins(self):
        request = dataclasses.replace(self.request(), session="persistent")
        scenario = {
            "stdin": "on_demand",
            "steps": [
                {"emit": {**HELLO["emit"], "features": CURRENT}},
                {"read_stdin": {"lines": 1}},
                {"emit": {"type": "finished", "result": READY}},
            ],
        }
        session, events, result = await self.run_public(request, scenario, {}, RUN_DEADLINE)
        self.assert_stream(session, request, events, result)
        wire = b"".join(bytes.fromhex(entry["hex"]) for entry in self.observed() if entry["event"] == "read")
        self.assertEqual(strict_json(wire.splitlines(keepends=True)[-1])["session"], "persistent")

    async def test_a_session_that_never_settles_fails_within_the_bound_and_is_torn_down(self):
        # The regression: the transport settles, the session never publishes.
        await self.fail_within(3.0, "never_publish", {"consume": "after_result"})
        await self.abandon(self.worker)
        self.assertFalse(self.worker.alive(), "the worker is still running")
        self.assertFalse(self.worker.core_alive(), "the case's core is still running")

    async def test_a_case_task_that_absorbs_cancellation_is_killed_with_its_core(self):
        await self.fail_within(3.0, "absorb_cancel", {})
        started = time.monotonic()
        problems, error = await self.worker.end(1.0)
        self.assertLess(time.monotonic() - started, 1.0 + 2 * SLACK, "the teardown waited on the task")
        self.assertEqual(problems, ["the public case's task absorbed every cancellation"])
        self.assertIsNone(error)
        self.assertFalse(self.worker.alive(), "the worker survived its teardown")
        self.assertFalse(self.worker.core_alive(), "the core outlived its worker")
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_worker_that_loses_the_test_exits_with_its_core(self):
        await self.fail_within(3.0, "absorb_cancel", {})
        self.worker._commands.close()  # as when the test runner dies
        self.assertTrue(await wait_until(lambda: not self.worker.alive(), CLOSE_BOUND), "the worker outlived the test")
        self.assertTrue(await wait_until(lambda: not self.worker.core_alive(), CLOSE_BOUND), "the core outlived the test")
        problems, error = await self.worker.end(CLOSE_BOUND)
        self.assertEqual([problem.split(" with exit code")[0] for problem in problems], ["the public worker ended"])
        self.assertIsNone(error)
        self.worker._ended = [], None  # reported above; the registered teardown passes

    def assert_failed_launch(self, result) -> None:
        """The worker failed the launch, which the session reports as its own failure."""
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"), result.error.message)

    async def test_a_launch_held_under_another_pid_fails_and_its_core_is_killed(self):
        class WrongPid(PublicWorker):
            reserved = None

            def _send(self, kind, value=None):
                if kind != "held":
                    return super()._send(kind, value)
                super()._send(kind, value + 1)
                threading.Thread(target=self._answer_late, args=(value,), daemon=True).start()

            def _answer_late(self, pid):
                # Once the worker gave up and killed the core, its PID must
                # stay reserved (unreaped) until this answer arrives.
                gave_up = f"the worker gave up waiting for the test to hold core {pid}"
                deadline = time.monotonic() + CLOSE_BOUND
                while time.monotonic() < deadline and not (gave_up in self.problems and self.cores[0].exited()):
                    time.sleep(0.01)
                if os.name != "nt":
                    try:
                        os.kill(pid, 0)  # succeeds for an unreaped child only
                        self.reserved = True
                    except ProcessLookupError:
                        self.reserved = False
                super()._send("held", pid)

        _, _, result = await self.run_public(self.request(), self.SCENARIO, {}, 5.0, worker_type=WrongPid, hold_bound=0.5)
        self.assert_failed_launch(result)
        self.assertTrue(self.worker.cores, "no core was launched")
        self.assertTrue(await wait_until(lambda: not self.worker.core_alive(), CLOSE_BOUND), "the core outlived its launch")
        if os.name != "nt":
            self.assertTrue(self.worker.reserved, "the worker reaped the core before the test answered")
        problems, error = await self.worker.end(CLOSE_BOUND)
        pid = self.worker.cores[0].pid
        self.assertEqual(problems, [f"the worker gave up waiting for the test to hold core {pid}"])
        self.assertIsNone(error)
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_core_the_test_cannot_hold_fails_its_launch_at_once(self):
        class Refusing(PublicWorker):
            refused_at = None

            def _hold(self, pid):  # as macOS answers for an exited, unreaped child
                self.refused_at = time.monotonic()
                raise ProcessLookupError(errno.ESRCH, "No such process")

        _, _, result = await self.run_public(self.request(), self.SCENARIO, {}, 5.0, worker_type=Refusing)
        self.assert_failed_launch(result)
        self.assertIsNotNone(self.worker.refused_at, "no core was reported")
        self.assertLess(time.monotonic() - self.worker.refused_at, _public_worker.HOLD_BOUND, "the launch waited for its bound")
        problems, error = await self.worker.end(CLOSE_BOUND)
        self.assertEqual(len(problems), 1, problems)
        self.assertRegex(problems[0], r"^the test could not hold core \d+: ")
        self.assertIsNone(error)
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_worker_that_loses_the_test_during_a_launch_exits_with_its_core(self):
        class Lost(PublicWorker):
            def _send(self, kind, value=None):
                if kind == "held":
                    self._commands.close()  # as when the test runner dies before answering
                super()._send(kind, value)

        # A core that never reads stdin outlives its worker unless killed.
        deaf = {"stdin": "on_demand", "steps": [HELLO, {"wait_for_file": "release", "timeout_ms": 20000}]}
        with self.assertRaises(AssertionError):  # the worker ended
            await self.run_public(self.request(), deaf, {}, 5.0, worker_type=Lost)
        self.assertTrue(self.worker.cores, "no core was launched")
        self.assertTrue(await wait_until(lambda: not self.worker.alive(), CLOSE_BOUND), "the worker outlived the test")
        self.assertTrue(await wait_until(lambda: not self.worker.core_alive(), CLOSE_BOUND), "the core outlived the test")
        problems, error = await self.worker.end(CLOSE_BOUND)
        self.assertEqual([problem.split(" with exit code")[0] for problem in problems], ["the public worker ended"])
        self.assertIsNone(error)
        self.worker._ended = [], None  # reported above; the registered teardown passes

    @unittest.skipIf(os.name == "nt", "Windows reaps no core: its kill goes through the process handle")
    async def test_a_worker_reaping_a_refused_core_exits_on_eof_without_signalling_it(self):
        class RefusingThenLost(PublicWorker):
            def _hold(self, pid):
                raise ProcessLookupError(errno.ESRCH, "No such process")

            def _read(self):
                while True:
                    try:
                        kind, value = self._reports.recv()
                    except (EOFError, OSError):
                        break
                    if kind == "core":
                        self._send(self._adopt(value), value)
                    elif kind == "reaping":
                        self._commands.close()  # while the worker reaps the core it refused
                    self._inbox.put((kind, value))
                self._inbox.put(("gone", None))

        try:
            await self.run_public(
                self.request(), self.SCENARIO, {}, 5.0, fault="slow_reap", worker_type=RefusingThenLost
            )
        except AssertionError:
            pass  # the worker ended before it reported the failed launch; either order is fine
        self.assertTrue(await wait_until(lambda: not self.worker.alive(), CLOSE_BOUND), "the worker outlived the test")
        self.assertIn("reaping", self.worker._messages, "the fault never reaped the core")
        self.assertNotIn("signalled_reaped", self.worker._messages, "the worker signalled a reaped PID")
        problems, error = await self.worker.end(CLOSE_BOUND)
        self.assertEqual(len(problems), 2, problems)
        self.assertRegex(problems[0], r"^the test could not hold core \d+: ")
        self.assertEqual(problems[1].split(" with exit code")[0], "the public worker ended")
        self.assertIsNone(error)
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_core_reported_while_the_worker_ends_is_checked(self):
        late = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        self.addCleanup(late.wait)
        self.addCleanup(late.kill)
        checked = threading.Event()

        class LateReport(PublicWorker):
            def _read(self):
                super()._read()
                # A report the teardown hears of only once it read the cores'
                # liveness; waiting for this reader first, it must not pass.
                checked.wait(CLOSE_BOUND)
                self._adopt(late.pid)

            def core_alive(self):
                alive = super().core_alive()
                checked.set()
                return alive

        await self.run_public(self.request(), self.SCENARIO, {}, 5.0, worker_type=LateReport)
        problems, error = await self.worker.end(1.0)
        self.assertEqual(problems, ["the worker's reports never ended"])
        self.assertIsNone(error)
        self.assertTrue(await wait_until(lambda: not self.worker._reader.is_alive(), CLOSE_BOUND))
        self.assertEqual(len(self.worker.cores), 1, "the late core was adopted after the teardown")
        self.worker._reports.close()
        self.worker._ended = [], None  # reported above; the registered teardown passes

    @unittest.skipIf(os.name == "nt", "os.kill(pid, 0) is no liveness probe on Windows")
    async def test_the_teardown_frees_no_pid_while_the_reader_opens_its_handle(self):
        killing = threading.Event()
        bound = 2.0

        class SlowHold(PublicWorker):
            reserved = None

            def _hold(self, pid):
                # The old teardown ended the worker meanwhile (EOF, as its kill
                # is refused), which kills the core and frees its PID before
                # the reader could open it. The new one never releases the
                # worker before this returns, however late it is.
                killing.wait(6 * bound)
                gone_by = time.monotonic() + 1.0
                self.reserved = True
                while time.monotonic() < gone_by:
                    try:
                        os.kill(pid, 0)
                    except ProcessLookupError:
                        self.reserved = False
                        break
                    time.sleep(0.01)
                return super()._hold(pid)

        with self.assertRaises(TimeoutError):  # the worker waits for the acknowledgment
            await self.run_public(self.request(), self.SCENARIO, {}, 1.0, fault="absorb_cancel", worker_type=SlowHold)
        refused = OSError(errno.EPERM, "Operation not permitted")

        def refused_kill():
            killing.set()
            raise refused

        with patch.object(self.worker._process, "kill", refused_kill):
            await self.worker.end(bound)  # waits for the reader at most `bound`
            self.assertTrue(await wait_until(lambda: self.worker.reserved is not None, 8 * bound), "the reader never ran")
            problems, error = await self.worker.end(bound)
        self.assertTrue(self.worker.reserved, "the core's PID was freed while the reader opened it")
        self.assertIn(f"killing the public worker failed: {refused!r}", problems)
        self.assertIsNone(error)
        self.assertFalse(self.worker.alive(), "the worker outlived the end of its commands")
        self.assertFalse(self.worker.core_alive(), "the core outlived its worker")
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_teardown_the_reader_holds_up_carries_on_when_called_again(self):
        writing = threading.Event()

        class Commands:
            """The commands connection, with an acknowledgment written only once released."""

            def __init__(self, connection):
                self.connection = connection

            @property
            def closed(self):
                return self.connection.closed

            def send(self, message):
                if message[0] == "held":
                    writing.wait(CLOSE_BOUND)
                return self.connection.send(message)

            def close(self):
                self.connection.close()

        class SlowAnswer(PublicWorker):
            def __init__(self, spec):
                super().__init__(spec)
                self._commands = Commands(self._commands)

        with self.assertRaises(TimeoutError):  # the worker waits for the acknowledgment
            await self.run_public(self.request(), self.SCENARIO, {}, 1.0, fault="absorb_cancel", worker_type=SlowAnswer)
        refused = OSError(errno.EPERM, "Operation not permitted")
        with patch.object(self.worker._process, "kill", side_effect=refused):
            problems, _ = await self.worker.end(1.0)
        self.assertIn(f"killing the public worker failed: {refused!r}", problems)
        self.assertIn("the reader kept the commands from closing", problems)
        self.assertTrue(self.worker.alive(), "the worker ended although nothing released it")
        writing.set()  # the reader finishes its answer; the teardown can go on
        problems, error = await self.worker.end(2.0)
        self.assertEqual(problems, ["the public case's task absorbed every cancellation"])
        self.assertIsNone(error)
        self.assertFalse(self.worker.alive() or self.worker.core_alive(), "the teardown left a process running")
        self.assertTrue(self.worker._commands.closed and self.worker._reports.closed, "a connection stayed open")
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_the_commands_close_only_after_the_reader_wrote_its_answer(self):
        stopping, killed, closing = threading.Event(), threading.Event(), threading.Event()
        overlaps: list[str] = []

        class Commands:
            """The commands connection, with an acknowledgment that is slow to write."""

            def __init__(self, connection):
                self.connection, self.writing = connection, False

            @property
            def closed(self):
                return self.connection.closed

            def send(self, message):
                self.writing = True
                try:
                    if message[0] == "stop":
                        stopping.set()
                    elif message[0] == "held":
                        killed.wait(CLOSE_BOUND)  # still writing when the teardown kills
                        closing.wait(1.0)
                    return self.connection.send(message)
                finally:
                    self.writing = False

            def close(self):
                closing.set()
                if self.writing:
                    overlaps.append("the commands closed while the reader wrote to them")
                self.connection.close()

        class SlowAnswer(PublicWorker):
            def __init__(self, spec):
                super().__init__(spec)
                self._commands = Commands(self._commands)

            def _send(self, kind, value=None):
                if kind == "held":
                    stopping.wait(CLOSE_BOUND)  # the acknowledgment comes once the teardown began
                super()._send(kind, value)

        with self.assertRaises(TimeoutError):  # the worker waits for the acknowledgment
            await self.run_public(self.request(), self.SCENARIO, {}, 1.0, worker_type=SlowAnswer)
        kill = self.worker._process.kill

        def traced_kill():
            kill()
            killed.set()

        with patch.object(self.worker._process, "kill", traced_kill):
            problems, error = await self.worker.end(3.0)
        self.assertEqual(overlaps, [])
        self.assertEqual(problems, ["the public case's task absorbed every cancellation"])
        self.assertIsNone(error)
        self.assertTrue(self.worker._commands.closed and self.worker._reports.closed, "a connection stayed open")
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_an_exit_status_the_os_refuses_still_closes_the_connections(self):
        class HeldLaunch(PublicWorker):
            def _send(self, kind, value=None):
                # The reader reports the adopted core while the worker still awaits its answer.
                if kind != "held":
                    super()._send(kind, value)

        worker = await self.start_public(self.request(), self.SCENARIO, {}, worker_type=HeldLaunch, hold_bound=None)
        await worker.receive("core", bound=WORKER_START_BOUND)
        with self.assertRaises(TimeoutError):
            await worker.receive("case", "failed", bound=0.0)
        self.assertTrue(worker.core_alive(), "the core ended before the teardown")
        worker._commands.close()  # the worker exits on EOF, without reporting "closed"
        self.assertTrue(await wait_until(lambda: not worker.alive(), CLOSE_BOUND), "the worker outlived the test")
        await worker.receive("gone", bound=CLOSE_BOUND)
        refused = ValueError("process object is closed")
        exitcode = PropertyMock(side_effect=refused)
        with patch.object(type(worker._process), "exitcode", new_callable=lambda: exitcode):
            problems, error = await worker.end(CLOSE_BOUND)
        self.assertEqual(problems, [f"the public worker ended with exit code unknown ({refused!r})"])
        self.assertIsNone(error)
        self.assertTrue(worker._commands.closed and worker._reports.closed, "a connection stayed open")
        worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_worker_kill_the_os_refuses_ends_by_eof_and_closes_the_connections(self):
        await self.fail_within(3.0, "absorb_cancel", {})
        refused = OSError(errno.EPERM, "Operation not permitted")
        with patch.object(self.worker._process, "kill", side_effect=refused):
            problems, error = await self.worker.end(1.0)
        self.assertEqual(
            problems,
            ["the public case's task absorbed every cancellation", f"killing the public worker failed: {refused!r}"],
        )
        self.assertIsNone(error)
        self.assertFalse(self.worker.alive(), "the worker outlived the end of its commands")
        self.assertFalse(self.worker.core_alive(), "the core outlived its worker")
        self.assertTrue(self.worker._commands.closed and self.worker._reports.closed, "a connection stayed open")
        self.worker._ended = [], None  # reported above; the registered teardown passes

    async def test_teardown_probes_the_os_refuses_still_close_everything(self):
        await self.run_public(self.request(), self.SCENARIO, {}, 5.0)
        worker, core = self.worker, self.worker.cores[0]
        probe_failure, check_failure = OSError(errno.EIO, "probe failed"), ValueError("handle is closed")
        alive, exited = worker.alive, core.exited
        failing = {"alive": True, "exited": True}

        def first_fails(name, real, failure):
            def probe():
                if failing[name]:
                    failing[name] = False
                    raise failure
                return real()

            return probe

        with (
            patch.object(worker, "alive", first_fails("alive", alive, probe_failure)),
            patch.object(core, "exited", first_fails("exited", exited, check_failure)),
        ):
            problems, error = await worker.end(CLOSE_BOUND)
        self.assertEqual(
            problems,
            [
                f"the public worker did not stop: {probe_failure!r}",
                f"the public case's core outlived its teardown: {check_failure!r}",
            ],
        )
        self.assertIsNone(error)
        self.assertTrue(worker._closed, "the worker handle stayed open")
        self.assertTrue(worker._commands.closed and worker._reports.closed, "a connection stayed open")
        worker._ended = [], None  # reported above; the registered teardown passes

    async def test_a_teardown_waits_for_a_handle_being_opened_and_carries_on_when_called_again(self):
        holding, release = threading.Event(), threading.Event()

        class Stalled(PublicWorker):
            def _hold(self, pid):
                holding.set()
                release.wait()
                return super()._hold(pid)

        try:
            worker = await self.start_public(self.request(), self.SCENARIO, {}, worker_type=Stalled, hold_bound=None)
            self.assertTrue(await wait_until(holding.is_set, WORKER_START_BOUND), "the reader never opened a handle")
            with self.assertRaises(TimeoutError):
                await worker.receive("case", "failed", bound=0.0)
            problems, _ = await worker.end(0.0)
            self.assertIn("the reader never finished opening a core's handle", problems)
            self.assertTrue(worker.alive(), "the worker was released while the reader opened a handle")
        finally:
            release.set()
        problems, error = await worker.end(CLOSE_BOUND)
        self.assertEqual(problems, [])
        self.assertIsNone(error)
        self.assertEqual(len(worker.cores), 1, "the core's handle was not adopted")
        self.assertFalse(worker.alive() or worker.core_alive(), "the teardown left a process running")
        self.assertTrue(worker._commands.closed and worker._reports.closed, "a connection stayed open")

    async def test_a_worker_whose_start_fails_is_still_torn_down(self):
        with patch.object(threading.Thread, "start", side_effect=RuntimeError("can't start new thread")):
            with self.assertRaises(RuntimeError):
                await self.run_public(self.request(), self.SCENARIO, {}, 5.0)
        self.assertFalse(self.worker.alive(), "the worker started without its reader")
        problems, error = await self.worker.end(CLOSE_BOUND)
        self.assertEqual(problems, [])
        self.assertIsNone(error)
        self.assertTrue(self.worker._commands.closed and self.worker._reports.closed, "a connection stayed open")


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
                # Absolute on every platform, so it reaches the frame as given.
                return os.path.join(os.path.abspath(os.sep), "opt", f"codex-{Changing.calls}")

        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"lines": 1}}, {"emit": {"type": "finished", "result": READY}}]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id, executable=Changing()), trace=trace)
        await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(Changing.calls, 1)
        executable = json.loads(trace.writes()[0])["executable"]
        self.assertEqual(executable, [os.path.join(os.path.abspath(os.sep), "opt", "codex-1")])

    async def crossing(self, steps, *, watchdog, past, first_line=False):
        """Run `steps` while validation of one line blocks the loop `past` the deadline.

        The blocked line is the first one, or else `finished`; the deadline
        and watchdog timers stay queued behind it.
        """
        run_id, core = self.scenario([*steps, {"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        transport = self.start(
            core,
            self.run_operation(run_id),
            releases=["release"],
            watchdog_seconds=watchdog,
            trace=trace,
        )
        blocked = []

        async def slow_validation(line):
            if not blocked and (first_line or is_finished(line)):
                blocked.append(line)
                self.arm_deadline(transport, EPSILON)
                time.sleep(max(0.0, transport._facts.deadline + past - transport._loop.time()))

        trace.frame = slow_validation
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertTrue(blocked, "no line was blocked")
        return finished.result, trace

    async def test_finished_validated_past_deadline_and_watchdog_expires(self):
        # Both timers are still queued when the frame is accepted.
        result, trace = await self.crossing(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"emit": {"type": "finished", "result": READY}}],
            watchdog=1,
            past=1.1,
        )
        self.assertEqual(result.error.code, "core_error")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        armed = trace.first("armed")
        self.assertEqual((armed[2]["by"], armed[2]["at"]), ("deadline", trace.first("deadline")[2]["at"]))

    async def test_finished_validated_past_the_deadline_alone_succeeds(self):
        result, trace = await self.crossing(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"emit": {"type": "finished", "result": READY}}],
            watchdog=30,
            past=0.2,
        )
        self.assertEqual(result.status, "succeeded")
        self.assertEqual(trace.first("armed")[2]["by"], "deadline")

    async def assert_hello_times_out(self, hello: dict) -> None:
        result, trace = await self.crossing([hello], watchdog=30, past=0.2, first_line=True)
        self.assertEqual(result.error.code, "timeout")
        self.assertEqual(trace.writes(), [], "the SDK wrote after the deadline")

    async def test_a_valid_hello_validated_past_the_deadline_times_out(self):
        await self.assert_hello_times_out(HELLO)

    async def test_a_malformed_hello_validated_past_the_deadline_times_out(self):
        await self.assert_hello_times_out({"emit": {"type": "hello", "protocol": 2, "core_version": "0.4.0"}})

    async def test_hello_deadline_fixture_reaches_validation_after_a_slow_start(self):
        start = _core_transport.CoreTransport.__init__

        def after_startup_delay(transport, *args, **kwargs):
            start(transport, *args, **kwargs)
            # Model time spent getting a fake core to its first line.
            transport._started -= 3.1

        with patch.object(_core_transport.CoreTransport, "__init__", after_startup_delay):
            await self.assert_hello_times_out(HELLO)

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
            (finished.result.error.code, finished.result.error.message), ("core_error", _decision._INTERNAL)
        )

    async def test_a_cancelled_lifecycle_cancels_the_run_and_stays_the_owner(self):
        cancelled = {**READY, "status": "cancelled", "text": None}
        cancelled["error"] = {"code": "cancelled", "message": "The run was cancelled."}
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"lines": 1}},
                {"touch": "ready"},
                {"read_stdin": {"lines": 1}},
                {"emit": {"type": "finished", "result": cancelled}},
            ]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id), trace=trace)
        self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
        transport._task.cancel()
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        # The core answered the cancel frame itself; nothing was killed.
        self.assertEqual(trace.writes()[1:], [CANCEL_FRAME])
        self.assertEqual((finished.result.error.code, trace.first("settle")[2]["at"]), ("cancelled", "finished"))
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual((trace.records_of("kill"), trace.first("exit")[2]["code"]), ([], 0))
        self.assertFalse(transport._task.cancelled(), "the lifecycle gave up its core")
        for fd in (0, 1, 2):
            self.assertTrue(transport._pipes[fd].is_closing(), fd)
        self.assertTrue(transport._exited.done())
        self.assertEqual(transport._open_pipes, set())
        # The session-side reference keeps no Popen, so no Windows process handle.
        self.assertIsNone(transport._process._popen, "the Popen outlived the exit")

    async def test_a_request_still_crossing_the_pipe_at_the_deadline_is_aborted(self):
        # The core takes one byte, then holds the rest of the write until abort.
        run_id, core = self.scenario([
            HELLO, {"read_stdin": {"bytes": 1}}, {"touch": "request-pending"},
            {"wait_for_file": "aborted", "timeout_ms": 20000}, {"read_stdin": {}},
        ])
        trace = RunnerTrace(self.root, {"touch_on_sdk_abort": "aborted"})
        request = RunRequest("codex", self.root, Prompt.text("x" * 1_000_000), deadline_seconds=RUN_DEADLINE)
        operation = _requests.RunOperation(run_id, request, str(self.root / "missing-codex"), tags_fit=None)
        transport = self.start(core, operation, releases=["aborted"], trace=trace)
        self.assertTrue(await wait_for_path(self.root / "request-pending", REAP_BOUND))
        self.assertTrue(transport._request_pending)
        started = self.arm_deadline(transport)
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual((finished.result.status, finished.result.error.code), ("timed_out", "timeout"))
        abort, deadline = trace.first("abort"), trace.first("deadline")
        self.assertIsNotNone(abort, "the pending request was never aborted")
        self.assertLess(deadline[0], abort[0])
        self.assertLessEqual(abort[1] - started, 1 + SLACK, "aborted long after the deadline")
        self.assertEqual(trace.first("settle")[2]["at"], "eof_and_exit")
        reads = b"".join(bytes.fromhex(entry["hex"]) for entry in self.observed() if entry["event"] == "read")
        self.assertEqual(len(trace.writes()), 1)
        self.assertTrue(len(reads) < len(trace.writes()[0]), "the whole request reached the core")

    @unittest.skipIf(os.name == "nt", "Windows kills the core at expiry")
    async def test_a_core_left_running_at_expiry_keeps_only_its_process_handle(self):
        import gc
        import weakref

        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"lines": 1}},
                {"emit": STARTED},
                {"touch": "ready"},
                {"wait_for_file": "release", "timeout_ms": 20000},
            ]
        )

        class Caller:
            def sink(self, value) -> None:
                pass

        caller = Caller()
        owner = weakref.ref(caller)
        trace = RunnerTrace(self.root, {})
        transport = self.start(
            core, self.run_operation(run_id), caller.sink, releases=["release"], watchdog_seconds=1, trace=trace
        )
        self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
        transport.cancel()  # the fake ignores the cancel, so the watchdog expires
        del caller
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertTrue(await wait_until(transport._task.done, CLOSE_BOUND), "the lifecycle kept waiting")
        self.assertNotIn(transport._task, _process._LIVE)
        for fd in (0, 1, 2):
            self.assertTrue(transport._pipes[fd].is_closing(), fd)
        self.assertIsNone(transport._process.returncode, "the SDK ended the core")
        self.assertEqual(trace.records_of("kill"), [])
        self.assertIsNone(transport._operation)
        gc.collect()
        self.assertIsNone(owner(), "the caller's state outlived the expiry")
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(transport._open_pipes, set())
        self.assertIsNotNone(transport._process.returncode)

    async def refused_kill(self, steps, *, expire=False, cancel=False):
        """Fail a handshake while the OS refuses every kill; return the result and trace."""
        run_id, core = self.scenario([*steps, {"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        with patch.object(_process._CoreProcess, "kill", side_effect=PermissionError):
            transport = self.start(
                core,
                self.run_operation(run_id),
                releases=["release"],
                watchdog_seconds=1,
                trace=trace,
            )
            if cancel:
                self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
                transport.cancel()
            if expire:
                running = await wait_until(lambda: transport._facts.process == "running", REAP_BOUND)
                self.assertTrue(running, "the core never attached")
                self.arm_deadline(transport)
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertIsNotNone(trace.first("kill_failed"))
        self.assertEqual(trace.first("armed")[2]["by"], "terminate")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        return finished.result

    async def test_a_kill_the_os_refuses_after_a_bad_hello_expires(self):
        result = await self.refused_kill([{"stdout": "[]\n"}])
        self.assertEqual(result.error.code, "core_error")

    async def test_a_kill_the_os_refuses_after_a_cancel_expires_as_a_core_error(self):
        result = await self.refused_kill([{"touch": "ready"}], cancel=True)
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))

    async def test_a_kill_the_os_refuses_after_the_deadline_expires_as_a_core_error(self):
        result = await self.refused_kill([], expire=True)
        self.assertEqual((result.status, result.error.code), ("failed", "core_error"))

    async def test_an_exit_before_hello_with_stdout_held_arms_the_watchdog(self):
        run_id, core = self.scenario(
            [
                {
                    "spawn": {
                        "hold_ms": 20000, "ready": "holder-ready", "release": "holder-release", "done": "holder-done"
                    }
                },
                {"wait_for_file": "holder-ready"},
            ]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(
            core, self.run_operation(run_id), releases=["holder-release"], watchdog_seconds=1, trace=trace
        )
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "core_error")
        armed, exit = trace.first("armed"), trace.first("exit")
        self.assertEqual(armed[2]["by"], "core_exit")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        self.assertGreaterEqual(trace.first("stdout_closed")[1], exit[1] + 1, "closed before expiry")
        (self.root / "holder-release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def assert_given_up_after_settling(self, trace: RunnerTrace, watchdog: float) -> None:
        """The watchdog outlived the settlement: at expiry stdout closed and, on Windows, the kill."""
        settle, expired = trace.first("settle"), trace.first("expired")
        self.assertIsNotNone(expired, "the watchdog stopped at the settlement")
        self.assertLess(settle[0], expired[0])
        self.assertGreaterEqual(expired[1], trace.instant(trace.first("armed")) + watchdog)
        if os.name == "nt":
            kill = trace.first("kill")
            self.assertTrue(kill is not None and kill[0] > expired[0], "Windows did not kill at expiry")
            self.assertTrue(await wait_until(trace.exited.is_set, REAP_BOUND), "the core was not killed")
            self.assertEqual(trace.first("exit")[2]["code"], KILLED)
        else:
            # POSIX never kills a live core; it still runs at its barrier.
            self.assertIsNone(trace.first("exit"))

    async def test_a_core_hung_after_finished_is_given_up_at_expiry(self):
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"bytes": 1}},
                {"emit": {"type": "finished", "result": READY}},
                {"wait_for_file": "release", "timeout_ms": 20000},
            ]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id), releases=["release"], watchdog_seconds=1, trace=trace)
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual((finished.result.status, finished.result.text), ("succeeded", "Ready."))
        self.assertTrue(await wait_until(lambda: trace.first("expired") is not None, CLOSE_BOUND), "never expired")
        closed = trace.first("stdout_closed")
        self.assertTrue(closed is not None and closed[0] > trace.first("expired")[0], "stdout stayed open")
        await self.assert_given_up_after_settling(trace, 1)
        self.assertIs(await transport.result(), finished, "expiry replaced the result")
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_failing_sink_with_a_core_that_ignores_eof_is_given_up_at_expiry(self):
        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"emit": STARTED}, {"wait_for_file": "release", "timeout_ms": 20000}]
        )
        trace = RunnerTrace(self.root, {})

        def sink(value):
            raise RuntimeError("the caller's sink failed")

        with self.assertLogs("agent_subprocess", "ERROR"):
            transport = self.start(
                core, self.run_operation(run_id), sink, releases=["release"], watchdog_seconds=1, trace=trace
            )
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.message, _decision._INTERNAL)
        self.assertTrue(await wait_until(lambda: trace.first("expired") is not None, CLOSE_BOUND), "never expired")
        await self.assert_given_up_after_settling(trace, 1)
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_core_exiting_while_its_pipes_attach_settles_without_the_watchdog(self):
        run_id, core = self.scenario([])  # no hello: the core exits at once
        trace = RunnerTrace(self.root, {})
        loop = asyncio.get_running_loop()
        connect, connected, stdout_closed = loop.connect_read_pipe, [], asyncio.Event()
        on_pipe_closed = _core_transport.CoreTransport._on_pipe_closed

        def observed(transport, fd):
            on_pipe_closed(transport, fd)
            if fd == 1:
                stdout_closed.set()

        async def late_stderr(factory, pipe):
            connected.append(pipe)
            if len(connected) == 2:  # stdout reached EOF before stderr attaches
                await asyncio.wait_for(stdout_closed.wait(), CLOSE_BOUND)
            return await connect(factory, pipe)

        with (
            patch.object(loop, "connect_read_pipe", late_stderr),
            patch.object(_core_transport.CoreTransport, "_on_pipe_closed", observed),
        ):
            transport = self.start(core, self.run_operation(run_id), trace=trace)
            finished = await asyncio.wait_for(transport.result(), CLOSE_BOUND)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(len(connected), 2)
        self.assertEqual((finished.result.error.code, trace.first("settle")[2]["at"]), ("core_error", "handshake"))

    async def test_a_launch_stalled_after_the_core_connected_is_bounded(self):
        # The core never says hello and ignores stdin EOF; only a kill ends it.
        run_id, core = self.scenario([{"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        launch = _core_transport.CoreTransport._open

        launches = []

        async def stalled(transport):
            launches.append(asyncio.current_task())
            await launch(transport)
            self.arm_deadline(transport)
            await asyncio.Event().wait()  # connected, but the launch never returns

        with patch.object(_core_transport.CoreTransport, "_open", stalled):
            transport = self.start(
                core,
                self.run_operation(run_id),
                releases=["release"],
                watchdog_seconds=3,
                trace=trace,
            )
            finished = await asyncio.wait_for(transport.result(), REAP_BOUND)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(finished.result.error.code, "timeout")
        kill, exit, settle = (trace.first(event) for event in ("kill", "exit", "settle"))
        self.assertTrue(kill[0] < exit[0] < settle[0], (kill, exit, settle))
        self.assertEqual(exit[2]["code"], KILLED)
        self.assertTrue(launches and launches[0].cancelled(), "the stalled launch was never given up")
        self.assertFalse(transport._task.cancelled(), "the lifecycle gave up the core")

    async def test_a_cancel_after_the_watchdog_ran_out_writes_nothing(self):
        run_id, core = self.scenario(
            [
                HELLO,
                {"read_stdin": {"lines": 1}},
                {"touch": "requested"},
                {"wait_for_file": "release", "timeout_ms": 20000},
            ]
        )
        trace = RunnerTrace(self.root, {})
        # The owner thread starts the process on a real clock. Give it the
        # same budget as the readiness check before advancing transport time.
        transport = self.start(
            core, self.run_operation(run_id, deadline=CLOSE_BOUND), releases=["release"], watchdog_seconds=1, trace=trace
        )
        clock = TransportClock(transport)
        with patch.object(transport, "_loop", clock):
            self.assertTrue(await wait_for_path(self.root / "requested", CLOSE_BOUND), "never requested")
            # Present cancel after the watchdog is due, before the queued deadline callback runs.
            deadline = transport._timer
            self.assertIsNotNone(deadline, "the deadline callback was never scheduled")
            self.assertEqual(deadline.when(), transport._facts.deadline)
            self.assertFalse(deadline.cancelled())
            clock.now = deadline.when() + 1.1
            transport.cancel()
            self.assertEqual(trace.records_of("cancel_write"), [], "cancel bytes after expiry")
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        self.assertEqual(trace.first("armed")[2]["by"], "deadline")

    async def same_tick(self, cancel_first: bool):
        """A malformed hello and a cancel observed on one clock tick, in either order."""
        run_id, core = self.scenario(
            [
                {"emit": {"type": "hello", "protocol": 2, "core_version": "0.4.0"}},
                {"wait_for_file": "release", "timeout_ms": 20000},
            ]
        )
        trace = RunnerTrace(self.root, {})
        loop = asyncio.get_running_loop()
        transport = self.start(core, self.run_operation(run_id), releases=["release"], trace=trace)

        async def on_one_tick(line):
            tick = loop.time()
            # A coarse clock for the observations only; timers and the test's
            # own timeout keep the running clock.
            transport._now = lambda: (tick, next(transport._observations))
            if cancel_first:
                transport.cancel()
            else:
                loop.call_soon(transport.cancel)  # right after the hello is rejected

        trace.frame = on_one_tick
        try:
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        finally:
            vars(transport).pop("_now", None)
        facts = transport._facts
        self.assertIsNotNone(facts.cancelled_at)
        if facts.handshake_error is not None:
            self.assertEqual(facts.cancelled_at[0], facts.handshake_error[0][0], "not one tick")
        return finished.result.error.code

    async def test_a_malformed_hello_then_a_cancel_on_one_tick_is_a_core_error(self):
        self.assertEqual(await self.same_tick(cancel_first=False), "core_error")

    async def test_a_cancel_then_a_malformed_hello_on_one_tick_is_cancelled(self):
        self.assertEqual(await self.same_tick(cancel_first=True), "cancelled")

    @unittest.skipIf(os.name == "nt", "the core here is a POSIX shell script")
    async def test_stdin_closed_by_the_core_still_arms_the_watchdog(self):
        hello = json.dumps(HELLO["emit"], separators=(",", ":"))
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


    async def test_a_lifecycle_cancelled_before_its_first_step_settles(self):
        run_id, core = self.scenario([HELLO, {"read_stdin": {}}])
        transport = self.start(core, self.run_operation(run_id))
        transport._task.cancel()
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "cancelled")
        self.assertIsNone(transport._process, "a core was started")
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_lifecycle_cancelled_before_hello_kills_and_reaps_the_core(self):
        # The fake ignores stdin EOF, so only the kill can end it.
        run_id, core = self.scenario([{"touch": "ready"}, {"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id), releases=["release"], trace=trace)
        self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
        # Cancelled inside the launch, `_open` would kill the core itself.
        started = await wait_until(lambda: transport._facts.process == "running", CLOSE_BOUND)
        self.assertTrue(started, "the launch never finished")
        transport._task.cancel()
        # closed() is its own future: the cancelled lifecycle does not end it early.
        await asyncio.wait_for(transport.closed(), REAP_BOUND)
        self.assertTrue(transport._exited.done() and not transport._open_pipes)
        finished = await transport.result()
        self.assertEqual(finished.result.error.code, "cancelled")
        kill, exit, settle = (trace.first(event) for event in ("kill", "exit", "settle"))
        self.assertTrue(kill[0] < exit[0] < settle[0], (kill, exit, settle))
        self.assertEqual(exit[2]["code"], KILLED)

    @unittest.skipIf(os.name == "nt", "the core here is a POSIX shell script")
    async def test_a_cancel_after_the_core_closed_stdin_arms_the_watchdog(self):
        hello = json.dumps(HELLO["emit"], separators=(",", ":"))
        ready = self.root / "stdin-closed"
        core = self.root / "core"
        # It reads the request, closes stdin and keeps stdout open.
        core.write_text(f"#!/bin/sh\nprintf '{hello}\\n'\nread line\nexec 0<&-\n: > '{ready}'\nexec sleep 30\n")
        core.chmod(0o755)
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation("run-1"), watchdog_seconds=1, trace=trace)
        self.assertTrue(await wait_until(ready.exists, CLOSE_BOUND), "never closed stdin")
        self.assertTrue(await wait_until(transport._stdin.is_closing, CLOSE_BOUND), "the close went unseen")
        transport.cancel()
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertEqual([detail["by"] for _, _, detail in trace.records_of("armed")], ["stdin_close"])
        self.assertEqual((trace.writes()[1:], trace.first("settle")[2]["at"]), ([], "expiry"))


    def loop_errors(self) -> list[dict]:
        """Errors the loop reports from callbacks, such as a second exit result."""
        errors: list[dict] = []
        loop = asyncio.get_running_loop()
        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda _, context: errors.append(context))
        self.addCleanup(loop.set_exception_handler, previous)
        return errors

    async def assert_cancel_waits_for_the_exit(self, transport, trace: RunnerTrace, errors: list) -> None:
        """A lifecycle cancelled at its exit wait leaves the core to its own exit."""
        transport._task.cancel()
        await asyncio.sleep(0.3)
        self.assertFalse(transport._cleaned.done(), "cleanup before the core exited")
        self.assertIsNone(transport._process.returncode, "the core did not stay alive")
        self.assertEqual(trace.records_of("kill"), [], "the SDK killed a live core")
        (self.root / "release").touch()
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        await asyncio.wait_for(transport.result(), CLOSE_BOUND)
        self.assertEqual(trace.first("exit")[2]["code"], 0, "the core did not end on its own")
        self.assertEqual(transport._open_pipes, set())
        self.assertEqual(errors, [], "a callback failed")

    @unittest.skipIf(os.name == "nt", "the core here is a POSIX shell script")
    async def test_a_lifecycle_cancelled_at_the_exit_wait_after_eof_keeps_the_core(self):
        hello = json.dumps(HELLO["emit"], separators=(",", ":"))
        release, core = self.root / "release", self.root / "core"
        # It reads the request, closes stdout and lives until released.
        core.write_text(
            f"#!/bin/sh\nprintf '{hello}\\n'\nread line\nexec 1>&-\n"
            f"while [ ! -e '{release}' ]; do sleep 0.05; done\n"
        )
        core.chmod(0o755)
        errors = self.loop_errors()
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation("run-1"), releases=["release"], trace=trace)
        self.assertTrue(await wait_until(lambda: trace.first("eof") is not None, CLOSE_BOUND), "no EOF")
        await self.assert_cancel_waits_for_the_exit(transport, trace, errors)

    async def test_a_lifecycle_cancelled_at_the_exit_wait_after_a_sink_failure_keeps_the_core(self):
        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"bytes": 1}}, {"emit": STARTED}, {"wait_for_file": "release", "timeout_ms": 20000}]
        )
        errors = self.loop_errors()
        trace = RunnerTrace(self.root, {})

        def sink(value):
            raise RuntimeError("the caller's sink failed")

        with self.assertLogs("agent_subprocess", "ERROR"):
            transport = self.start(core, self.run_operation(run_id), sink, releases=["release"], trace=trace)
            abandoned = await wait_until(lambda: trace.first("stdout_closed") is not None, CLOSE_BOUND)
        self.assertTrue(abandoned, "the sink failure never abandoned stdout")
        await self.assert_cancel_waits_for_the_exit(transport, trace, errors)

    async def test_a_deadline_crossed_before_the_request_write_writes_nothing(self):
        run_id, core = self.scenario([HELLO, {"read_stdin": {}}])
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id, deadline=3), trace=trace)
        record = trace.record

        def slow_hello(event, **detail):
            record(event, **detail)
            if event == "hello":  # accepted in time; the deadline passes before the write
                time.sleep(max(0.0, transport._facts.deadline + 0.1 - transport._loop.time()))

        trace.record = slow_hello
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "timeout")
        self.assertIsNotNone(trace.first("hello"), "hello was not accepted before the deadline")
        self.assertEqual(trace.writes(), [], "the SDK wrote a request past its deadline")
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_the_budget_sent_is_what_is_left_at_the_write(self):
        # A slow step after hello (here the trace, as a log handler would be)
        # delays the write. The core counts from the frame's receipt, so the
        # SDK takes the delay off the budget it sends.
        run_id, core = self.scenario(
            [HELLO, {"read_stdin": {"lines": 1}}, {"emit": {"type": "finished", "result": READY}}]
        )
        trace = RunnerTrace(self.root, {})
        transport = self.start(core, self.run_operation(run_id, deadline=3), trace=trace)
        record = trace.record

        def slow_hello(event, **detail):
            record(event, **detail)
            if event == "hello":
                time.sleep(0.4)

        trace.record = slow_hello
        finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.status, "succeeded")
        write = trace.first("write")
        sent = json.loads(write[2]["data"])["deadline_seconds"]
        left_at_hello = transport._facts.deadline - trace.first("hello")[1]
        left_at_write = transport._facts.deadline - write[1]
        self.assertGreaterEqual(left_at_hello - sent, 0.35, "the delay before the write was not counted")
        self.assertAlmostEqual(sent, left_at_write, delta=0.05)
        self.assertGreaterEqual(sent, left_at_write, "the budget was measured after the write")

    async def test_a_deadline_crossed_during_timer_scheduling_writes_nothing(self):
        # The timer is rescheduled once hello is accepted; a slow call there
        # must come before the clock sample that authorizes the write.
        run_id, core = self.scenario([HELLO, {"read_stdin": {}}])
        trace = RunnerTrace(self.root, {})
        loop = asyncio.get_running_loop()
        call_at, slowed = loop.call_at, []
        transport = None

        def slow_scheduling(when, callback, *args, **kwargs):
            if trace.first("hello") is not None and not slowed:
                slowed.append(when)
                time.sleep(max(0.0, transport._facts.deadline + 0.1 - loop.time()))
            return call_at(when, callback, *args, **kwargs)

        with patch.object(loop, "call_at", slow_scheduling):
            transport = self.start(core, self.run_operation(run_id, deadline=3), trace=trace)
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertTrue(slowed, "no timer was scheduled after hello")
        self.assertEqual(finished.result.error.code, "timeout")
        self.assertEqual(trace.writes(), [], "the SDK wrote a request past its deadline")
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_deadline_crossed_during_frame_preparation_writes_nothing(self):
        # Encoding and copying the frame is the slow part; it must come before
        # the last clock check, so a deadline it crosses is seen there.
        run_id, core = self.scenario([HELLO, {"read_stdin": {}}])
        trace = RunnerTrace(self.root, {})
        prepare = _requests.RequestFrame.__init__
        transport = None

        def slow_preparation(frame, data, opt_ins=frozenset()):
            prepare(frame, data, opt_ins)
            time.sleep(max(0.0, transport._started + 1.1 - transport._loop.time()))

        with patch.object(_requests.RequestFrame, "__init__", slow_preparation):
            transport = self.start(core, self.run_operation(run_id, deadline=1), trace=trace)
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
        self.assertEqual(finished.result.error.code, "timeout")
        self.assertEqual(trace.writes(), [], "the SDK wrote a request past its deadline")
        await asyncio.wait_for(transport.closed(), CLOSE_BOUND)

    async def test_a_refused_handshake_kill_leaves_the_expiry_kill(self):
        run_id, core = self.scenario([{"touch": "ready"}, {"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        kill = _process._CoreProcess.kill
        refused = []

        def refuse_once(process):
            if not refused:
                refused.append(process)
                raise PermissionError("refused once")
            kill(process)

        with (
            patch.object(_deciding, "_KILL_AT_EXPIRY", True),
            patch.object(_process._CoreProcess, "kill", refuse_once),
        ):
            transport = self.start(
                core, self.run_operation(run_id), releases=["release"], watchdog_seconds=1, trace=trace
            )
            self.assertTrue(await wait_until((self.root / "ready").exists, CLOSE_BOUND), "never ready")
            running = await wait_until(lambda: transport._facts.process == "running", CLOSE_BOUND)
            self.assertTrue(running, "the launch never finished")
            transport.cancel()
            finished = await asyncio.wait_for(transport.result(), RUN_DEADLINE)
            await asyncio.wait_for(transport.closed(), REAP_BOUND)
        self.assertEqual((finished.result.status, finished.result.error.code), ("failed", "core_error"))
        self.assertEqual([detail["reason"] for _, _, detail in trace.records_of("kill")], ["handshake", "expiry"])
        self.assertEqual(len(trace.records_of("kill_failed")), 1)
        self.assertEqual(trace.first("exit")[2]["code"], KILLED)
        self.assertIs(await transport.result(), finished, "the expiry kill replaced the result")

    async def assert_killed_on_attach(self, code: str) -> None:
        """Interrupt a committed spawn before the core can attach to the loop."""
        run_id, core = self.scenario([{"wait_for_file": "release", "timeout_ms": 20000}])
        trace = RunnerTrace(self.root, {})
        loop = asyncio.get_running_loop()
        entered, release = asyncio.Event(), threading.Event()
        spawn = _spawn._spawn_core

        def held_spawn(path):
            loop.call_soon_threadsafe(entered.set)
            if not release.wait(CLOSE_BOUND):
                raise AssertionError("the test did not release spawn")
            return spawn(path)

        with patch.object(_process, "_spawn_core", held_spawn):
            transport = self.start(core, self.run_operation(run_id), releases=["release"], trace=trace)
            try:
                await asyncio.wait_for(entered.wait(), CLOSE_BOUND)
                if code == "cancelled":
                    transport.cancel()
                else:
                    transport._facts.deadline = loop.time()
                    self.assertTrue(transport._evaluate().deadline_passed)
                self.assertIsNone(trace.first("kill"), "a kill before the core attached")
                self.assertFalse(transport._settled.done())
            finally:
                release.set()
            finished = await asyncio.wait_for(transport.result(), REAP_BOUND)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(finished.result.error.code, code)
        self.assertEqual(trace.writes(), [], "the SDK wrote to a core it was ending")
        order = [trace.first(event) for event in ("spawn", "kill", "exit", "settle")]
        self.assertTrue(all(order), order)
        self.assertEqual(sorted(order), order, "spawn, kill, exit, settle")
        self.assertEqual(trace.first("exit")[2]["code"], KILLED)
        self.assertEqual(trace.first("armed")[2]["by"], "terminate")

    async def test_a_core_attaching_after_a_cancel_is_killed(self):
        await self.assert_killed_on_attach("cancelled")

    async def test_a_core_attaching_after_the_deadline_is_killed(self):
        await self.assert_killed_on_attach("timeout")

    async def test_cancelling_before_spawn_is_committed_skips_the_core(self):
        run_id, core = self.scenario([])
        loop = asyncio.get_running_loop()
        entered, release = asyncio.Event(), threading.Event()

        def held_check(_path):
            loop.call_soon_threadsafe(entered.set)
            if not release.wait(CLOSE_BOUND):
                raise AssertionError("the test did not release the executable check")
            return True

        with patch.object(_process, "_runnable", held_check), patch.object(_process, "_spawn_core") as spawn:
            transport = self.start(core, self.run_operation(run_id))
            try:
                await asyncio.wait_for(entered.wait(), CLOSE_BOUND)
                transport.cancel()
            finally:
                release.set()
            finished = await asyncio.wait_for(transport.result(), REAP_BOUND)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
            self.assertEqual(finished.result.error.code, "cancelled")
            spawn.assert_not_called()

    async def test_a_launch_that_never_attaches_is_given_up_at_expiry(self):
        run_id, core = self.scenario([])
        trace = RunnerTrace(self.root, {})
        entered = asyncio.Event()

        async def held_attach(_transport):
            entered.set()
            await asyncio.Future()

        with patch.object(_core_transport.CoreTransport, "_open", held_attach):
            transport = self.start(core, self.run_operation(run_id), watchdog_seconds=1, trace=trace)
            await asyncio.wait_for(entered.wait(), CLOSE_BOUND)
            launch = transport._launching
            # Entering the mocked attachment says nothing about the owner's
            # preparation thread. Cancel only once it has offered a child;
            # otherwise startup can finish early and no expiry is needed.
            await asyncio.wait_for(asyncio.shield(transport._startup_ready), CLOSE_BOUND)
            self.assertIs(transport._startup._state, _startup._StartupState.OFFERED)
            transport.cancel()
            finished = await asyncio.wait_for(transport.result(), REAP_BOUND)
            await asyncio.wait_for(transport.closed(), CLOSE_BOUND)
        self.assertEqual(finished.result.error.code, "core_error")
        self.assertEqual(trace.first("settle")[2]["at"], "expiry")
        self.assertIsNone(trace.first("spawn"), "a core attached")
        self.assertTrue(launch.cancelled(), "the launch was not given up")
        self.assertFalse(transport._task.cancelled(), "the lifecycle ended cancelled")


class UnlinkWhenReleasedTest(unittest.IsolatedAsyncioTestCase):
    """The fixture binary is deleted once Windows lets go, or the test fails naming it."""

    async def test_a_transient_lock_is_waited_out(self):
        path = Path("fixture") / "fake-core.exe"
        with patch.object(Path, "unlink", side_effect=[PermissionError("in use"), None]) as unlink:
            await unlink_when_released(path, 1)
        self.assertEqual(unlink.call_count, 2)

    async def test_a_lock_past_the_bound_fails_with_the_path_and_the_error(self):
        path = Path("fixture") / "fake-core.exe"
        with patch.object(Path, "unlink", side_effect=PermissionError("in use")):
            with self.assertRaises(AssertionError) as failed:
                await unlink_when_released(path, 0.05)
        self.assertIn(str(path), str(failed.exception))
        self.assertIn("in use", str(failed.exception))
        self.assertIsInstance(failed.exception.__cause__, PermissionError)


    async def test_a_persistent_lock_costs_one_bound_and_one_failure(self):
        # The test body and the cleanup both call it, as `_CoreCase` does.
        case = types.SimpleNamespace(
            fake_records=lambda: [{"event": "spawned"}],
            _holders=[],
            _binary=Path("fixture") / "fake-core.exe",
            image_locked_while_running=True,
        )
        unlink = patch.object(Path, "unlink", side_effect=PermissionError("in use"))
        with patch.dict(globals(), CLOSE_BOUND=0.05), unlink as attempts:
            with self.assertRaises(AssertionError) as failed:
                await _CoreCase.wait_for_holders(case)
            first = attempts.call_count
            await _CoreCase.wait_for_holders(case)
        self.assertIn("fake-core.exe", str(failed.exception))
        self.assertGreater(first, 0)
        self.assertEqual(attempts.call_count, first, "the cleanup spent a second bound")


RUNNERS = {"transport": TransportConformanceTest, "public": PublicConformanceTest}


class CaseCoverageTest(unittest.TestCase):
    def test_inventory_cannot_expect_a_run_schema(self):
        _, _, original = next(entry for entry in CASES["transport"] if entry[2]["operation"] == "list_providers")
        for frame_type in ("list_providers", "run"):
            with self.subTest(frame_type=frame_type):
                frame = {"type": frame_type, "fields": {}, "output_schema_json": "{}"}
                case = {**original, "expect": {**original["expect"], "sdk_frame": frame}}
                [errors] = schema_problems([case])
                self.assertTrue(errors)
                self.assertTrue(admission_problems(case, []))

    def test_exact_schema_fixture_obligations_require_feature(self):
        _, _, original = CASES["transport"][0]
        case = json.loads(json.dumps(original))
        case["request"]["output_schema_json"] = '{"properties":{"n":{"enum":[9007199254740993]}}}'
        case["expect"]["result"]["structured_output_json"] = None
        case["expect"]["sdk_frame"] = {"type": "run", "fields": {}, "output_schema_json": "{}"}
        [errors] = schema_problems([case])
        self.assertTrue(errors)
        case["requires"] = ["output_schema"]
        [errors] = schema_problems([case])
        self.assertEqual(admission_problems(case, errors), [])
        case["expect"]["result"]["structured_output_json"] = "null"
        [errors] = schema_problems([case])
        self.assertTrue(errors)

    def rejected(self, cases: dict[str, dict]) -> set[str]:
        """Run the module's loader on `cases`, written as case files; return the paths it rejected."""
        with tempfile.TemporaryDirectory() as directory:
            for path, case in cases.items():
                (Path(directory) / f"{path}.json").write_text(json.dumps(case), "utf-8")
            with self.assertRaises(InadmissibleCases) as failed:
                admitted_cases(Path(directory))
        return set(failed.exception.rejected)

    def test_cases_the_schema_rejects_fail_the_loader_before_routing(self):
        _, _, base = next(entry for entry in CASES["transport"] if "text_repeat" in entry[2]["expect"].get("result", {}))
        _, _, cancelling = next(entry for entry in CASES["public"] if "cancel" in entry[2].get("control", {}))
        repeat = json.loads(json.dumps(base))
        repeat["expect"]["result"]["text_repeat"]["unit"] = "bytes"
        cancel = json.loads(json.dumps(cancelling))
        cancel["control"]["cancel"] = {"at": "later"}
        scope = json.loads(json.dumps(base))
        scope["scope"] = "future"
        mutations = {"text_repeat_member": repeat, "cancel_at": cancel, "scope": scope}
        for (label, case), schema in zip(mutations.items(), schema_problems(list(mutations.values())), strict=True):
            with self.subTest(label):
                self.assertNotEqual(schema, [], "the schema accepted it")
                problems = admission_problems(case, schema)
                self.assertTrue(problems and all(problem.startswith("schema: ") for problem in problems), problems)
        self.assertEqual(unknown_obligations(scope), ["scope='future'"])
        self.assertEqual(self.rejected({"valid": base, **mutations}), set(mutations))

    def test_an_unknown_scope_fails_the_loader_however_the_runners_are_selected(self):
        _, _, base = CASES["transport"][0]
        future = {**json.loads(json.dumps(base)), "scope": "future"}
        self.assertEqual(self.rejected({"valid": base, "future": future}), {"future"})

    def test_a_valid_case_the_runner_cannot_execute_is_rejected(self):
        _, _, case = next(entry for entry in CASES["public"] if "cancel" in entry[2].get("control", {}))
        case = json.loads(json.dumps(case))
        case["request"]["prompt"] = {"repeat": {"text": "x", "count": 2}}
        [schema] = schema_problems([case])
        self.assertEqual(schema, [], "the variant must be valid for this check")
        self.assertEqual(admission_problems(case, schema), ["request.prompt.repeat"])

    def test_session_handshake_obligations_do_not_extend_run_cases(self):
        session = {
            "scope": "public", "requires": ["interactive"], "operation": "session",
            "request": {"provider": "claude", "approval_mode": "ask"},
            "expect": {"result": {"status": "failed"}, "provider_launched": False},
        }
        run = {"scope": "public", "requires": ["interactive"], "operation": "run",
               "request": {"provider": "codex", "prompt": {"repeat": {"text": "x", "count": 2}}}}
        without = _case_outcomes.SUPPORTED_FEATURES - {"interactive"}
        with patch.object(_case_outcomes, "SUPPORTED_FEATURES", without):
            self.assertEqual(unknown_obligations(session), [])
            self.assertEqual(exclusion(session), _case_outcomes.FEATURE_SKIPPED)
            self.assertEqual(unknown_obligations(run), ["request.prompt.repeat"])
            first_write = {**run, "request": {"provider": "codex"}, "expect": {"sdk_first_write": {}}}
            self.assertEqual(unknown_obligations(first_write), ["expect.sdk_first_write"])
        with patch.object(_case_outcomes, "SUPPORTED_FEATURES", without | {"interactive"}):
            self.assertIsNone(exclusion(session))

    def test_every_case_has_a_test_in_the_runner_of_its_scope(self):
        for scope, runner in RUNNERS.items():
            with self.subTest(scope=scope):
                names = {name for name, _, _ in CASES[scope]}
                self.assertTrue(names)
                self.assertEqual({name for name in vars(runner) if name.startswith("test_")}, names)

    def test_a_case_in_either_filtered_scope_requires_the_other_scope_to_pass(self):
        loader = unittest.TestLoader()
        loader.testNamePatterns = ["*selected*"]
        for selected, omitted in (("public", "transport"), ("transport", "public")):
            cases = {scope: [("test_selected", scope, {})] for scope in RUNNERS}
            outcomes = {scope: _case_outcomes.Outcomes(scope) for scope in RUNNERS}
            with self.subTest(selected=selected), patch.multiple(__name__, CASES=cases, OUTCOMES=outcomes):
                load_tests(loader, unittest.TestSuite(), None)
                asyncio.run(outcomes[selected].record(selected, asyncio.sleep(0)))
                with self.assertRaisesRegex(AssertionError, rf"{omitted} cases: did not pass: \['{omitted}'\]"):
                    tearDownModule()

    def test_unsupported_members_values_and_variants_are_reported(self):
        _, _, case = next(entry for entry in CASES["public"] if "cancel" in entry[2].get("control", {}))
        case = json.loads(json.dumps(case))
        case["expect"]["result"]["text_hint"] = "x"
        case["request"]["prompt"] = {"repeat": {"text": "x", "count": 2}}
        case["control"]["consume"] = "never"
        case["fake"] = {}
        self.assertEqual(
            sorted(unknown_obligations(case)),
            ["control.consume='never'", "expect.result.text_hint", "fake", "request.prompt.repeat"],
        )


class FixtureSkipTest(unittest.TestCase):
    def test_cases_are_routed_without_fake_core_so_each_records_its_skip(self):
        with patch(f"{__name__}.schema_problems", side_effect=FixtureMissing("set it")):
            routed = admitted_cases(SDK_CASES)
        counts = {scope: len(cases) for scope, cases in routed.items()}
        self.assertEqual(counts, {scope: len(cases) for scope, cases in CASES.items()})


def load_tests(loader, tests, pattern):
    """Mark a whole-module run, which must account for every case."""
    for outcomes in OUTCOMES.values():
        outcomes.loaded(loader)
    return tests


def tearDownModule():
    """Account for every scope once any scope requires accounting."""
    module_accounted = any(outcomes.accounted for outcomes in OUTCOMES.values())
    for scope in RUNNERS:
        derived = {path: exclusion(case) for _, path, case in CASES[scope]}
        OUTCOMES[scope].check(derived, module_accounted=module_accounted)


def exclusion(case: dict) -> str | None:
    """The case's exclusion reason, None when it must pass."""
    return _case_outcomes.FEATURE_SKIPPED if _case_outcomes.missing_features(case) else None


def _case_test(scope: str, path: str, case: dict):
    async def test(self):
        if missing := _case_outcomes.missing_features(case):
            OUTCOMES[scope].skip(
                _case_outcomes.FEATURE_SKIPPED, path, f"needs features this SDK does not support yet: {', '.join(missing)}"
            )
        await OUTCOMES[scope].record(path, self.check(case))

    test.__doc__ = case["description"]
    return test


# Validated as one set before any case is routed: an invalid case fails the import.
CASES = admitted_cases(SDK_CASES)
for _scope, _runner in RUNNERS.items():
    for _name, _path, _case in CASES[_scope]:
        setattr(_runner, _name, _case_test(_scope, _path, _case))
del _scope, _runner, _name, _path, _case
