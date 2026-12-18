"""Trust frames and transport uncertainty through the public SDK."""

import asyncio
import json
import os
import subprocess
import sys
import tomllib
import unittest
from itertools import count
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, needs_debug_core, real_core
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



def make_trust_profile(path):
    """Match the core's owner-only claim directory permissions."""
    if sys.platform != "win32":
        path.mkdir(mode=0o700)
        return
    # Windows mkdir mode is ignored by Python 3.11. The trust sidecar requires
    # an explicit owner SID and rejects grants to other SIDs, including administrators.
    subprocess.run(
        [
            str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"),
            "-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference = 'Stop'; "
            "$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; "
            "$security = [System.Security.AccessControl.DirectorySecurity]::new(); "
            '$security.SetSecurityDescriptorSddlForm("O:${sid}D:P(A;OICI;FA;;;${sid})"); '
            "[void][System.IO.Directory]::CreateDirectory($env:AGENT_SUBPROCESS_TEST_PROFILE, $security)",
        ],
        env={**os.environ, "AGENT_SUBPROCESS_TEST_PROFILE": str(path)},
        check=True, timeout=120,
    )

class NativeWorkspaceTrustTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    """Run trust maintenance through the actual Rust transaction and native adapters."""

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def native(self, provider, default_profile=False):
        core = real_core()
        workspace = self.root / ('work.with."quote\\and.ü' if sys.platform != "win32" else "work.with.ü")
        workspace.mkdir()
        (self.root / "undecided-sibling").mkdir()
        profile = self.root / "profile"
        make_trust_profile(profile)
        (self.root / "policy").mkdir()
        make_trust_profile(self.root / "elsewhere")
        mode = profile / "fixture-mode"
        mode.write_text("normal", encoding="utf-8")
        script = self.root / "app-server.py"
        source = Path(__file__).with_name("_trust_app_server.py").read_text("utf-8")
        if provider == "claude":
            source = (
                "import sys\n"
                "assert sys.argv[1:] == ['--version']\n"
                "print('2.1.360 (Claude Code)')\n"
            )
        script.write_text(source, encoding="utf-8")
        executable = str(Path(sys.executable).resolve())
        client = Client(executables={provider: (executable, str(script))})
        client._core = core
        self.enterContext(patch.dict("os.environ", {
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
            "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI": executable,
            "HOME": str(self.root / "elsewhere"),
            "USERPROFILE": str(self.root / "elsewhere"),
            "CODEX_HOME": str(profile),
            "CLAUDE_CONFIG_DIR": str(profile),
        }))
        if default_profile:
            os.environ.pop("CLAUDE_CONFIG_DIR")
            profile = self.root / "elsewhere"
        store = profile / ("config.toml" if provider == "codex" else ".claude.json")
        store.touch(mode=0o600)
        return client, workspace, store, mode

    @needs_debug_core
    async def test_native_codex_whole_layer_preview_grant_revoke_and_inverse(self):
        client, workspace, store, mode = self.native("codex")
        sibling = self.root / "undecided-sibling"
        sibling_config = sibling / ".codex"
        sibling_config.mkdir()
        (workspace / ".codex").mkdir()
        (workspace / ".codex/config.toml").write_text('model = "target-marker"\n', encoding="utf-8")
        (sibling_config / "config.toml").write_text('model = "sibling-marker"\n', encoding="utf-8")
        key = json.dumps(str(workspace), ensure_ascii=False)
        denied = str(self.root / "denied-directory")
        denial = f'[projects.{json.dumps(denied, ensure_ascii=False)}]\ntrust_level = "untrusted"\n'
        original = '# preserve this comment\nmodel = "fixture"\n[projects]\n' + denial
        store.write_text(original, encoding="utf-8", newline="\r\n")
        options = {"maintenance_window": True}
        result = await client.inspect_workspace_trust("codex", workspace, **options)
        self.assertEqual(result.report.current.effective, "undecided")
        for _ in range(2):
            preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
            if _ == 0:
                store.write_text(original + "# external\n", encoding="utf-8", newline="\r\n")
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.grant_workspace_trust("codex", workspace, consent=True,
                                                       preview_token=preview.report.preview_token, **options)
                self.assertEqual(failed.exception.result.reason, "workspace_trust_preview")
                self.assertIn(b"# external", store.read_bytes())
                store.write_text(original, encoding="utf-8", newline="\r\n")
                preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
            events = store.parent / "helper-events.jsonl"
            events.unlink()
            changed = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                        preview_token=preview.report.preview_token, **options)
            self.assertEqual(changed.report.current.stored, "trusted")
            records = [json.loads(line) for line in events.read_text("utf-8").splitlines()]
            self.assertEqual([(event["event"], event["helper"]) for event in records
                              if event["event"] in ("start", "write", "exit")],
                             [("start", 0), ("exit", 0), ("start", 1), ("write", 1),
                              ("exit", 1), ("start", 2), ("exit", 2)])
            self.assertIn({"event": "read", "helper": 2, "cwd": str(sibling), "model": "fixture"}, records)
            self.assertIn({"event": "read", "helper": 2, "cwd": str(workspace), "model": "target-marker"}, records)
            self.assertEqual(tomllib.loads(store.read_text("utf-8")), {
                "model": "fixture", "projects": {
                    str(workspace): {"trust_level": "trusted"}, denied: {"trust_level": "untrusted"},
                },
            })
            self.assertIn(b"# preserve this comment\r\n", store.read_bytes())
            reverse = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
            revoked = await client.revoke_workspace_trust("codex", workspace, consent=True,
                                                          preview_token=reverse.report.preview_token, **options)
            self.assertEqual(revoked.report.current.stored, "absent")
            self.assertEqual(tomllib.loads(store.read_text("utf-8")), tomllib.loads(original))
        self.assertTrue((store.parent / "known-side-effect").is_file())
        store.write_text(original + f'[projects.{key}]\ntrust_level = "trusted"\nother = 17\n', encoding="utf-8")
        before = store.read_bytes()
        for bad in ("managed", "missing", "unknown", "origin", "old"):
            mode.write_text(bad, encoding="utf-8")
            with self.assertRaises(WorkspaceTrustError):
                await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
            self.assertEqual(store.read_bytes(), before)
        mode.write_text("conflict", encoding="utf-8")
        preview = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.revoke_workspace_trust("codex", workspace, consent=True,
                                               preview_token=preview.report.preview_token, **options)
        self.assertEqual(failed.exception.result.mutation_state, "verified_unchanged")
        self.assertEqual(store.read_bytes(), before)
        mode.write_text("normal", encoding="utf-8")
        preview = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
        await client.revoke_workspace_trust("codex", workspace, consent=True,
                                           preview_token=preview.report.preview_token, **options)
        self.assertEqual(tomllib.loads(store.read_text("utf-8"))["projects"], {
            str(workspace): {"other": 17}, denied: {"trust_level": "untrusted"},
        })
        alias = json.dumps(str(workspace) + "/", ensure_ascii=False)
        for malformed in (b"malformed = [", f"[projects.{alias}]\n".encode()):
            store.write_bytes(malformed)
            with self.assertRaises(WorkspaceTrustError):
                await client.inspect_workspace_trust("codex", workspace, **options)
            self.assertEqual(store.read_bytes(), malformed)

    @needs_debug_core
    @unittest.skipIf(sys.platform == "win32", "Windows replacement remains unqualified")
    async def test_native_claude_lossless_edit_refusals_and_no_change(self):
        client, workspace, store, _ = self.native("claude")
        sentinel = "123456789012345678901234567890.14500"
        key = json.dumps(str(workspace))
        original = f'{{"account":{{"number":{sentinel}}},"projects":{{{key}:{{"untouched":3}}}}}}'
        store.write_text(original, encoding="utf-8")
        options = {"maintenance_window": True}
        (workspace / ".git/objects").mkdir(parents=True)
        (workspace / ".git/refs/heads").mkdir(parents=True)
        (workspace / ".git/HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
        initial = await client.inspect_workspace_trust("claude", workspace, **options)
        original_access = store.stat()
        self.assertEqual(initial.report.current.effective, "undecided")
        for action, expected, disposition in [
            (client.grant_workspace_trust, "trusted", "changed"),
            (client.grant_workspace_trust, "trusted", "no_change"),
            (client.revoke_workspace_trust, "absent", "changed"),
            (client.grant_workspace_trust, "trusted", "changed"),
        ]:
            preview = await action("claude", workspace, dry_run=True, **options)
            self.assertEqual(preview.report.future_linked_checkouts,
                             "may_inherit" if action == client.grant_workspace_trust else None)
            result = await action("claude", workspace, consent=True,
                                  preview_token=preview.report.preview_token, **options)
            self.assertEqual((result.report.current.stored, result.report.disposition), (expected, disposition))
            data = store.read_text("utf-8")
            self.assertIn(sentinel, data)
            access = store.stat()
            self.assertEqual((access.st_uid, access.st_gid, access.st_mode),
                             (original_access.st_uid, original_access.st_gid, original_access.st_mode))
            self.assertEqual(json.loads(data)["projects"][str(workspace)]["untouched"], 3)
        before = store.read_bytes()
        policy = self.root / "policy"
        settings = policy / "managed-settings.json"
        cache = store.parent / "remote-settings.json"
        dropins = policy / "managed-settings.d"
        dropins.mkdir()
        settings.touch()
        cache.write_text('{"showTurnDuration":true}', encoding="utf-8")
        preview = await client.revoke_workspace_trust("claude", workspace, dry_run=True, **options)
        cache.write_text('{"showTurnDuration":false}', encoding="utf-8")
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.revoke_workspace_trust("claude", workspace, consent=True,
                                               preview_token=preview.report.preview_token, **options)
        self.assertEqual(failed.exception.result.reason, "workspace_trust_preview")
        self.assertEqual(store.read_bytes(), before)

        for source, policy_bytes in [
            (settings, b'{"unknownPolicy": true}'),
            (dropins / "10-policy.json", b'{"permissions": {"allow": []}}'),
            (policy / "managed-mcp.json", b'{"mcpServers": {"fixture": {}}}'),
            (cache, b'{"projects": {}}'),
            (cache, b'{"broken": [}'),
            (cache, json.dumps({"showTurnDuration": str(workspace)}).encode()),
        ]:
            source.write_bytes(policy_bytes)
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.revoke_workspace_trust("claude", workspace, dry_run=True, **options)
            self.assertEqual(failed.exception.result.reason, "workspace_trust_managed")
            self.assertEqual(store.read_bytes(), before)
            source.unlink()

        cache.mkdir()
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.inspect_workspace_trust("claude", workspace, **options)
        self.assertEqual(failed.exception.result.reason, "workspace_trust_managed")
        cache.rmdir()
        self.assertEqual(store.read_bytes(), before)

        if sys.platform == "darwin":
            import plistlib

            prefs = self.root / "managed-preferences"
            (prefs / "worker").mkdir(parents=True)
            domain = "com.anthropic.claudecode.plist"
            (prefs / domain).write_bytes(plistlib.dumps({"showTurnDuration": True}, fmt=plistlib.FMT_BINARY))
            await client.inspect_workspace_trust("claude", workspace, **options)
            user_policy = prefs / "worker" / domain
            for data in (plistlib.dumps({"permissions": {"deny": []}}), b"malformed plist"):
                user_policy.write_bytes(data)
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.inspect_workspace_trust("claude", workspace, **options)
                self.assertEqual(failed.exception.result.reason, "workspace_trust_managed")
                self.assertEqual(store.read_bytes(), before)
            user_policy.unlink()

        alias = json.dumps(str(workspace) + "/")
        for malformed in (
            b'{"x":{"dup":1,"dup":2}}', b'{"projects":[]}', b'{"x":',
            f'{{"projects":{{{alias}:{{}}}}}}'.encode(),
        ):
            store.write_bytes(malformed)
            with self.assertRaises(WorkspaceTrustError):
                await client.inspect_workspace_trust("claude", workspace, **options)
            self.assertEqual(store.read_bytes(), malformed)

    @needs_debug_core
    async def test_codex_commit_attestation_and_fresh_failed_readback(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        events = store.parent / "helper-events.jsonl"
        before = b'model = "fixture"\n[projects]\n'
        for fault in ("commit-effective", "commit-origin", "wrong-disk", "wrong-effective"):
            store.write_bytes(before)
            events.unlink(missing_ok=True)
            mode.write_text(fault, encoding="utf-8")
            preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
            events.unlink()
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust("codex", workspace, consent=True,
                                                   preview_token=preview.report.preview_token, **options)
            records = [json.loads(line) for line in events.read_text("utf-8").splitlines()]
            writes = [event for event in records if event["event"] == "write"]
            if fault.startswith("commit-"):
                self.assertEqual(writes, [])
                self.assertEqual(store.read_bytes(), before)
                self.assertEqual(failed.exception.result.mutation_state, "not_started")
            else:
                self.assertEqual(writes, [{"event": "write", "helper": 1}])
                self.assertIn({"event": "start", "helper": 2}, records)
                self.assertEqual(failed.exception.result.mutation_state, "unknown")

        mode.write_text("normal", encoding="utf-8")
        key = json.dumps(str(workspace), ensure_ascii=False)
        store.write_text(f'[projects.{key}]\ntrust_level = "trusted"\n', encoding="utf-8")
        preview = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
        await client.revoke_workspace_trust("codex", workspace, consent=True,
                                           preview_token=preview.report.preview_token, **options)
        self.assertEqual(tomllib.loads(store.read_text("utf-8")), {"projects": {}})
        store.write_bytes(before)
        for index in range(32):
            (self.root / f"sibling-{index}").mkdir()
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.inspect_workspace_trust("codex", workspace, **options)
        self.assertEqual(failed.exception.result.reason, "workspace_trust_unqualified")
        self.assertIn("31 sibling directories", failed.exception.result.message)
        for index in range(129):
            (self.root / f"entry-{index}").touch()
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        self.assertEqual(failed.exception.result.reason, "workspace_trust_unqualified")
        self.assertIn("128 entries", failed.exception.result.message)
        self.assertEqual(store.read_bytes(), before)

    @needs_debug_core
    async def test_codex_revoke_preview_preserves_attached_comments(self):
        client, workspace, store, _ = self.native("codex")
        key = json.dumps(str(workspace), ensure_ascii=False)
        for config in (
            f'# above table\n[projects.{key}]\ntrust_level = "trusted"\n',
            f'[projects.{key}]\ntrust_level = "trusted" # inline\n',
            f'[projects.{key}]\ntrust_level = "trusted" # inline\nother = 17\n',
            f'projects.{key}.trust_level = "trusted" # dotted\n',
        ):
            store.write_text(config, encoding="utf-8")
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.revoke_workspace_trust("codex", workspace, dry_run=True,
                                                    maintenance_window=True)
            self.assertEqual(failed.exception.result.reason, "workspace_trust_config")
            self.assertIn("Move those comments", failed.exception.result.message)
            self.assertEqual(store.read_text("utf-8"), config)

    @needs_debug_core
    async def test_codex_advisory_notifications_and_normalized_user_layer(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        original = 'notify = ["true"]\napproval_policy = "never"\nservice_tier = "fast"\n'
        for behavior in ("normalized", "config-warning", "startup-notice",
                         "after-init-notice", "readback-notice", "readback-nonzero"):
            (store.parent / "helper-events.jsonl").unlink(missing_ok=True)
            mode.write_text(behavior, encoding="utf-8")
            store.write_text(original, encoding="utf-8")
            inspected = await client.inspect_workspace_trust("codex", workspace, **options)
            self.assertEqual(inspected.report.current.stored, "absent")
            preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
            applied = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                         preview_token=preview.report.preview_token, **options)
            self.assertEqual(applied.mutation_state, "verified_changed")
            for key, value in tomllib.loads(original).items():
                self.assertEqual(tomllib.loads(store.read_text("utf-8"))[key], value)

    @needs_debug_core
    async def test_codex_preserves_nonfinite_values(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        for behavior in ("preserve-inf", "rewrite-inf"):
            store.write_text("fixture_float = inf\n", encoding="utf-8")
            mode.write_text(behavior, encoding="utf-8")
            preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
            if behavior == "preserve-inf":
                applied = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                             preview_token=preview.report.preview_token, **options)
                self.assertEqual(applied.mutation_state, "verified_changed")
            else:
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.grant_workspace_trust("codex", workspace, consent=True,
                                                       preview_token=preview.report.preview_token, **options)
                self.assertEqual(failed.exception.result.mutation_state, "unknown")
                self.assertIn("fixture_float = -inf", store.read_text("utf-8"))

    @needs_debug_core
    async def test_codex_can_prune_only_an_implicit_projects_parent(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        mode.write_text("prune-projects", encoding="utf-8")
        key = json.dumps(str(workspace), ensure_ascii=False)
        trust = f'[projects.{key}]\ntrust_level = "trusted"\n'
        for explicit in ("", "[projects]\n", f'projects = {{{key} = {{trust_level = "trusted"}}}}\n'):
            store.write_text(explicit if explicit.startswith("projects =") else explicit + trust,
                             encoding="utf-8")
            preview = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
            if explicit:
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.revoke_workspace_trust("codex", workspace, consent=True,
                                                        preview_token=preview.report.preview_token, **options)
                self.assertEqual(failed.exception.result.mutation_state, "unknown")
            else:
                revoked = await client.revoke_workspace_trust("codex", workspace, consent=True,
                                                              preview_token=preview.report.preview_token, **options)
                self.assertEqual(revoked.mutation_state, "verified_changed")

    @needs_debug_core
    async def test_codex_advisory_startup_keeps_handshake_refusals(self):
        client, workspace, store, mode = self.native("codex")
        events = store.parent / "helper-events.jsonl"
        for behavior in ("startup-request", "startup-wrong-home"):
            events.unlink(missing_ok=True)
            mode.write_text(behavior, encoding="utf-8")
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust("codex", workspace, dry_run=True,
                                                   maintenance_window=True)
            self.assertEqual(failed.exception.result.reason, "workspace_trust_verification_failed")
            self.assertEqual(failed.exception.result.mutation_state, "not_started")
            self.assertNotIn('"event": "read"', events.read_text("utf-8"))
            self.assertEqual(store.read_bytes(), b"")

    @needs_debug_core
    @unittest.skipIf(os.name != "posix", "POSIX signal handling")
    async def test_codex_commit_reply_survives_exit_timeout_after_teardown(self):
        client, workspace, store, mode = self.native("codex")
        mode.write_text("slow-commit", encoding="utf-8")
        options = {"maintenance_window": True}
        events = store.parent / "helper-events.jsonl"
        preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        events.unlink()
        applied = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                     preview_token=preview.report.preview_token, **options)
        self.assertEqual(applied.mutation_state, "verified_changed")
        records = [json.loads(line) for line in events.read_text("utf-8").splitlines()]
        self.assertIn({"event": "commit-settled", "helper": 2}, records)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "darwin", "macOS descendant observation")
    async def test_codex_readback_waits_for_escaped_descendant(self):
        client, workspace, store, mode = self.native("codex")
        mode.write_text("short-escaped-commit", encoding="utf-8")
        options = {"maintenance_window": True}
        events = store.parent / "helper-events.jsonl"
        preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        events.unlink()
        applied = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                     preview_token=preview.report.preview_token, **options)
        self.assertEqual(applied.mutation_state, "verified_changed")
        records = [json.loads(line) for line in events.read_text("utf-8").splitlines()]
        self.assertIn({"event": "descendant-settled", "helper": 2}, records)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "darwin", "macOS descendant observation")
    async def test_codex_escaped_commit_descendant_blocks_readback(self):
        client, workspace, store, mode = self.native("codex")
        mode.write_text("escaped-commit", encoding="utf-8")
        options = {"maintenance_window": True}
        events = store.parent / "helper-events.jsonl"
        done = store.parent / "descendant-exited"
        preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        events.unlink()
        try:
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust("codex", workspace, consent=True,
                                                   preview_token=preview.report.preview_token, **options)
            self.assertEqual(failed.exception.result.mutation_state, "unknown")
            self.assertEqual(failed.exception.result.helper_state, "unconfirmed")
            records = [json.loads(line) for line in events.read_text("utf-8").splitlines()]
            self.assertNotIn({"event": "start", "helper": 2}, records)
        finally:
            async with asyncio.timeout(9):
                while not done.exists():
                    await asyncio.sleep(0.05)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows profile ACL")
    async def test_codex_refuses_inheritable_read_execute_grant_with_remedy(self):
        client, workspace, store, _ = self.native("codex")
        # Model the sandbox ACE with the built-in Users group. The fixture
        # can exercise the ACL gate without provisioning a local account.
        subprocess.run(
            [
                str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"),
                "-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference = 'Stop'; "
                "$path = $env:AGENT_SUBPROCESS_TEST_PROFILE; "
                "$users = [System.Security.Principal.SecurityIdentifier]::new("
                "[System.Security.Principal.WellKnownSidType]::BuiltinUsersSid, $null); "
                "$acl = Get-Acl -LiteralPath $path; "
                "$rule = [System.Security.AccessControl.FileSystemAccessRule]::new("
                "$users, 'ReadAndExecute', 'ContainerInherit,ObjectInherit', 'None', 'Allow'); "
                "$acl.AddAccessRule($rule); "
                "Set-Acl -LiteralPath $path -AclObject $acl",
            ],
            env={**os.environ, "AGENT_SUBPROCESS_TEST_PROFILE": str(store.parent)},
            check=True, timeout=120,
        )
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.inspect_workspace_trust("codex", workspace, maintenance_window=True)
        result = failed.exception.result
        self.assertEqual(result.reason, "workspace_trust_unqualified")
        self.assertEqual(result.mutation_state, "not_started")
        self.assertIn("ACL inheritance disabled", result.message)
        self.assertIn("CODEX_HOME or CLAUDE_CONFIG_DIR", result.message)
        self.assertFalse((store.parent / ".agent-subprocess-config.toml.lock").exists())
        self.assertFalse((store.parent / "helper-events.jsonl").exists())
        self.assertEqual(store.read_bytes(), b"")

    @needs_debug_core
    @unittest.skipIf(os.name != "posix", "POSIX profile directory modes")
    async def test_codex_profile_mode_refusal_names_remedy(self):
        client, workspace, store, _ = self.native("codex")
        store.parent.chmod(0o755)
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.inspect_workspace_trust("codex", workspace, maintenance_window=True)
        self.assertEqual(failed.exception.result.reason, "workspace_trust_unqualified")
        self.assertIn("chmod 700", failed.exception.result.message)

    @needs_debug_core
    async def test_claude_default_cache_blocks_confirmed_apply(self):
        client, workspace, store, _ = self.native("claude", default_profile=True)
        await self.assert_cache_refuses_apply(client, workspace, store, store.parent / ".claude")

    @needs_debug_core
    async def test_claude_override_cache_blocks_confirmed_apply(self):
        client, workspace, store, _ = self.native("claude")
        await self.assert_cache_refuses_apply(client, workspace, store, store.parent)

    async def assert_cache_refuses_apply(self, client, workspace, store, settings):
        settings.mkdir(exist_ok=True)
        store.write_bytes(b"{}")
        options = {"maintenance_window": True}
        preview = await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
        (settings / "remote-settings.json").write_text('{"permissions":{}}', encoding="utf-8")
        if sys.platform == "win32":
            # Apply has a separate platform gate. Exercise the policy lookup
            # through preview, where policy attestation is available.
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
            self.assertEqual(failed.exception.result.code, "unsupported_setting")
            self.assertEqual(failed.exception.result.reason, "workspace_trust_managed")
        entries = set(store.parent.iterdir())
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("claude", workspace, consent=True,
                                               preview_token=preview.report.preview_token, **options)
        expected = "workspace_trust_unqualified" if sys.platform == "win32" else "workspace_trust_managed"
        self.assertEqual(failed.exception.result.code, "unsupported_setting")
        self.assertEqual(failed.exception.result.reason, expected)
        self.assertEqual(failed.exception.result.mutation_state, "not_started")
        self.assertEqual(set(store.parent.iterdir()), entries)
        self.assertEqual(store.read_bytes(), b"{}")

    @needs_debug_core
    async def test_claude_refuses_oversized_edit_without_staging(self):
        client, workspace, store, _ = self.native("claude")
        document = b'{"a":"' + b"x" * (1_048_576 - len(b'{"a":""}')) + b'"}'
        store.write_bytes(document)
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("claude", workspace, dry_run=True, maintenance_window=True)
        self.assertEqual(failed.exception.result.code, "provider_error")
        self.assertEqual(failed.exception.result.reason, "workspace_trust_config")
        self.assertEqual(failed.exception.result.mutation_state, "not_started")
        self.assertEqual(store.read_bytes(), document)
        self.assertEqual(list(store.parent.glob("*.tmp")), [])

    @needs_debug_core
    async def test_claude_refuses_unqualified_replacement_before_staging(self):
        client, workspace, store, _ = self.native("claude")
        store.write_bytes(b"{}")
        options = {"maintenance_window": True}
        if sys.platform == "win32":
            token = TOKEN
        else:
            preview = await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
            token = preview.report.preview_token
            store.chmod(0o640)
        entries = {path.name for path in store.parent.iterdir()}
        if sys.platform == "win32":
            self.assertEqual(entries, {store.name, "fixture-mode"})
        access = store.stat()
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("claude", workspace, consent=True,
                                               preview_token=token, **options)
        self.assertEqual(failed.exception.result.code, "unsupported_setting")
        self.assertEqual(failed.exception.result.reason, "workspace_trust_unqualified")
        self.assertEqual(failed.exception.result.mutation_state, "not_started")
        self.assertEqual({path.name for path in store.parent.iterdir()}, entries)
        self.assertEqual(store.read_bytes(), b"{}")
        self.assertEqual(store.stat().st_mode, access.st_mode)
        self.assertEqual(list(store.parent.glob("*.tmp")), [])
