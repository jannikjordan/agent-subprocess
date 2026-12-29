"""Runs one public SDK case in a process of its own, for test_sdk_conformance.

The test can always end this process, so a case task that absorbs
cancellation fails the test instead of hanging it. The two sides talk over
two one-way connections:

- worker to test: ("started", None) once it serves; ("core", pid) as each
  core is launched, before anything can reap it; ("unheld", pid) when the
  test never answered for a core within the hold bound; then ("case",
  (run_id, events, result)) or ("failed", traceback) once the case
  returned; then ("closed", None or traceback) once the worker's loop shut
  down;
- test to worker: ("held", pid) once the test holds that core by identity,
  which lets the launch go on, or ("refused", pid) when it could not; then
  one ("stop", None), which kills every core the worker launched, cancels
  the case and shuts the loop down.

A launch goes on only on the "held" for its own PID. Otherwise the worker
kills the core through its own `Popen` and fails the launch; it reaps the
core only once the test answered for it, so the test never opens a handle
on a reused PID.
Losing the test (EOF) kills the launched cores, those still waiting for
their answer included, and exits the worker at once.

`spec` is a dict: `core` and `fake_core` (paths), `root`, `request`
(a RunRequest), `scenario` (with `{run_id}`
placeholders), `control` (cancel, consume), `fault` and, optionally,
`hold_bound` (seconds, default HOLD_BOUND). `fault` is None or one of the
harness's own regressions: "never_publish", "absorb_cancel" or
"slow_reap" (`_slow_reaps`, POSIX only).
"""

import asyncio
import os
import queue
import signal
import subprocess
import threading
import time
import uuid
import traceback
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _binaries import copy_binary
from _scenarios import allowing, wait_for_path, with_run_id, write_scenario
from agent_subprocess import Client, Session, _client
from agent_subprocess._transport import launch as _launch, locate as _locate, core_process as _process, spawn as _spawn

CORE_OBSERVATIONS = "core.observations.jsonl"
# How long a cancel case waits for the file the core creates first.
CANCEL_FILE_BOUND = 10.0
# How long a launch waits for the test to hold its core.
HOLD_BOUND = 10.0


def serve(commands, reports, spec: dict) -> None:
    """The worker's entry point: run the case, then shut down on "stop"."""
    error = None
    try:
        asyncio.run(_serve(commands, reports, spec))
    except BaseException:
        error = traceback.format_exc()
    reports.send(("closed", error))


async def _serve(commands, reports, spec: dict) -> None:
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    launch_released = asyncio.Event()
    launch_released.set()
    answers: queue.Queue[tuple[str, int]] = queue.Queue()
    hold_bound = spec.get("hold_bound", HOLD_BOUND)
    # Held while a core is spawned and while cores are killed, so a core is
    # always either not yet started or in `launched` with its `Popen`.
    guard = threading.Lock()
    launched: list[_process._CoreProcess] = []

    def kill_launched(exit_code: int | None = None) -> None:
        with guard:
            for process in launched:
                _kill(process)
            if exit_code is not None:
                os._exit(exit_code)  # still guarded, so no core starts after the kill

    def listen() -> None:
        while True:
            try:
                kind, value = commands.recv()
            except (EOFError, OSError):
                kill_launched(70)  # the test is gone: nobody can end this worker
            if kind in ("held", "refused"):
                answers.put((kind, value))
            else:
                loop.call_soon_threadsafe(stop.set)

    spawn = _spawn._spawn_core

    def held_spawn(core):
        # The owner publishes the core only after this returns, so nothing
        # reaps it while the test is opening its handle.
        process = launched[-1]
        with guard:
            popen, pipes = spawn(core)
            process.spawned = popen
        reports.send(("core", popen.pid))
        answer = _answer(answers, popen.pid, hold_bound)
        if answer == "held":
            return popen, pipes
        _kill(process)
        for pipe in pipes:
            pipe.close()
        if answer is None:
            reports.send(("unheld", popen.pid))
            # The test may still be opening a handle on this PID, so the core
            # stays unreaped, its PID reserved, until the test answered.
            _answer(answers, popen.pid, None)
        _reap(process)
        raise RuntimeError(f"the test did not hold core {popen.pid}")

    class Launched(_process._CoreProcess):
        def start(self):
            self.spawned = None
            with guard:
                launched.append(self)
            launch_released.clear()
            super().start()

        def _prepare_and_spawn(self):
            try:
                return super()._prepare_and_spawn()
            finally:
                if not loop.is_closed():
                    loop.call_soon_threadsafe(launch_released.set)

    _process._spawn_core = held_spawn
    _launch._CoreProcess = Launched
    if spec["fault"] == "never_publish":
        Session._publish = lambda session, finished: None
    elif spec["fault"] == "slow_reap":
        _slow_reaps(reports)
    threading.Thread(target=listen, name="public-case-commands", daemon=True).start()
    reports.send(("started", None))
    task = asyncio.ensure_future(_case(spec))
    stopping = asyncio.ensure_future(stop.wait())
    await asyncio.wait({task, stopping}, return_when=asyncio.FIRST_COMPLETED)
    if task.done():
        try:
            reports.send(("case", task.result()))
        except BaseException:
            reports.send(("failed", traceback.format_exc()))
    await stopping
    # Keep the worker alive until the test finishes taking ownership by PID.
    await launch_released.wait()
    kill_launched()
    # A context exit awaits again after the first cancel, so cancel until
    # the task ends; one that absorbs every cancel is killed by the test.
    while not task.done():
        task.cancel()
        await asyncio.wait({task}, timeout=0.1)


