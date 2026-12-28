"""Check console turns, native approval replies, resume and process cleanup."""

import json
import os
import signal
import subprocess
import sys
import threading
import unittest
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

from fake_app_server import INTRO, PATCH, THREAD
from sidebar import FAKE_PROVIDER

EXAMPLE = FAKE_PROVIDER.parent
sys.path.append(str(EXAMPLE.parent))
from _test_support import require_core  # noqa: E402

TIMEOUT = 40
APPROVAL_PROMPT = "Type accept to approve, or press Enter to decline. "
LAUNCHER = """import sys
from pathlib import Path
sys.path.insert(0, {example!r})
import sidebar
sidebar.FAKE_PROVIDER = Path({provider!r})
raise SystemExit(sidebar.main())
"""


class SidebarTest(unittest.TestCase):
    """Run the example through the SDK and the actual core."""

    @classmethod
    def setUpClass(cls) -> None:
        require_core()

    def setUp(self) -> None:
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.scratch = Path(temporary.name).resolve()
        self.trace = self.scratch / "provider.jsonl"
        self.trigger = self.trace.with_suffix(".ready")
        self.env = {
            **os.environ,
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.scratch),
        }

    def command(self, *args: str, scenario: str = "normal") -> list[str]:
        """Start the example's CLI with a traced fake App Server."""
        fixture = self.scratch / "provider.py"
        fixture.write_text(
            f"import sys\nfrom pathlib import Path\n"
            f"sys.path.insert(0, {str(EXAMPLE)!r})\n"
            f"from fake_app_server import main\n"
            f"raise SystemExit(main(Path({str(self.trace)!r}), {scenario!r}))\n",
            encoding="utf-8",
        )
        launcher = LAUNCHER.format(example=str(EXAMPLE), provider=str(fixture))
        return [sys.executable, "-c", launcher, "chat", *args]

    @contextmanager
    def piped_chat(self, scenario: str = "normal"):
        """Keep stdin open while the test waits on an event."""
        with subprocess.Popen(
            self.command(scenario=scenario),
            cwd=self.scratch,
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as process:
            try:
                yield process
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate(timeout=TIMEOUT)

    def read_through(self, process: subprocess.Popen, marker: str) -> str:
        """Read through a prompt or event, including prompts without a newline."""
        watchdog = threading.Timer(TIMEOUT, process.kill)
        watchdog.start()
        try:
            output = ""
            while not output.endswith(marker):
                char = process.stdout.read(1)
                self.assertTrue(char, f"Missing {marker!r} in {output!r}")
                output += char
            return output
        finally:
            watchdog.cancel()

    def records(self) -> list[dict]:
        """Read the fake provider's observed inputs."""
        return [
            json.loads(line)
            for line in self.trace.read_text(encoding="utf-8").splitlines()
        ]

    def test_approval_round_trip_and_resume(self) -> None:
        fresh = subprocess.run(
            self.command("--title", "Review notes"),
            cwd=self.scratch,
            env=self.env,
            input="Suggest a change\naccept\nSuggest another change\n\n/quit\n",
            capture_output=True,
            text=True,
            timeout=TIMEOUT,
        )
        self.assertEqual(fresh.returncode, 0, fresh.stdout + fresh.stderr)
        self.assertIn('[Title] "Review notes"', fresh.stdout)
        plan = fresh.stdout.split("[Plan] ", 1)[1]
        entries, _ = json.JSONDecoder().raw_decode(plan)
        self.assertEqual(
            entries, [{"status": "in_progress", "text": "Review the notes patch"}]
        )
        self.assertIn("[Tool] started apply_patch", fresh.stdout)
        self.assertIn(PATCH, fresh.stdout)
        before_approval, preview = fresh.stdout.split("[Approval] file_change\n", 1)
        self.assertIn(INTRO, before_approval)
        action, _ = json.JSONDecoder().raw_decode(preview)
        records = self.records()
        workspace = records[0]["workspace"]
        self.assertEqual(action["grant_root"], workspace)
        self.assertEqual(
            action["changes"],
            [
                {
                    "diff": PATCH,
                    "kind": "add",
                    "path": str(Path(workspace) / "notes.txt"),
                }
            ],
        )
        self.assertIn(
            f"[Approval scope] writes under {json.dumps(workspace)} for this provider process",
            fresh.stdout,
        )
        self.assertIn("[Approval resolved] accept", fresh.stdout)
        self.assertEqual(fresh.stdout.count("[Turn] completed"), 2, fresh.stdout)
        self.assertEqual(
            [record["decision"] for record in records if "decision" in record],
            ["accept", "decline"],
        )
        native_id = fresh.stdout.split("[Session ID] ")[1].splitlines()[0]
        self.assertEqual(native_id, THREAD)
        self.assertIn(
            {
                "method": "thread/name/set",
                "thread_id": native_id,
                "title": "Review notes",
            },
            records,
        )
        resumed = subprocess.run(
            self.command("--resume", native_id),
            cwd=self.scratch,
            env=self.env,
            input="Continue the chat\n\n/quit\n",
            capture_output=True,
            text=True,
            timeout=TIMEOUT,
        )
        self.assertEqual(resumed.returncode, 0, resumed.stdout + resumed.stderr)
        self.assertIn(f"[Session ID] {native_id}", resumed.stdout)
        self.assertIn("[Turn] completed", resumed.stdout)
        self.assertIn(
            {"method": "thread/resume", "thread_id": native_id}, self.records()
        )
        self.assertIn({"method": "thread/read"}, self.records())

    def test_a_sub_agent_gets_its_own_panel(self) -> None:
        done = subprocess.run(
            self.command(scenario="agents"),
            cwd=self.scratch, env=self.env, input="Suggest a change\n\n/quit\n",
            capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        lines = [line for line in done.stdout.splitlines() if line]
        start = lines.index("[Agent 1] running: reader")
        self.assertEqual(lines[start + 1:start + 3], ["[Agent 1] completed", "The notes file does not exist yet."])
        self.assertEqual(done.stdout.count("The notes file does not exist yet."), 1)
        self.assertIn("[Agents] finished", lines)

    def test_withdrawal_invalidates_the_pending_input(self) -> None:
        with self.piped_chat("withdraw") as process:
            process.stdin.write("Suggest a change\n")
            process.stdin.flush()
            self.read_through(process, APPROVAL_PROMPT)
            self.trigger.touch()
            self.read_through(process, "[Approval resolved] provider_withdrawn\n")
            process.stdin.write("accept\n")
            process.stdin.flush()
            before_quit = self.read_through(process, "You> ")
            output, error = process.communicate("/quit\n", timeout=TIMEOUT)
        self.assertEqual(process.returncode, 0, output + error)
        self.assertNotIn("[Command rejected]", before_quit + output)
        self.assertFalse(any("decision" in record for record in self.records()))
        self.assertEqual(
            [record["turn_text"] for record in self.records() if "turn_text" in record],
            ["Suggest a change"],
        )

    def test_provider_exit_is_reported_with_stdin_still_open(self) -> None:
        with self.piped_chat("exit") as process:
            self.read_through(process, "You> ")
            self.trigger.touch()
            process.wait(timeout=TIMEOUT)
            output, error = process.communicate(timeout=TIMEOUT)
        self.assertEqual(process.returncode, 1, output + error)
        self.assertIn("[Session] failed (", output)
        self.assertEqual(error, "")

    @unittest.skipIf(
        os.name == "nt", "The test needs a signal to just the console process."
    )
    def test_ctrl_c_declines_the_pending_approval_and_reaps_the_provider(self) -> None:
        with self.piped_chat() as process:
            process.stdin.write("Suggest a change\n")
            process.stdin.flush()
            self.assertIn(INTRO, self.read_through(process, APPROVAL_PROMPT))
            provider_pid = self.records()[0]["pid"]
            process.send_signal(signal.SIGINT)
            # Keep stdin open so cleanup has to come from Ctrl-C, not EOF.
            process.wait(timeout=TIMEOUT)
            output, error = process.communicate(timeout=TIMEOUT)
            self.assertEqual(process.returncode, 130, output + error)
            self.assertIn("[Session] interrupted", output)
            self.assertEqual(error, "")
        self.assertIn({"decision": "decline"}, self.records())
        with self.assertRaises(ProcessLookupError):
            os.kill(provider_pid, 0)


if __name__ == "__main__":
    unittest.main()
