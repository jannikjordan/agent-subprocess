"""Claude's live-qualified configured policy cells pass SDK preflight."""

import unittest
from unittest.mock import patch

from agent_subprocess import Prompt, RunRequest, RunSettingError
from agent_subprocess import _approval_policy, _run_rules
from _asking import own_rows, preflight


class QualifiedClaudeApprovalTest(unittest.TestCase):
    def test_each_os_qualifies_configured_ephemeral_ask(self):
        request = RunRequest("claude", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=True,
                             approval_policy="auto_approve")
        for os_name in own_rows("darwin", "linux", "win32"):
            with self.subTest(os=os_name), patch.object(_run_rules, "host_os", return_value=os_name):
                self.assertIsNone(_approval_policy.check("auto_approve", operation="run",
                    provider="claude", mode="ask", retention="ephemeral"))
                preflight(request)

    def test_qualification_preserves_workspace_consent(self):
        request = RunRequest("claude", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=False,
                             approval_policy="auto_approve")
        with self.assertRaises(RunSettingError):
            preflight(request)
