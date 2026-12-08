"""Run the streaming example offline: live output, both providers and Ctrl-C."""

import os
import signal
import subprocess
import sys
import threading
import time
import unittest
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

from stream import EXAMPLE_DIR, FAKE_PROVIDER

sys.path.append(str(FAKE_PROVIDER.parent))
import test_analysis_job  # noqa: E402

# Separate limits: for the first update, then for the run to end.
READY_SECONDS = 60
SHUTDOWN_SECONDS = 40
ANSWER = "18 tickets closed. Wednesday had the highest count with 9."
# The shared fake CLI, except that a Claude run records its PID and then holds
# after its first answer update until the release file exists. Giving up fails
# the run, so output that only arrives at the end cannot pass.
HELD_PROVIDER = """import os, sys, time
from pathlib import Path
sys.path.insert(0, {shared!r})
import fake_provider
emit = fake_provider.emit

def held(kind, **fields):
    if kind != "stream_event":
        return emit(kind, **fields)
    Path({pid!r}).write_text(str(os.getpid()))
    emit(kind, **fields)
    limit = time.monotonic() + 30
    while not Path({release!r}).exists():
        if time.monotonic() > limit:
            raise SystemExit("never released")
        time.sleep(0.05)

fake_provider.emit = held
raise SystemExit(fake_provider.main())
"""
# The example's own command line, pointed at another fake CLI.
LAUNCHER = """import sys
from pathlib import Path
sys.path.insert(0, {example!r})
import stream
stream.FAKE_PROVIDER = Path({provider!r})
raise SystemExit(stream.main())
"""


@contextmanager
def held_run(directory: Path) -> Iterator[tuple[subprocess.Popen, list[str]]]:
    """Start the example and read its output up to the first answer update."""
    provider = directory / "held_provider.py"
    provider.write_text(
        HELD_PROVIDER.format(
            shared=str(FAKE_PROVIDER.parent),
            pid=str(directory / "pid"),
            release=str(directory / "release"),
        ),
        encoding="utf-8",
    )
    launcher = LAUNCHER.format(example=str(EXAMPLE_DIR), provider=str(provider))
    process = subprocess.Popen(
        [sys.executable, "-c", launcher], stdout=subprocess.PIPE, text=True
    )
    try:
        yield process, read_to_first_update(process)
    finally:
        process.kill()
        process.communicate(timeout=SHUTDOWN_SECONDS)


def read_to_first_update(process: subprocess.Popen) -> list[str]:
    """The output through the first answer update, within the readiness limit."""
    # Reading a pipe has no timeout of its own, so a silent run is killed.
    watchdog = threading.Timer(READY_SECONDS, process.kill)
    watchdog.start()
    try:
        lines = []
        for line in process.stdout:
            lines.append(line)
            if "answer_delta" in line:
                break
        return lines
    finally:
        watchdog.cancel()


def is_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


class StreamRunTest(unittest.TestCase):
    """These start the core, so they need a platform wheel or the override."""

    # The same rule as the other example: skip without a core, fail where one is required.
    setUpClass = classmethod(test_analysis_job.AnalysisJobTest.setUpClass.__func__)

    def test_prints_events_then_the_result(self) -> None:
        script = EXAMPLE_DIR / "stream.py"
        updates = {"codex": "answer_snapshot", "claude": "answer_delta"}
        for provider, update in updates.items():
            with self.subTest(provider=provider), TemporaryDirectory() as directory:
                result = subprocess.run(
                    [sys.executable, str(script), "--provider", provider],
                    cwd=directory,
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                events, _, outcome = result.stdout.partition("status: succeeded\n")
                self.assertIn(update, events)
                self.assertIn("finished", events)
                self.assertIn(f"text: {ANSWER}\n", outcome)

    def test_prints_an_update_while_the_provider_is_still_running(self) -> None:
        with TemporaryDirectory() as temporary:
            directory = Path(temporary).resolve()
            with held_run(directory) as (process, lines):
                self.assertIn("answer_delta", "".join(lines))
                (directory / "release").touch()
                rest = process.communicate(timeout=SHUTDOWN_SECONDS)[0]
        self.assertEqual(process.returncode, 0, rest)
        self.assertIn("status: succeeded\n", rest)

    @unittest.skipIf(
        os.name == "nt", "A test cannot send Ctrl-C to one Windows process reliably."
    )
    def test_ctrl_c_cancels_the_run_and_ends_the_provider(self) -> None:
        with TemporaryDirectory() as temporary:
            directory = Path(temporary).resolve()
            with held_run(directory) as (process, lines):
                self.assertIn("answer_delta", "".join(lines))
                provider = int((directory / "pid").read_text())
                process.send_signal(signal.SIGINT)
                rest = process.communicate(timeout=SHUTDOWN_SECONDS)[0]
        self.assertEqual(process.returncode, 130, rest)
        self.assertIn("status: cancelled\nerror: cancelled:", rest)
        limit = time.monotonic() + 10
        while is_running(provider) and time.monotonic() < limit:
            time.sleep(0.05)
        self.assertFalse(is_running(provider), "the provider outlived the cancel")


if __name__ == "__main__":
    unittest.main()
