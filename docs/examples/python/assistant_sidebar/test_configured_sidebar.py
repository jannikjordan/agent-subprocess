"""Check the configured-turn console entry point without provider inference."""

import subprocess
import asyncio
import sys
import unittest
from pathlib import Path


class ConfiguredSidebarTest(unittest.TestCase):
    def launch(self, *args, input=""):
        """Run the actual console with finite input and a deadline."""
        return subprocess.run(
            [sys.executable, str(Path(__file__).with_name("sidebar.py")), "run", *args],
            input=input, capture_output=True, text=True, timeout=15,
        )

    def test_no_handler_denies_without_reading_stdin(self):
        result = self.launch()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[Reply] deny", result.stdout)
        self.assertIn("[Reply receipt] accepted", result.stdout)
        self.assertIn("[Stream receipt] accepted", result.stdout)
        self.assertIn("[Run] succeeded", result.stdout)
        self.assertNotIn("Type allow", result.stdout)

    def test_handler_accept_and_eof_denial(self):
        for value, decision in (("allow\n", "allow"), ("\n", "deny"), ("", "deny"), ("yes\n", "deny")):
            with self.subTest(value=value):
                result = self.launch("--handle-approvals", input=value)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"[Reply] {decision}", result.stdout)
                self.assertIn(f"[Approval resolved] demo-approval: {decision}", result.stdout)

    def test_timed_out_prompt_can_receive_late_input(self):
        from sidebar import Stdin

        async def late_input():
            line = asyncio.get_running_loop().create_future()
            line.cancel()
            Stdin._deliver(line, "allow")
            self.assertTrue(line.cancelled())
        asyncio.run(late_input())

    def test_live_requires_workspace_consent(self):
        result = self.launch("--live")
        self.assertEqual(result.returncode, 2)
        self.assertIn("requires --cwd and --workspace-trusted", result.stderr)


if __name__ == "__main__":
    unittest.main()
