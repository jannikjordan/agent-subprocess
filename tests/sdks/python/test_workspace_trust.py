"""Trust frames and transport uncertainty through the public SDK."""

import asyncio
import json
import os
import plistlib
import subprocess
import sys
import tomllib
import unittest
from itertools import count
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, needs_debug_core, real_core, require_schema_fixtures
from _process_fixture import ProcessHandle, eventually, lock_byte, unlock_byte
from _repository import REPOSITORY, CURRENT
from _scenarios import ScopedCoreTestMixin, install_sidecar, read_observations, wait_for_path, workspace_directory
from agent_subprocess import Client, WorkspaceTrustError
from agent_subprocess._transport import core_transport as _core_transport
from agent_subprocess._trust import TrustOperation
from agent_subprocess._codec.errors import WireError

TOKEN = "v1:" + "a" * 64
HELLO = {"type": "hello", "protocol": 1, "core_version": "0.8.0", "features": CURRENT}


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


class TrustFixtureTest(unittest.TestCase):
    def test_trust_error_message_limit(self):
        message = "Could not verify access to the replacement."
        envelope = {"type": "finished", "workspace_trust": {
            "operation_id": "fixed", "provider": "claude",
            "outcome": "error", "mutation_state": "not_started", "helper_state": "stopped",
            "error": {"code": "unsupported_setting", "reason": "workspace_trust_unqualified",
                      "message": message},
        }}

        def decode():
            operation = TrustOperation("claude", Path.cwd(), "grant", 10, True, True,
                                       False, None, None, operation_id="fixed")
            operation.accept(json.dumps(HELLO).encode())
            return operation.accept(json.dumps(envelope).encode()).result

        self.assertEqual(decode().message, message)
        envelope["workspace_trust"]["error"]["message"] = "x" * 257
        with self.assertRaises(WireError):
            decode()

    def test_windows_fixture_folds_only_ascii(self):
        from _trust_app_server import swap_ascii_case

        self.assertEqual(swap_ascii_case(r"C:\Work.ü"), r"c:\wORK.ü")

    def test_splits_hard_links_requires_preview_or_change(self):
        state = {"stored": "absent", "effective": "undecided"}
        for disposition, action, dry_run in (
            ("inspected", "inspect", False), ("no_change", "grant", False),
            ("previewed", "grant", True), ("changed", "grant", False),
        ):
            with self.subTest(disposition=disposition):
                folder = Path.cwd()
                operation = TrustOperation(
                    "claude", folder, action, 10, True, dry_run, False, None, None,
                    operation_id="fixed",
                )
                operation.accept(json.dumps(HELLO).encode())
                report = {
                    "workspace": str(folder), "profile": str(folder), "prior": state, "current": state,
                    "disposition": disposition, "splits_hard_links": True,
                }
                if dry_run:
                    report["preview_token"] = TOKEN
                envelope = {"type": "finished", "workspace_trust": {
                    "operation_id": "fixed", "provider": "claude", "outcome": "success",
                    "helper_state": "stopped", "report": report,
                    "mutation_state": "verified_changed" if disposition == "changed" else "verified_unchanged",
                }}
                data = json.dumps(envelope).encode()
                if disposition in {"inspected", "no_change"}:
                    with self.assertRaises(WireError):
                        operation.accept(data)
                else:
                    self.assertTrue(operation.accept(data).result.report.splits_hard_links)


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

    async def test_real_core_refuses_missing_executable(self):
        client = Client(executables={"codex": self.root / "missing"})
        client._core = real_core()
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.inspect_workspace_trust("codex", self.root, maintenance_window=True)
        result = failed.exception.result
        self.assertEqual((result.code, result.reason, result.mutation_state, result.helper_state),
                         ("cli_missing", "workspace_trust_executable", "not_started", "stopped"))

    async def test_missing_hello_bit_rejects_before_request(self):
        client = self.fixture({"emit": {**HELLO, "features": []}}, {"sleep_ms": 200})
        with patch.object(_core_transport.CoreTransport, "_write", side_effect=AssertionError("unexpected write")):
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.inspect_workspace_trust("codex", self.root, maintenance_window=True)
        self.assertEqual(failed.exception.result.code, "core_error")
        self.assertEqual(failed.exception.result.helper_state, "stopped")

    async def test_partial_dispatch_and_lost_terminal_are_unknown(self):
        for partial in (True, False):
            async with self.core_scope():
                with self.subTest(partial=partial):
                    steps = [{"emit": HELLO}, {"read_stdin": {"bytes": 1} if partial else {"lines": 1}}]
                    if not partial:
                        steps.append({"spawn": {"hold_ms": 10000, "ready": "live", "release": "release", "done": "done"}})
                    client = self.fixture(*steps)
                    write = _core_transport.CoreTransport._write

                    def prefix(transport, data):
                        return write(transport, data[:1] if partial else data)

                    try:
                        with (patch.object(_core_transport.CoreTransport, "_write", prefix),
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
        case = json.loads((REPOSITORY / "tests/conformance/workspace-trust.json").read_text("utf-8"))
        folder = self.root / case["workspace"]
        folder.mkdir()
        store = self.root / "config"
        store.write_bytes(case["store_before"].encode())
        state = {"stored": "absent", "effective": "undecided"}
        data = {"operation_id": "fixed", "provider": "codex"}
        preview = {**data, **case["preview"]}
        preview["report"] = dict(workspace=str(folder), profile=str(self.root),
                                 disposition=preview.pop("disposition"), prior=state, current=state,
                                 preview_token=TOKEN, preview_note="Writing can still fail if the disk is full.")
        options = dict(maintenance_window=True)
        with patch("agent_subprocess._trust.uuid4") as identifier:
            identifier.return_value.hex = "fixed"
            async with self.core_scope():
                client = self.fixture({"emit": HELLO}, {"read_stdin": {"lines": 1}}, {"check_frame": True},
                                      {"emit": {"type": "finished", "workspace_trust": preview}})
                result = await client.grant_workspace_trust("codex", folder, dry_run=True, **options)
            self.assertEqual((result.report.workspace, result.report.preview_token), (str(folder), TOKEN))
            self.assertEqual(result.report.preview_note, preview["report"]["preview_note"])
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
                    with patch.object(_core_transport.CoreTransport, "_write", autospec=True,
                                      side_effect=_core_transport.CoreTransport._write) as writes:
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
        # The core judges the combination, so the frame carries it unchanged.
        operation.action, operation.dry_run = case["invalid_request"]["action"], True
        sent = json.loads(operation.frame(10))
        self.assertEqual((sent["action"], sent["dry_run"]), (case["invalid_request"]["action"], True))
        operation.action = "grant"
        operation.accept(json.dumps(HELLO).encode())
        with self.assertRaises(WireError):
            operation.accept(json.dumps({
                "type": "finished", "workspace_trust": {**preview, **case["invalid_success"]},
            }).encode())



def make_trust_profile(path, *, extra_windows_ace="", admin_owner=False):
    """Create the profile with its final ACL before creating any files."""
    if sys.platform != "win32":
        path.mkdir(mode=0o700)
        return
    # Set explicit fixture ACLs independently of the test runner's inherited ACL.
    result = subprocess.run(
        [
            str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"),
            "-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference = 'Stop'; "
            "$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; "
            "$security = [System.Security.AccessControl.DirectorySecurity]::new(); "
            '$owner = if ($env:AGENT_SUBPROCESS_TEST_ADMIN_OWNER -eq "1") { "BA" } else { $sid }; '
            '$sddl = "O:${owner}D:P(A;OICI;FA;;;${sid})" + $env:AGENT_SUBPROCESS_TEST_PROFILE_ACE; '
            "$security.SetSecurityDescriptorSddlForm($sddl); "
            "[void][System.IO.Directory]::CreateDirectory($env:AGENT_SUBPROCESS_TEST_PROFILE, $security); "
            "if ($env:AGENT_SUBPROCESS_TEST_ADMIN_OWNER -eq '1') { "
            "$acl = Get-Acl -LiteralPath $env:AGENT_SUBPROCESS_TEST_PROFILE; "
            "if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544') "
            "{ throw 'Fixture owner is not Administrators' } }",
        ],
        env={
            **os.environ,
            "AGENT_SUBPROCESS_TEST_PROFILE": str(path),
            "AGENT_SUBPROCESS_TEST_PROFILE_ACE": extra_windows_ace,
            "AGENT_SUBPROCESS_TEST_ADMIN_OWNER": str(int(admin_owner)),
        },
        capture_output=True, text=True, errors="replace", timeout=120,
    )
    if result.returncode:
        raise AssertionError(
            f"Profile ACL setup exited with {result.returncode}\n{result.stderr}"
        )


class NativeWorkspaceTrustTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    """Run trust maintenance through the actual Rust transaction and native adapters."""

    @classmethod
    def setUpClass(cls):
        require_schema_fixtures()

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def native(self, provider, default_profile=False, *, extra_windows_ace="", admin_owner=False):
        core = real_core()
        workspace = self.root / ('work.with."quote\\and.ü' if sys.platform != "win32" else "work.with.ü")
        workspace.mkdir()
        (self.root / "undecided-sibling").mkdir()
        profile = self.root / "profile"
        make_trust_profile(profile, extra_windows_ace=extra_windows_ace, admin_owner=admin_owner)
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
    async def test_native_claude_lossless_edit_refusals_and_no_change(self):
        client, workspace, store, _ = self.native("claude")
        sentinel = "123456789012345678901234567890.14500"
        key = json.dumps(workspace.as_posix())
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
            self.assertEqual(json.loads(data)["projects"][workspace.as_posix()]["untouched"], 3)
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
        self.assertIn("refresh remote-settings.json", failed.exception.result.message)
        cache.rmdir()
        self.assertEqual(store.read_bytes(), before)

        if sys.platform == "darwin":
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

        alias = json.dumps(workspace.as_posix() + "/")
        for malformed in (
            b'{"x":{"dup":1,"dup":2}}', b'{"projects":[]}', b'{"x":',
            f'{{"projects":{{{alias}:{{}}}}}}'.encode(),
        ):
            store.write_bytes(malformed)
            with self.assertRaises(WorkspaceTrustError):
                await client.inspect_workspace_trust("claude", workspace, **options)
            self.assertEqual(store.read_bytes(), malformed)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "darwin", "macOS preferences are property lists")
    async def test_claude_preferences_are_converted_in_the_contained_tree(self):
        client, workspace, store, _ = self.native("claude")
        store.write_bytes(b"{}")
        for folder in ("objects", "refs/heads"):
            (workspace / ".git" / folder).mkdir(parents=True)
        (workspace / ".git/HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
        prefs = self.root / "managed-preferences"
        prefs.mkdir()
        (prefs / "com.anthropic.claudecode.plist").write_bytes(plistlib.dumps({"showTurnDuration": True}))
        gate = self.root / "gate"
        gate.mkdir()
        with patch.dict(os.environ, {"AGENT_SUBPROCESS_CORE_TEST_EXIT_GATE": f"plist-convert-cleanup:{gate}"}):
            task = asyncio.create_task(client.inspect_workspace_trust("claude", workspace, maintenance_window=True))
            try:
                self.assertTrue(await wait_for_path(gate / "exited", 20))
            finally:
                (gate / "resume").touch()
                await task

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows alternate streams")
    async def test_claude_preview_refuses_alternate_data_stream(self):
        client, workspace, store, _ = self.native("claude")
        original = b"{}"
        store.write_bytes(original)
        stream = Path(f"{store}:Zone.Identifier")
        stream.write_bytes(b"fixture")
        self.assertEqual(store.read_bytes(), original)
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("claude", workspace, dry_run=True, maintenance_window=True)
        result = failed.exception.result
        self.assertEqual(result.reason, "workspace_trust_unqualified", result.message)
        self.assertIn("alternate data streams", result.message)
        self.assertEqual(result.mutation_state, "not_started", result.message)
        self.assertEqual(store.read_bytes(), original)
        self.assertEqual(stream.read_bytes(), b"fixture")

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows read-only store")
    async def test_claude_readonly_store_refuses_preview_and_apply_without_mutation(self):
        client, workspace, store, _ = self.native("claude")
        original = b"{}"
        store.write_bytes(original)
        options = {"maintenance_window": True}
        preview = await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
        store.chmod(0o444)
        try:
            with self.assertRaises(WorkspaceTrustError) as refused:
                await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
            refusal = refused.exception.result
            self.assertEqual(refusal.reason, "workspace_trust_unqualified", refusal.message)
            self.assertIn("read-only", refusal.message)
            self.assertEqual(refusal.mutation_state, "not_started")
            self.assertIsNone(refusal.report)
            self.assertEqual(list(store.parent.glob("*.tmp")), [])
            with self.assertRaises(WorkspaceTrustError) as failed:
                await client.grant_workspace_trust("claude", workspace, consent=True,
                                                   preview_token=preview.report.preview_token, **options)
            result = failed.exception.result
            self.assertEqual(result.reason, "workspace_trust_unqualified", result.message)
            self.assertIn("read-only", result.message)
            self.assertIn(result.mutation_state, ("not_started", "verified_unchanged"), result.message)
            self.assertEqual(store.read_bytes(), original)
            self.assertEqual(list(store.parent.glob("*.tmp")), [])
        finally:
            store.chmod(0o666)

    @needs_debug_core
    async def test_codex_revoke_verifies_linked_checkout_loses_inherited_trust(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        git = workspace / ".git"
        (git / "objects").mkdir(parents=True)
        (git / "refs").mkdir()
        (git / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
        original = b'model = "fixture"\n'
        store.write_bytes(original)
        mode.write_text("linked-revoke", encoding="utf-8")
        preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        await client.grant_workspace_trust("codex", workspace, consent=True,
                                           preview_token=preview.report.preview_token, **options)
        granted = store.read_bytes()

        linked = self.root / "linked"
        linked.mkdir()
        registration = git / "worktrees" / "linked"
        registration.mkdir(parents=True)
        (registration / "commondir").write_text("../..\n", encoding="utf-8")
        marker = linked / ".git"
        marker.write_text(f"gitdir: {registration.as_posix()}\n", encoding="utf-8")
        (registration / "gitdir").write_text(f"{marker.as_posix()}\n", encoding="utf-8")
        events = store.parent / "helper-events.jsonl"
        events.unlink()

        for stale in (False, True):
            fixture_mode = "linked-revoke-stale" if stale else "linked-revoke"
            if sys.platform == "win32":
                fixture_mode += "-case"
            mode.write_text(fixture_mode, encoding="utf-8")
            preview = await client.revoke_workspace_trust("codex", workspace, dry_run=True, **options)
            if stale:
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.revoke_workspace_trust("codex", workspace, consent=True,
                                                        preview_token=preview.report.preview_token, **options)
                self.assertEqual(failed.exception.result.reason, "workspace_trust_verification_failed")
                self.assertEqual(failed.exception.result.mutation_state, "unknown")
            else:
                result = await client.revoke_workspace_trust("codex", workspace, consent=True,
                                                             preview_token=preview.report.preview_token, **options)
                self.assertEqual(result.mutation_state, "verified_changed")
                self.assertEqual(result.report.current.stored, "absent")
                linked_trust = [
                    event["decision"] for event in map(json.loads, events.read_text("utf-8").splitlines())
                    if event["event"] == "linked-trust"
                ]
                self.assertEqual(linked_trust[0], "trusted")
                self.assertIsNone(linked_trust[-1])
            self.assertEqual(store.read_bytes(), original)
            store.write_bytes(granted)
            events.unlink()

    @needs_debug_core
    async def test_claude_revoke_preserves_the_exact_entry_without_provenance(self):
        client, workspace, store, _ = self.native("claude")
        options = {"maintenance_window": True}
        for original in ({}, {workspace.as_posix(): {}}, {workspace.as_posix(): {"hasTrustDialogAccepted": True}}):
            with self.subTest(original=original):
                store.write_text(json.dumps({"projects": original}), encoding="utf-8")
                prior = store.read_bytes()
                actions = (client.revoke_workspace_trust,)
                if not original.get(workspace.as_posix()):
                    actions = (client.grant_workspace_trust, *actions)
                for action in actions:
                    preview = await action("claude", workspace, dry_run=True, **options)
                    result = await action("claude", workspace, consent=True,
                                          preview_token=preview.report.preview_token, **options)
                    self.assertEqual(result.mutation_state, "verified_changed")
                self.assertEqual(json.loads(store.read_bytes()), {"projects": {workspace.as_posix(): {}}})
                if original == {workspace.as_posix(): {}}:
                    self.assertEqual(store.read_bytes(), prior)

    @needs_debug_core
    async def test_claude_neutral_directory_can_be_inside_home(self):
        client, workspace, store, _ = self.native("claude", default_profile=True)
        settings = store.parent / ".claude"
        safe = store.parent / "AppData" / "Local" / "Temp"
        checkout = store.parent / "checkout" / "Temp"
        project = store.parent / "project" / "Temp"
        for directory in (settings, safe, checkout, project):
            directory.mkdir(parents=True)
        (checkout.parent / ".git").mkdir()
        (project.parent / ".claude").mkdir()
        options = {"maintenance_window": True}
        store.write_bytes(b"{}")
        for directory, refusal in (
            (safe, None), (settings, "provider settings directory"), (workspace, "requested workspace"),
            (checkout, "checkout or Claude project configuration"),
            (project, "checkout or Claude project configuration"),
        ):
            with self.subTest(directory=directory), patch.dict("os.environ", {"TMPDIR": str(directory)}):
                if refusal is None:
                    result = await client.inspect_workspace_trust("claude", workspace, **options)
                    self.assertEqual(result.report.current.stored, "absent")
                else:
                    with self.assertRaises(WorkspaceTrustError) as failed:
                        await client.inspect_workspace_trust("claude", workspace, **options)
                    self.assertIn(refusal, failed.exception.result.message)

    @needs_debug_core
    async def test_claude_native_json_format_survives_grant_and_revoke(self):
        client, workspace, store, _ = self.native("claude")
        key = workspace.as_posix()
        native = {
            "zLast": {"second": ["ü", {"z": 2, "a": 1}], "first": 0},
            "projects": {key: {"zLast": 3, "aFirst": []}, "other": {}},
            "aFirst": False,
        }
        def encode(data, indent, newline, ending, uneven):
            text = json.dumps(data, ensure_ascii=False, indent=indent)
            if uneven:
                text = text.replace('      "aFirst": []', ' \t   "aFirst"\t :[]')
                text = text.replace('      "hasTrustDialogAccepted": true', ' \t   "hasTrustDialogAccepted"\t :true')
            return (text.replace("\n", newline) + ending).encode()

        for indent, newline, ending, uneven in (
            (2, "\n", "", False),
            (2, "\r\n", "\r\n", False),
            ("\t", "\n", "\n", False),
            (2, "\n", "", True),
        ):
            with self.subTest(indent=indent, newline=newline, ending=ending, uneven=uneven):
                original = encode(native, indent, newline, ending, uneven)
                store.write_bytes(original)
                expected = json.loads(original)
                expected["projects"][key]["hasTrustDialogAccepted"] = True
                granted = encode(expected, indent, newline, ending, uneven)
                for action, expected_bytes in [
                    (client.grant_workspace_trust, granted),
                    (client.revoke_workspace_trust, original),
                ]:
                    preview = await action("claude", workspace, dry_run=True, maintenance_window=True)
                    result = await action("claude", workspace, consent=True, maintenance_window=True,
                                          preview_token=preview.report.preview_token)
                    self.assertEqual(result.mutation_state, "verified_changed")
                    self.assertEqual(store.read_bytes(), expected_bytes)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows project keys")
    async def test_claude_windows_legacy_key_is_ignored_and_revoked_only_at_exact_path(self):
        client, workspace, store, _ = self.native("claude")
        options = {"maintenance_window": True}
        legacy = str(workspace)
        key = workspace.as_posix()
        child = str(workspace / "child")
        field = "hasTrustDialogAccepted"
        for canonical, state in (({}, "absent"), ({key: {field: True}}, "trusted"),
                                 ({key: {field: False}}, "denied")):
            with self.subTest(state=state):
                projects = {legacy: {field: True, "keep": 1}, child: {field: True}, **canonical}
                store.write_text(json.dumps({"projects": projects}, indent=2), encoding="utf-8")
                result = await client.inspect_workspace_trust("claude", workspace, **options)
                self.assertEqual(result.report.current.stored, state)
                preview = await client.revoke_workspace_trust("claude", workspace, dry_run=True, **options)
                result = await client.revoke_workspace_trust(
                    "claude", workspace, consent=True, preview_token=preview.report.preview_token, **options,
                )
                self.assertEqual(result.mutation_state, "verified_changed")
                self.assertEqual(result.report.current.stored, "denied" if state == "denied" else "absent")
                projects[legacy].pop(field)
                if state == "trusted":
                    projects[key].pop(field)
                self.assertEqual(json.loads(store.read_bytes())["projects"], projects)

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows project paths")
    async def test_claude_windows_qualifies_request_and_store_spellings(self):
        client, workspace, store, _ = self.native("claude")
        options = {"maintenance_window": True}
        native = str(workspace)
        canonical = workspace.as_posix()
        field = "hasTrustDialogAccepted"
        store.write_text(json.dumps({"projects": {canonical: {field: True}}}), encoding="utf-8")
        result = await client.inspect_workspace_trust("claude", workspace, **options)
        self.assertEqual(result.report.current.stored, "trusted")
        before = store.read_bytes()
        for invalid in (native[0].swapcase() + native[1:], native + "\\", r"\\invalid\share\workspace"):
            with self.subTest(invalid=invalid):
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.inspect_workspace_trust("claude", invalid, **options)
                self.assertEqual(failed.exception.result.reason, "workspace_trust_path")
                self.assertEqual(failed.exception.result.mutation_state, "not_started")
                self.assertEqual(store.read_bytes(), before)
        for alias in (canonical[0].swapcase() + canonical[1:], canonical + "/"):
            with self.subTest(alias=alias):
                before = json.dumps({"projects": {alias: {field: True}}}).encode()
                store.write_bytes(before)
                with self.assertRaises(WorkspaceTrustError) as failed:
                    await client.revoke_workspace_trust("claude", workspace, dry_run=True, **options)
                self.assertEqual(failed.exception.result.reason, "workspace_trust_config")
                self.assertEqual(failed.exception.result.mutation_state, "not_started")
                self.assertEqual(store.read_bytes(), before)

    @needs_debug_core
    async def test_missing_codex_store_is_created_only_on_apply(self):
        await self.assert_missing_store_is_created_only_on_apply("codex")

    @needs_debug_core
    async def test_missing_claude_store_is_created_only_on_apply(self):
        await self.assert_missing_store_is_created_only_on_apply("claude")

    @needs_debug_core
    async def test_missing_claude_profile_stays_absent_until_confirmation(self):
        client, workspace, store, mode = self.native("claude")
        store.unlink()
        mode.unlink()
        store.parent.rmdir()
        options = {"maintenance_window": True}
        preview = await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
        self.assertFalse(store.parent.exists())
        result = await client.grant_workspace_trust(
            "claude", workspace, consent=True, preview_token=preview.report.preview_token, **options,
        )
        self.assertEqual(result.mutation_state, "verified_changed")
        self.assertTrue(store.is_file())

    async def assert_missing_store_is_created_only_on_apply(self, provider):
        client, workspace, store, _ = self.native(provider)
        store.unlink()
        options = {"maintenance_window": True}
        inspected = await client.inspect_workspace_trust(provider, workspace, **options)
        self.assertEqual(inspected.report.prior.stored, "absent")
        preview = await client.grant_workspace_trust(provider, workspace, dry_run=True, **options)
        self.assertFalse(store.exists())
        result = await client.grant_workspace_trust(
            provider, workspace, consent=True, preview_token=preview.report.preview_token, **options,
        )
        self.assertEqual(result.mutation_state, "verified_changed")
        self.assertTrue(store.is_file())
        if os.name == "posix" and provider == "claude":
            self.assertEqual(store.stat().st_mode & 0o777, 0o600)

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
    async def test_codex_escaped_commit_descendant_blocks_readback(self):
        client, workspace, store, mode = self.native("codex")
        options = {"maintenance_window": True}
        events = store.parent / "helper-events.jsonl"
        done = store.parent / "descendant-exited"
        for behavior in ("short-escaped-commit", "escaped-commit"):
            with self.subTest(behavior=behavior):
                events.unlink(missing_ok=True)
                done.unlink(missing_ok=True)
                store.write_bytes(b"")
                mode.write_text(behavior, encoding="utf-8")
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
    async def test_codex_accepts_inherited_read_execute_grant(self):
        client, workspace, store, _ = self.native(
            "codex", extra_windows_ace="(A;OICI;FRFX;;;BU)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        )
        await self.assert_codex_profile_usable(client, workspace)
        self.assertIn(b"trust_level", store.read_bytes())

    @needs_debug_core
    @unittest.skipUnless(sys.platform == "win32", "Windows profile ACL")
    async def test_codex_accepts_administrators_owner_and_sandbox_ace(self):
        result = subprocess.run(
            [
                str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"),
                "-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference = 'Stop'; "
                "$id = [Security.Principal.WindowsIdentity]::GetCurrent(); "
                "$principal = [Security.Principal.WindowsPrincipal]::new($id); "
                "if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { exit 3 }; "
                "$group = [Security.Principal.NTAccount]::new($env:COMPUTERNAME, 'CodexSandboxUsers'); "
                "try { $group.Translate([Security.Principal.SecurityIdentifier]).Value } "
                "catch [Security.Principal.IdentityNotMappedException] { exit 3 }",
            ],
            capture_output=True, text=True, timeout=30,
        )
        if result.returncode == 3:
            self.skipTest("An administrator token and the local CodexSandboxUsers group are required")
        result.check_returncode()
        sandbox = result.stdout.strip()
        self.assertRegex(sandbox, r"^S-1-(?:[0-9]+-)*[0-9]+$")
        client, workspace, _, _ = self.native(
            "codex", admin_owner=True,
            extra_windows_ace=f"(A;OICI;FRFX;;;{sandbox})(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
        )
        await self.assert_codex_profile_usable(client, workspace)

    async def assert_codex_profile_usable(self, client, workspace):
        options = {"maintenance_window": True}
        await client.inspect_workspace_trust("codex", workspace, **options)
        preview = await client.grant_workspace_trust("codex", workspace, dry_run=True, **options)
        result = await client.grant_workspace_trust("codex", workspace, consent=True,
                                                    preview_token=preview.report.preview_token, **options)
        self.assertEqual(result.mutation_state, "verified_changed")
        return preview, result

    @needs_debug_core
    @unittest.skipUnless(os.name == "posix", "POSIX profile modes")
    async def test_codex_accepts_nonprivate_profiles(self):
        client, workspace, store, _ = self.native("codex")
        for mode in (0o755, 0o775, 0o777):
            with self.subTest(mode=oct(mode)):
                store.parent.chmod(mode)
                store.write_bytes(b"")
                store.chmod(0o664)
                await self.assert_codex_profile_usable(client, workspace)

    @needs_debug_core
    @unittest.skipUnless(os.name == "posix", "POSIX symlink fixture")
    async def test_codex_writes_through_symlinked_profile_and_store(self):
        client, workspace, store, _ = self.native("codex")
        actual = store.parent.with_name("actual-profile")
        store.parent.rename(actual)
        store.parent.symlink_to(actual, target_is_directory=True)
        target = self.root / "target.toml"
        (actual / store.name).rename(target)
        (actual / store.name).symlink_to("../target.toml")
        linked = self.root / "linked.toml"
        os.link(target, linked)
        preview, result = await self.assert_codex_profile_usable(client, workspace)
        self.assertTrue(preview.report.splits_hard_links)
        self.assertTrue(result.report.splits_hard_links)
        self.assertEqual(linked.read_bytes(), b"")
        self.assertIn(b"trust_level", target.read_bytes())
        self.assertTrue(store.parent.is_symlink())
        self.assertTrue(store.is_symlink())
        self.assertTrue((target.parent / ".agent-subprocess-target.toml.lock").exists())

    @needs_debug_core
    @unittest.skipUnless(os.name == "posix", "POSIX symlink fixture")
    async def test_claude_initializes_symlink_target_and_reports_hard_link_split(self):
        client, workspace, store, _ = self.native("claude")
        store.unlink()
        actual = store.parent.with_name("actual-profile")
        store.parent.rename(actual)
        store.parent.symlink_to(actual, target_is_directory=True)
        target = self.root / "target.json"
        (actual / store.name).symlink_to("../target.json")
        options = {"maintenance_window": True}
        preview = await client.grant_workspace_trust("claude", workspace, dry_run=True, **options)
        self.assertFalse(target.exists())
        await client.grant_workspace_trust(
            "claude", workspace, consent=True, preview_token=preview.report.preview_token, **options,
        )
        self.assertTrue(store.is_symlink())
        linked = self.root / "linked.json"
        os.link(target, linked)
        original = linked.read_bytes()
        preview = await client.revoke_workspace_trust("claude", workspace, dry_run=True, **options)
        self.assertTrue(preview.report.splits_hard_links)
        result = await client.revoke_workspace_trust(
            "claude", workspace, consent=True, preview_token=preview.report.preview_token, **options,
        )
        self.assertTrue(result.report.splits_hard_links)
        self.assertEqual(linked.read_bytes(), original)
        self.assertNotEqual(target.read_bytes(), original)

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
        entries = set(store.parent.iterdir())
        with self.assertRaises(WorkspaceTrustError) as failed:
            await client.grant_workspace_trust("claude", workspace, consent=True,
                                               preview_token=preview.report.preview_token, **options)
        self.assertEqual(failed.exception.result.code, "unsupported_setting")
        self.assertEqual(failed.exception.result.reason, "workspace_trust_managed")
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
    @unittest.skipUnless(os.name == "posix", "Claude apply requires Unix")
    async def test_claude_accepts_group_writable_profile_and_store(self):
        client, workspace, store, _ = self.native("claude")
        store.write_bytes(b"{}")
        store.chmod(0o664)
        options = {"maintenance_window": True}
        for mode, action in ((0o755, client.grant_workspace_trust),
                             (0o775, client.revoke_workspace_trust)):
            store.parent.chmod(mode)
            preview = await action("claude", workspace, dry_run=True, **options)
            result = await action("claude", workspace, consent=True,
                                  preview_token=preview.report.preview_token, **options)
            self.assertEqual(result.mutation_state, "verified_changed")
            self.assertEqual(store.stat().st_mode & 0o777, 0o664)

    @needs_debug_core
    @unittest.skipUnless(os.name == "posix", "POSIX profile modes")
    async def test_existing_group_writable_lock_keeps_its_mode(self):
        client, workspace, store, _ = self.native("codex")
        store.parent.chmod(0o770)
        lock = store.parent / ".agent-subprocess-config.toml.lock"
        lock.touch()
        lock.chmod(0o664)
        await self.assert_codex_profile_usable(client, workspace)
        self.assertEqual(lock.stat().st_mode & 0o777, 0o664)
