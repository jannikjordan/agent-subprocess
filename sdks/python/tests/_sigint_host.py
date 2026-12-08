"""An application that runs one session under asyncio.run, for the Ctrl-C test.

Usage: _sigint_host.py FAKE_CLI SCENARIO WORKSPACE

Prints one JSON line when the interrupt arrives: the session's settled result
and whether the SDK left the SIGINT handler alone. With CORE_PID_FILE set, it
writes the core's PID there as soon as the core is launched, so a test can
hold the core before anything else happened.
"""

import asyncio
import json
import os
import signal
import sys

from agent_subprocess import Client, Prompt, RunRequest

report = {}


CORE_PID_FILE = "CORE_PID_FILE"


def publish_core_pid(path: str) -> None:
    """Write the PID of each process the loop launches, atomically, once it exists."""
    loop = asyncio.get_running_loop()
    launch = loop.subprocess_exec

    async def published(*args, **kwargs):
        transport, protocol = await launch(*args, **kwargs)
        with open(path + ".tmp", "w") as file:
            file.write(str(transport.get_pid()))
        os.replace(path + ".tmp", path)
        return transport, protocol

    loop.subprocess_exec = published


async def main(fake: str, scenario: str, workspace: str) -> None:
    if CORE_PID_FILE in os.environ:
        publish_core_pid(os.environ[CORE_PID_FILE])
    before = signal.getsignal(signal.SIGINT)
    client = Client(executables={"codex": (fake, scenario)})
    request = RunRequest("codex", workspace, Prompt.text("Hold."), deadline_seconds=60)
    session = None
    try:
        async with client.start(request) as session:
            try:
                await asyncio.sleep(3600)
            except asyncio.CancelledError:
                # Read while the session is still active: a wrapper that is
                # restored during cleanup must not pass.
                report["handler_unchanged"] = signal.getsignal(signal.SIGINT) is before
                raise
    except asyncio.CancelledError:
        # asyncio.run cancels the main task on Ctrl-C. The application does not
        # cancel the session: leaving `client.start` has to settle it.
        result = await asyncio.wait_for(session.wait(), 30)
        report["status"] = result.status
        report["error_code"] = result.error.code
        raise


handler = signal.getsignal(signal.SIGINT)
try:
    asyncio.run(main(*sys.argv[1:]))
except KeyboardInterrupt:
    report["keyboard_interrupt"] = True
report["handler_restored"] = signal.getsignal(signal.SIGINT) is handler
print(json.dumps(report), flush=True)
