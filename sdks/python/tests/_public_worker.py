"""Runs one public SDK case in a process of its own, for test_sdk_conformance.

The test can always end this process, so a case task that absorbs
cancellation fails the test instead of hanging it. The two sides talk over
two one-way connections:

- worker to test: ("started", None) once it serves; ("core", pid) as each
  core is launched, before anything can reap it; then ("case", (run_id,
  events, result)) or ("failed", traceback) once the case returned; then
  ("closed", None or traceback) once the worker's loop shut down;
- test to worker: ("held", pid) once the test holds that core by identity,
  which lets the launch go on; then one ("stop", None), which kills every
  core the worker launched, cancels the case and shuts the loop down.

Losing the test (EOF) kills the launched cores and exits the worker at once.

`spec` is a dict: `core` and `fake_core` (paths), `root`, `request`
(provider, prompt, deadline_seconds), `scenario` (with `{run_id}`
placeholders), `control` (cancel, consume) and `fault` (None,
"never_publish" or "absorb_cancel", the harness's own regressions).
"""

import asyncio
import os
import queue
import threading
import traceback
from pathlib import Path

from _scenarios import install_sidecar, wait_for_path, with_run_id
from agent_subprocess import Client, Prompt, RunRequest, Session, _core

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
    held: queue.Queue[int] = queue.Queue()
    launched: list[_core._CoreProcess] = []

    def kill_launched() -> None:
        for process in launched:
            try:
                process.kill()
            except OSError:
                pass  # the test confirms the core's exit by identity

    def listen() -> None:
        while True:
            try:
                kind, value = commands.recv()
            except (EOFError, OSError):
                kill_launched()  # the test is gone: nobody can end this worker
                os._exit(70)
            if kind == "held":
                held.put(value)
            else:
                loop.call_soon_threadsafe(stop.set)

    spawn = _core._spawn_core

    def held_spawn(core):
        # Not reaped before the constructor returns, so the PID is the core's.
        launch = spawn(core)
        reports.send(("core", launch[0].pid))
        try:
            held.get(timeout=HOLD_BOUND)
        except queue.Empty:
            pass  # the test reports the core it could not hold
        return launch

    class Launched(_core._CoreProcess):
        def __init__(self, *args):
            super().__init__(*args)
            launched.append(self)

    _core._spawn_core = held_spawn
    _core._CoreProcess = Launched
    if spec["fault"] == "never_publish":
        Session._publish = lambda session, finished: None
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
    kill_launched()
    # A context exit awaits again after the first cancel, so cancel until
    # the task ends; one that absorbs every cancel is killed by the test.
    while not task.done():
        task.cancel()
        await asyncio.wait({task}, timeout=0.1)


async def _case(spec: dict):
    os.environ[_core.CORE_PATH_VARIABLE] = spec["core"]
    request = spec["request"]
    executable = str(Path(spec["root"]) / f"missing-{request['provider']}")
    client = Client(executables={request["provider"]: executable})
    run_request = RunRequest(
        request["provider"],
        Path(spec["root"]),
        Prompt.text(request["prompt"]),
        deadline_seconds=request["deadline_seconds"],
    )
    async with client.start(run_request) as session:
        # The core starts once the loop runs the session's task, so the
        # scenario can still take the run ID the SDK just chose.
        scenario = with_run_id(spec["scenario"], session.run_id)
        install_sidecar(Path(spec["fake_core"]), Path(spec["core"]), scenario, CORE_OBSERVATIONS)
        events = await _consume(session, spec)
    return session.run_id, events, await session.wait()


async def _consume(session, spec: dict) -> list:
    """Cancel and read the stream as the case's control says; return every event."""
    control = spec["control"]
    if spec["fault"] == "absorb_cancel":
        while True:  # the regression: a task that never lets go of a cancellation
            try:
                await asyncio.sleep(3600)
            except asyncio.CancelledError:
                pass
    if "cancel" in control:
        after = control["cancel"].get("after_file")
        if after is not None and not await wait_for_path(Path(spec["root"]) / after, CANCEL_FILE_BOUND):
            raise AssertionError(f"the core never created {after}")
        await session.cancel()
    if control.get("consume") == "after_result":
        await session.wait()
    return [event async for event in session.events()]
