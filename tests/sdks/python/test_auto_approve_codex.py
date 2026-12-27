"""Codex auto_approve passes preflight on open OS only. A closed cell refuses before allocation."""

import unittest
from unittest.mock import patch

from _refused import assert_hides_run_id, refused_run

from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, Session
from agent_subprocess import _client, _core, _run_rules
from _policy_cells import CODEX_OPEN
from _asking import evidence_off, own_rows, preflight


class CodexApprovalTest(unittest.IsolatedAsyncioTestCase):
    def test_preflight_passes_with_consent_on_each_open_os(self):
        for os_name in own_rows("darwin", "linux", "win32"):
            for trusted in (False, True):
                request = RunRequest("codex", ".", Prompt.text("Synthetic"),
                                     permissions="user_cli", workspace_trusted=trusted,
                                     approval_policy="auto_approve")
                with self.subTest(os=os_name, trusted=trusted), \
                        patch.object(_run_rules, "host_os", return_value=os_name):
                    if trusted and os_name in CODEX_OPEN:
                        preflight(request)
                    else:
                        with self.assertRaises(RunSettingError) as caught:
                            preflight(request)
                        self.assertEqual(caught.exception.code, "unsupported_setting" if trusted else "invalid_request")

    async def test_each_os_refuses_before_transport_or_run_identity(self):
        """The debug core without the evidence of the cell refuses it in its own words."""
        request = RunRequest("codex", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=True,
                             approval_policy="auto_approve")
        refusal = {"code": "unsupported_setting", "reason": None, "tool": None, "remedy": None,
                   "message": "Approval policies are unverified for this operation, provider, OS, mode and "
                              "retention. Omit approval_policy and handle approvals with events() and reply()."}
        for entry in ("session", "start", "run"):
            with self.subTest(entry=entry), refused_run(self) as executables, evidence_off("codex:auto_approve"):
                client = Client()
                with patch.object(_client, "CoreTransport", wraps=_client.CoreTransport) as built, \
                        self.assertRaises(RunSettingError) as caught:
                    if entry == "session":
                        Session(request, executables["codex"])
                    elif entry == "start":
                        async with client.start(request):
                            self.fail("disabled policy yielded a handle")
                    else:
                        await client.run(request)
                error = caught.exception
                self.assertIs(type(error), RunSettingError)
                self.assertEqual({name: getattr(error, name) for name in refusal}, refusal)
                assert_hides_run_id(self, error)
                if entry == "session":
                    built.assert_not_called()
