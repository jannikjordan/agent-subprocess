"""Codex auto_approve passes preflight on open OS only. A closed cell refuses before allocation."""

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core
from _refused import SENTINEL, assert_hides_run_id, refused_run
from _scenarios import install_sidecar

from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, Session
from agent_subprocess import _client, _core, _run_rules
from _policy_cells import CODEX_OPEN
from _asking import own_rows, preflight
from test_core_check import _EOF, _HELLO, _LINE, _OBSERVED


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
        """No cell of the real core is closed, so fake-core gives the refusal of one."""
        request = RunRequest("codex", ".", Prompt.text("Synthetic"),
                             permissions="user_cli", workspace_trusted=True,
                             approval_policy="auto_approve")
        refusal = {"raise_as": "setting", "code": "unsupported_setting", "message": "Synthetic closed cell.",
                   "reason": "synthetic_reason", "tool": "synthetic_tool", "remedy": "synthetic_remedy"}
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as directory:
            core = Path(directory) / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
            install_sidecar(fake_core(), core, {"stdin": "on_demand", "steps": [
                {"emit": _HELLO}, _LINE, {"emit": {"type": "checked", "id": SENTINEL, "refusal": refusal,
                                                   "control_lane": False}}, _EOF]}, _OBSERVED)
            for entry in ("session", "start", "run"):
                with self.subTest(entry=entry), refused_run(self) as executables, \
                        patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(core)}):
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
                    self.assertEqual({name: getattr(error, name) for name in refusal if name != "raise_as"},
                                     {name: value for name, value in refusal.items() if name != "raise_as"})
                    assert_hides_run_id(self, error)
                    if entry == "session":
                        built.assert_not_called()
