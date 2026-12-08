"""Smoke-test the streaming example offline, for both providers and a cancel."""

import asyncio
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from agent_subprocess import Client, Prompt, RunRequest
from stream import FAKE_PROVIDER, PROMPT, stream

sys.path.append(str(FAKE_PROVIDER.parent))
import test_analysis_job  # noqa: E402

ANSWER = "18 tickets closed. Wednesday had the highest count with 9."
# The shared fake CLI, except that a Claude run never answers.
HANGING_PROVIDER = f"""import sys, time
sys.path.insert(0, {str(FAKE_PROVIDER.parent)!r})
import fake_provider
fake_provider.claude = lambda: time.sleep(60)
raise SystemExit(fake_provider.main())
"""


class StreamRunTest(unittest.IsolatedAsyncioTestCase):
    """These start the core, so they need a platform wheel or the override."""

    # The same rule as the other example: skip without a core, fail where one is required.
    setUpClass = classmethod(test_analysis_job.AnalysisJobTest.setUpClass.__func__)

    def test_prints_events_then_the_result(self) -> None:
        script = Path(__file__).with_name("stream.py").resolve()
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

    async def test_a_cancel_reports_the_cancelled_result(self) -> None:
        """Cancel the task, which is what asyncio.run does on Ctrl-C."""
        with TemporaryDirectory() as directory:
            provider = Path(directory) / "hanging_provider.py"
            provider.write_text(HANGING_PROVIDER, encoding="utf-8")
            client = Client(executables={"claude": (sys.executable, str(provider), "claude")})
            request = RunRequest("claude", directory, Prompt.text(PROMPT), deadline_seconds=45)
            lines: list[str] = []
            started = asyncio.Event()

            def show(line: str) -> None:
                lines.append(line)
                if "started" in line:
                    started.set()

            task = asyncio.create_task(stream(client, request, show))
            await asyncio.wait_for(started.wait(), 30)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
        self.assertTrue(lines[-1].startswith("status: cancelled\nerror: cancelled:"), lines)


if __name__ == "__main__":
    unittest.main()
