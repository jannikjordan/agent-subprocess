"""Trust frames and transport uncertainty through the public SDK."""

import asyncio
import json
import subprocess
import sys
import unittest
from itertools import count
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, real_core
from _process_fixture import ProcessHandle, eventually, lock_byte, unlock_byte
from _repository import REPOSITORY
from _scenarios import ScopedCoreTestMixin, install_sidecar, read_observations, wait_for_path, workspace_directory
from agent_subprocess import Client, WorkspaceTrustError, _core
from agent_subprocess._trust import TrustOperation
from agent_subprocess._wire import WireError

TOKEN = "v1:" + "a" * 64
HELLO = {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": ["workspace_trust"]}


def host_writer(lease, store):
    """Try admission from an independent writer process."""
    source = """
import errno
import sys
from pathlib import Path
from _process_fixture import lock_byte

with open(sys.argv[1], "r+b") as lease:
    try:
        lock_byte(lease)
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN):
            raise
        print("denied")
    else:
        Path(sys.argv[2]).write_bytes(b"competing writer")
        print("admitted")
"""
    return subprocess.run(
        [sys.executable, "-c", source, str(lease), str(store)], cwd=Path(__file__).parent,
        check=True, timeout=5, capture_output=True, text=True,
    ).stdout.strip()


class HostAdmission:
    """The host retains its lease across an uncertain SDK result."""

    def __init__(self, path):
        self.stream = path.open("w+b")
        self.stream.write(b"0")
        self.stream.flush()
        self.stream.seek(0)
        lock_byte(self.stream)

    def settle(self, helper_state):
        if helper_state == "stopped":
            unlock_byte(self.stream)

    def confirm_shutdown(self, helper):
        if not helper.exited():
            raise RuntimeError("The host must keep admission closed while the helper is live.")
        self.settle("stopped")

    def close(self):
        self.stream.close()


class WorkspaceTrustTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.fake_core_ids = count()

    def fixture(self, *steps):
        fake = fake_core()
        # Windows can still hold the previous executable after the transport has drained.
        binary = self.root / f"{fake.stem}-{next(self.fake_core_ids)}{fake.suffix}"
        install_sidecar(fake, binary, {"stdin": "on_demand", "steps": steps}, "observed.jsonl")
        client = Client()
        client._core = binary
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
            async with self.core_scope():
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
                                    side_effect=lambda *args: self.scoped_transport(*args, watchdog_seconds=1))):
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


    async def test_host_admission_survives_loss_until_live_helper_exits(self):
        lease, store = self.root / "host-admission", self.root / "config"
        store.write_bytes(b"original")
        host = HostAdmission(lease)
        self.addCleanup(host.close)
        client = self.fixture(
            {"emit": HELLO}, {"read_stdin": {"lines": 1}},
            {"spawn": {"hold_ms": 20000, "ready": "live", "release": "release", "done": "done"}},
        )
        self.addCleanup((self.root / "release").touch)
        with patch("agent_subprocess._client.CoreTransport",
                   side_effect=lambda *args: self.scoped_transport(*args, watchdog_seconds=1)):
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust(
                    "codex", self.root, maintenance_window=True, consent=True, preview_token=TOKEN)
        result = failed.exception.result
        self.assertEqual((result.mutation_state, result.helper_state), ("unknown", "unconfirmed"))
        records = read_observations(self.root / "observed.jsonl")
        helper = ProcessHandle(next(event["child_pid"] for event in records if event["event"] == "spawned"))
        self.addCleanup(helper.close)
        host.settle(result.helper_state)
        self.assertFalse(helper.exited())
        self.assertEqual(host_writer(lease, store), "denied")
        self.assertEqual(store.read_bytes(), b"original")
        with self.assertRaises(RuntimeError):
            host.confirm_shutdown(helper)
        (self.root / "release").touch()
        self.assertTrue(await asyncio.to_thread(eventually, helper.exited, 5))
        host.confirm_shutdown(helper)
        self.assertEqual(host_writer(lease, store), "admitted")
        self.assertEqual(store.read_bytes(), b"competing writer")

    async def test_shared_trust_frames_and_repr(self):
        case = json.loads((REPOSITORY / "protocol/conformance/workspace-trust.json").read_text("utf-8"))
        folder = self.root / case["workspace"]
        folder.mkdir()
        store = self.root / "config"
        store.write_bytes(case["store_before"].encode())
        state = {"stored": "absent", "effective": "undecided"}
        data = {"operation_id": "fixed", "provider": "codex"}
        preview = {**data, **case["preview"]}
        preview["report"] = dict(workspace=str(folder), profile=str(self.root),
                                 disposition=preview.pop("disposition"), prior=state, current=state,
                                 preview_token=TOKEN)
        options = dict(maintenance_window=True)
        with patch("agent_subprocess._trust.uuid4") as identifier:
            identifier.return_value.hex = "fixed"
            async with self.core_scope():
                client = self.fixture({"emit": HELLO}, {"read_stdin": {"lines": 1}}, {"check_frame": True},
                                      {"emit": {"type": "finished", "workspace_trust": preview}})
                result = await client.grant_workspace_trust("codex", folder, dry_run=True, **options)
            self.assertEqual((result.report.workspace, result.report.preview_token), (str(folder), TOKEN))
            for sensitive in (str(folder), str(self.root), TOKEN):
                self.assertNotIn(sensitive, repr(result))
                self.assertNotIn(sensitive, repr(result.report))

            for key, frame in (("refused", None), ("cancelled", case["cancel"])):
                terminal = {"type": "finished", "workspace_trust": {**data, **case[key]}}
                steps = [{"emit": HELLO}, {"read_stdin": {"lines": 1}}]
                if frame is not None:
                    steps += [{"touch": "written"}, {"read_stdin": {"lines": 1}}]
                async with self.core_scope():
                    client = self.fixture(*steps, {"emit": terminal})
                    with patch.object(_core.CoreTransport, "_write", autospec=True,
                                      side_effect=_core.CoreTransport._write) as writes:
                        task = asyncio.create_task(client.grant_workspace_trust(
                            "codex", folder, consent=True, preview_token=TOKEN, **options))
                        if frame is not None:
                            self.assertTrue(await wait_for_path(self.root / "written", 5))
                            task.cancel()
                        with self.assertRaises(WorkspaceTrustError) as failed:
                            await task
                observed = failed.exception.result
                for field in ("outcome", "mutation_state", "helper_state"):
                    self.assertEqual(getattr(observed, field), case[key][field])
                self.assertEqual(observed.reason, case[key]["error"]["reason"])
                if frame is not None:
                    self.assertIn(frame, [json.loads(call.args[1]) for call in writes.call_args_list])
                else:
                    self.assertEqual(store.read_bytes(), case["store_before"].encode())

        operation = TrustOperation("codex", folder, "grant", 10, True, False,
                                   True, TOKEN, (str(folder / "executable"),), operation_id="fixed")
        for sensitive in (str(folder), TOKEN, "executable="):
            self.assertNotIn(sensitive, repr(operation))
        operation.action, operation.dry_run = case["invalid_request"]["action"], True
        with self.assertRaises(WireError):
            operation.frame(10)
        operation.action = "grant"
        operation.accept(json.dumps(HELLO).encode())
        with self.assertRaises(WireError):
            operation.accept(json.dumps({
                "type": "finished", "workspace_trust": {**preview, **case["invalid_success"]},
            }).encode())
