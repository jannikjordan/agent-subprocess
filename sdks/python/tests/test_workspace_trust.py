"""Trust frames and transport uncertainty through the public SDK."""

import asyncio
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, real_core
from _scenarios import install_sidecar, wait_for_path, workspace_directory
from agent_subprocess import Client, WorkspaceTrustError, _core

TOKEN = "v1:" + "a" * 64
HELLO = {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": ["workspace_trust"]}


class WorkspaceTrustTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def fixture(self, *steps):
        self.binary = self.root / fake_core().name
        install_sidecar(fake_core(), self.binary, {"stdin": "on_demand", "steps": steps}, "observed.jsonl")
        client = Client()
        client._core = self.binary
        return client

    async def test_real_core_refuses_disabled_cell_and_missing_executable(self):
        core = real_core()
        for exe, code, reason in [
            (core, "unsupported_setting", "workspace_trust_unqualified"),
            (self.root / "missing", "cli_missing", "workspace_trust_executable"),
        ]:
            client = Client(executables={"codex": exe})
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.inspect_workspace_trust("codex", self.root, maintenance_window=True)
            result = failed.exception.result
            self.assertEqual((result.code, result.reason, result.mutation_state, result.helper_state),
                             (code, reason, "not_started", "stopped"))

    async def test_missing_hello_bit_rejects_before_request(self):
        client = self.fixture({"emit": {**HELLO, "features": []}}, {"sleep_ms": 200})
        with patch.object(_core.CoreTransport, "_write", side_effect=AssertionError("unexpected write")):
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.inspect_workspace_trust("codex", self.root, maintenance_window=True)
        self.assertEqual(failed.exception.result.code, "unsupported_setting")
        self.assertEqual(failed.exception.result.helper_state, "stopped")

    async def test_partial_dispatch_and_lost_terminal_are_unknown(self):
        for partial in (True, False):
            with self.subTest(partial=partial):
                steps = [{"emit": HELLO}, {"read_stdin": {"bytes": 1} if partial else {"lines": 1}}]
                if not partial:
                    steps.append({"spawn": {"hold_ms": 10000, "ready": "live", "release": "release", "done": "done"}})
                client = self.fixture(*steps)
                write = _core.CoreTransport._write

                def prefix(transport, data):
                    return write(transport, data[:1] if partial else data)

                try:
                    with (patch.object(_core.CoreTransport, "_write", prefix),
                          patch("agent_subprocess._client.CoreTransport",
                                side_effect=lambda *args: _core.CoreTransport(*args, watchdog_seconds=1))):
                        with self.assertRaises(WorkspaceTrustError) as failed:
                            await client.grant_workspace_trust("codex", self.root, maintenance_window=True,
                                                               consent=True, preview_token=TOKEN)
                    result = failed.exception.result
                    self.assertEqual((result.mutation_state, result.helper_state), ("unknown", "unconfirmed"))
                    if not partial:
                        self.assertTrue((self.root / "live").exists())
                        self.assertFalse((self.root / "done").exists())
                finally:
                    if not partial:
                        (self.root / "release").touch()
                        if (self.root / "live").exists():
                            self.assertTrue(await wait_for_path(self.root / "done", 5))

    async def test_cancellation_keeps_validated_commit_and_teardown_states(self):
        terminal = {"type": "finished", "workspace_trust": {
            "operation_id": "fixed", "provider": "codex", "outcome": "error",
            "mutation_state": "verified_changed", "helper_state": "stopped",
            "error": {"code": "cancelled", "reason": "workspace_trust_cancelled", "message": "Cancelled."},
        }}
        client = self.fixture({"emit": HELLO}, {"read_stdin": {"lines": 1}}, {"touch": "written"},
                              {"read_stdin": {"lines": 1}}, {"emit": terminal})
        with patch("agent_subprocess._trust.uuid4") as identifier:
            identifier.return_value.hex = "fixed"
            task = asyncio.create_task(client.grant_workspace_trust(
                "codex", self.root, maintenance_window=True, consent=True, preview_token=TOKEN))
            self.assertTrue(await wait_for_path(self.root / "written", 5))
            task.cancel()
            with self.assertRaises(WorkspaceTrustError) as failed:
                await task
        result = failed.exception.result
        self.assertEqual((result.code, result.mutation_state, result.helper_state),
                         ("cancelled", "verified_changed", "stopped"))
        self.assertNotIn(TOKEN, repr(result))
