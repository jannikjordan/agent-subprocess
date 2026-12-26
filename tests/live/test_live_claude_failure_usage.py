"""Opt-in live check of the counts a failed configured Claude run reports.

Set AGENT_SUBPROCESS_LIVE_CLAUDE_FAILURE_USAGE to the absolute path of a
signed-in Claude CLI and AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE to a trusted
synthetic workspace. A pass-through launcher gives that CLI a small output
limit, so Claude itself ends the run in a failure after real inference, and
notes the native counts to compare with.
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

from agent_subprocess import Client, Prompt, RunRequest

CLAUDE = os.environ.get("AGENT_SUBPROCESS_LIVE_CLAUDE_FAILURE_USAGE")
LAUNCHER = """
import json, os, subprocess, sys
claude, record, *args = sys.argv[1:]
child = subprocess.Popen([claude, *args], stdout=subprocess.PIPE,
                         env={**os.environ, "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "60"})
for line in child.stdout:
    if line.startswith(b"{") and b'"result"' in line:
        try:
            frame = json.loads(line)
        except ValueError:
            frame = {}
        if frame.get("type") == "result":
            with open(record, "a") as out:
                out.write(json.dumps({**{key: frame.get(key) for key in ("subtype", "is_error", "num_turns")}, "usage": {
                    key: value for key, value in frame["usage"].items() if type(value) is int}}) + "\\n")
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()
sys.exit(child.wait())
"""


@unittest.skipUnless(CLAUDE, "requires a signed-in Claude")
class ClaudeFailureUsage(unittest.IsolatedAsyncioTestCase):
    async def test_a_native_failure_reports_its_nonzero_counts_once(self):
        with tempfile.TemporaryDirectory() as folder:
            launcher, record = Path(folder, "launcher.py"), Path(folder, "results.jsonl")
            launcher.write_text(LAUNCHER)
            client = Client(executables={"claude": (sys.executable, str(launcher), CLAUDE, str(record))})
            request = RunRequest(
                provider="claude", prompt=Prompt("Write the numbers from 1 to 400, one per line. Use no tools."),
                cwd=os.environ["AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE"], model="haiku",
                permissions="user_cli", workspace_trusted=True,
            )
            async with client.start(request) as session:
                events = [event async for event in session.events()]
                result = await session.wait()
            native = [json.loads(line) for line in record.read_text().splitlines()]
        usage = [event.usage_summary for event in events if getattr(event, "kind", None) == "usage"]
        print(result.status, result.error and result.error.code, result.usage_summary, native)
        self.assertEqual((result.status, result.error.code), ("failed", "provider_error"))
        self.assertEqual(len(native), 1)
        self.assertIs(native[0]["is_error"], True)
        self.assertEqual(usage, [result.usage_summary])
        self.assertEqual(events[-1].kind, "finished")
        summary, counts = result.usage_summary, native[0]["usage"]
        self.assertEqual(
            (summary.input_tokens, summary.cached_input_tokens, summary.cache_write_input_tokens,
             summary.output_tokens, summary.turns),
            (counts["input_tokens"], counts["cache_read_input_tokens"], counts["cache_creation_input_tokens"],
             counts["output_tokens"], native[0]["num_turns"]),
        )
        self.assertGreater(summary.output_tokens, 0)
