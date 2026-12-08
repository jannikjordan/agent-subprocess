"""An application that runs one session under asyncio.run, for the Ctrl-C test.

Usage: _sigint_host.py FAKE_CLI SCENARIO WORKSPACE

Prints one JSON line when the interrupt arrives: the session's settled result
and whether the SDK left the SIGINT handler alone.
"""

import asyncio
import json
import signal
import sys

from agent_subprocess import Client, Prompt, RunRequest

report = {}


async def main(fake: str, scenario: str, workspace: str) -> None:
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