# On POSIX a core's owner lock (`_CoreProcess._lock`) is held by every reap
# of the core, the owner's own and `_reap`, so a kill under it that finds
# the core unreaped signals the core's own PID. Windows kills through the
# process handle `Popen` keeps, which no reap invalidates.


def _kill(process: "_process._CoreProcess") -> None:
    """Kill a launched core unless it was reaped, without reaping it."""
    popen = process.spawned
    if popen is None:
        return  # not started yet; the guard keeps it from starting now
    with process._lock:
        if popen.returncode is not None:
            return
        try:
            if os.name == "nt":
                popen.kill()  # through the process handle, which Popen keeps
            else:
                os.kill(popen.pid, signal.SIGKILL)  # Popen.kill would poll, and so reap
        except OSError:
            pass  # the test confirms the core's exit by identity


def _reap(process: "_process._CoreProcess") -> None:
    """Reap a core that was never published, under its owner's lock and without blocking in it."""
    while True:
        with process._lock:
            if process.spawned.poll() is not None:
                return
        time.sleep(0.01)


def _slow_reaps(reports) -> None:
    """The "slow_reap" fault: every reap reports ("reaping", pid) and takes a second.

    A signal sent to a PID meanwhile is reported as ("signalled_reaped", pid).
    POSIX only: Windows reaps nothing, and its `Popen` has no exit status
    handler to slow.
    """
    if os.name == "nt":
        raise ValueError("the slow_reap fault exists on POSIX only")
    reaping: set[int] = set()
    handle_exitstatus, kill = subprocess.Popen._handle_exitstatus, os.kill

    def slow_handle_exitstatus(popen, *args, **kwargs):
        reaping.add(popen.pid)  # waitpid already returned the status
        reports.send(("reaping", popen.pid))
        time.sleep(1.0)
        return handle_exitstatus(popen, *args, **kwargs)

    def traced_kill(pid, sig):
        if pid in reaping:
            reports.send(("signalled_reaped", pid))
        return kill(pid, sig)

    subprocess.Popen._handle_exitstatus = slow_handle_exitstatus
    os.kill = traced_kill


def _answer(answers: queue.Queue, pid: int, bound: float | None) -> str | None:
    """The test's answer for core `pid` within `bound` (None: however long): "held", "refused" or None."""
    give_up = None if bound is None else time.monotonic() + bound
    while True:
        try:
            timeout = None if give_up is None else max(0.0, give_up - time.monotonic())
            kind, value = answers.get(timeout=timeout)
        except queue.Empty:
            return None
        if value == pid:
            return kind


async def _case(spec: dict):
    binary = Path(spec["core"])
    # Staging the executable is fixture setup, outside the operation budget.
    copy_binary(spec["fake_core"], binary)
    os.environ[_locate.CORE_PATH_VARIABLE] = spec["core"]
    request = spec["request"]
    executable = str(Path(spec["root"]) / f"missing-{request.provider}")
    client = Client(executables={request.provider: executable})
    # The core is asked before the session exists, so the scenario and the run's
    # ID are fixed before the start.
    run_id = uuid.uuid4().hex
    scenario = spec["scenario"]
    # A case about the check scripts the core's answer itself.
    if not any(step.get("emit", {}).get("type") == "checked" for step in scenario["steps"]):
        scenario = allowing(scenario, run_id)
    scenario = with_run_id(scenario, run_id)
    write_scenario(binary.with_name(binary.name + ".scenario.json"), scenario, CORE_OBSERVATIONS)
    with patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=run_id)):
        if spec["fault"] == "absorb_cancel":
            # `start` returns only once the core answered, which a held launch
            # delays; the fault has the task from the beginning, as it must.
            await _absorb_cancel(asyncio.ensure_future(client.start(request).__aenter__()))
        async with client.start(request) as session:
            events = await _consume(session, spec)
    result = await session.wait()
    if events[-1].result is not result:
        raise AssertionError("The terminal event and waiter received different results.")
    return session.run_id, events, result


async def _absorb_cancel(starting: asyncio.Task) -> None:
    """The regression: a case that never lets go of a cancellation, its run started."""
    while True:
        try:
            await asyncio.shield(starting)
            await asyncio.sleep(3600)
        except asyncio.CancelledError:
            pass


async def _consume(session, spec: dict) -> list:
    """Cancel and read the stream as the case's control says; return every event."""
    control = spec["control"]
    if "cancel" in control:
        after = control["cancel"].get("after_file")
        if after is not None and not await wait_for_path(Path(spec["root"]) / after, CANCEL_FILE_BOUND):
            raise AssertionError(f"the core never created {after}")
        await session.cancel()
    if control.get("consume") == "after_result":
        await session.wait()
    return [event async for event in session.events()]
