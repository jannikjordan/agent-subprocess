"""Codex auto_approve passes preflight on open OS only. A closed cell refuses before allocation."""

import unittest
from unittest.mock import patch

from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, Session
from agent_subprocess import _client, _run_rules
from _policy_cells import CODEX_OPEN, codex_closed


class CodexApprovalTest(unittest.IsolatedAsyncioTestCase):
    def test_preflight_passes_with_consent_on_each_open_os(self):
        for os_name in ("darwin", "linux", "win32"):
            for trusted in (False, True):
                request = RunRequest("codex", ".", Prompt.text("Synthetic"),
                                     permissions="user_cli", workspace_trusted=trusted,
                                     approval_policy="auto_approve")
                with self.subTest(os=os_name, trusted=trusted), \
                        patch.object(_run_rules, "host_os", return_value=os_name):
                    if trusted and os_name in CODEX_OPEN:
                        _run_rules.preflight(request)
                    else:
                        with self.assertRaises(RunSettingError) as caught:
                            _run_rules.preflight(request)
                        self.assertEqual(caught.exception.code, "unsupported_setting" if trusted else "invalid_request")

    async def test_each_os_refuses_before_transport_or_run_identity(self):
        request = RunRequest("codex", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=True,
                             approval_policy="auto_approve")
        client = Client()
        self.enterContext(codex_closed())
        for os_name in ("darwin", "linux", "win32"):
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
