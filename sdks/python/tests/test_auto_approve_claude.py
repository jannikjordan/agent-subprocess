"""Claude's disabled policy cells reject public SDK calls before allocation."""

import unittest
from unittest.mock import patch

from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, Session
from agent_subprocess import _client, _run_rules


class DisabledClaudeApprovalTest(unittest.IsolatedAsyncioTestCase):
    async def test_each_os_refuses_before_transport_or_run_identity(self):
        request = RunRequest("claude", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=True,
                             approval_policy="auto_approve")
        client = Client()
        for os_name in ("darwin", "linux", "windows"):
            for entry in ("session", "start", "run"):
                with self.subTest(os=os_name, entry=entry), \
                        patch.object(_client, "CoreTransport") as transport, \
                        patch.object(_client, "configured_core") as core, \
                        patch.object(_client.uuid, "uuid4") as identity, \
                        patch.object(_client, "preflight", lambda req: _run_rules.preflight(req, os=os_name)):
                    with self.assertRaises(RunSettingError) as caught:
                        if entry == "session":
                            Session(request, None)
                        elif entry == "start":
                            async with client.start(request):
                                self.fail("disabled policy yielded a handle")
                        else:
                            await client.run(request)
                    self.assertEqual(caught.exception.code, "unsupported_setting")
                    transport.assert_not_called()
                    core.assert_not_called()
                    identity.assert_not_called()
