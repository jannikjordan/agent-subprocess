"""Public and wire admission for subscription thresholds and image input."""

import base64
from dataclasses import replace
import json
import os
from pathlib import Path
import pickle
import struct
import sys
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
import zlib

from _repository import CURRENT, OLDER_CORE, host_os
from agent_subprocess import Client, ImageInput, Prompt, RunRequest, RunSettingError, Session
from agent_subprocess import _protocol_tables as _tables
from agent_subprocess._operations.requests import RunOperation, _request_frame
from agent_subprocess._settings import read_run
from agent_subprocess._codec.inbound import InboundFrames
from agent_subprocess._codec.errors import MissingCoreFeature, WireError
from agent_subprocess._codec.run_request import prepare_run
from _binaries import real_core
from _scenarios import install_fake, launches, observations


def png(width=1, height=1, *, depth=8, color=0, extra=(), zlib_suffix=b"", pixels=None):
    """Build a synthetic PNG with a grayscale or indexed raster."""
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    header = struct.pack(">IIBBBBB", width, height, depth, color, 0, 0, 0)
    raster = zlib.compress(pixels if pixels is not None else bytes(1 + (width * depth + 7) // 8) * height)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + b"".join(chunk(*entry) for entry in extra) + chunk(b"IDAT", raster + zlib_suffix) + chunk(b"IEND", b""))


def line(payload):
    return json.dumps(payload, separators=(",", ":")).encode() + b"\n"


def hello(*features):
    return line({"type": "hello", "protocol": 1, "core_version": "0.11.0", "features": features})


def finished(code=None, **extra):
    return line({"type": "finished", "result": {
        "provider": "claude", "run_id": "test", "status": "succeeded" if code is None else "failed",
        "text": "OK" if code is None else None, "error": None if code is None else {"code": code, "message": "Synthetic."},
        **extra,
    }})


class ImageConstructors(unittest.TestCase):
    def qualified_linux_path(self, path):
        from agent_subprocess._image_input import _local

        for component in (*reversed(path.parents), path):
            fd = os.open(component, os.O_PATH | os.O_NOFOLLOW)
            try:
                if not _local(fd):
                    return False
            except ValueError:
                return False
            finally:
                os.close(fd)
        return True

    def test_snapshot_bounds_old_prompt_and_payload_repr(self):
        buffer = bytearray(b"secret")
        image = ImageInput.from_bytes(buffer)
        buffer[:] = b"edited"
        self.assertEqual(image.data, b"secret")
        self.assertNotIn("secret", repr(image))
        self.assertNotIn("secret", repr(Prompt.text("Another secret.", images=[image])))
        self.assertEqual(pickle.loads(pickle.dumps(image)), image)
        old = object.__new__(Prompt)
        old.__setstate__(["old"])
        self.assertEqual(old, Prompt.text("old"))
        with self.assertRaises(ValueError):
            ImageInput(bytes(1_048_577))
        with self.assertRaises(ValueError):
            ImageInput.from_bytes(memoryview(bytearray(2_097_154))[::2])
        with self.assertRaises(ValueError):
            Prompt.text(" ", images=[image])
        with self.assertRaises(ValueError):
            Prompt.text("x", images=[ImageInput(bytes(1_048_576)), ImageInput(bytes(200_000))])

        class Deceptive:
            def __len__(self):
                return 0
            def __iter__(self):
                for _ in range(5):
                    yield image
                raise AssertionError("Iteration must stop at five items.")

        with self.assertRaises(ValueError):
            Prompt.text("x", images=Deceptive())

    def test_paths_reject_special_and_symlink_sources(self):
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            path = Path(temp, "source")
            path.write_bytes(b"synthetic path")
            if sys.platform == "linux":
                qualified = self.qualified_linux_path(path)
            else:
                qualified = sys.platform == "win32"
            if qualified:
                self.assertEqual(ImageInput.from_path(path).data, b"synthetic path")
            else:
                with self.assertRaises(ValueError):
                    ImageInput.from_path(path)
            path.write_bytes(bytes(1_048_577))
            with self.assertRaises(ValueError):
                ImageInput.from_path(path)
            if os.name == "posix":
                link = path.with_name("link")
                link.symlink_to(path)
                with self.assertRaises((ValueError, OSError)):
                    ImageInput.from_path(link)
                fifo = path.with_name("fifo")
                os.mkfifo(fifo)
                with self.assertRaises(ValueError):
                    ImageInput.from_path(fifo)
            else:
                for unsafe in (r"\\server\share\input.png", r"C:\NUL", r"C:\safe.png:stream"):
                    with self.assertRaises(ValueError):
                        ImageInput.from_path(unsafe)

    def test_linux_rejects_remote_mount_before_inode_metadata(self):
        from agent_subprocess import _image_input

        with (patch.object(_image_input.os, "O_PATH", 0x200000, create=True),
              patch.object(_image_input.os, "O_NOFOLLOW", 0x20000, create=True),
              patch.object(_image_input.os, "open", side_effect=[100, 101]) as pin,
              patch.object(_image_input.os, "close"),
              patch.object(_image_input.os, "fstat") as metadata,
              patch.object(_image_input, "_filesystem", side_effect=[0xEF53, 0x6969]) as mount):
            with self.assertRaisesRegex(ValueError, "local filesystem"):
                _image_input._read_linux(("remote", "image"))
        self.assertEqual(pin.call_count, 2)
        self.assertEqual(mount.call_count, 2)
        metadata.assert_not_called()

    def test_linux_mount_query_uses_the_pinned_descriptor(self):
        import ctypes
        from agent_subprocess import _image_input

        def syscall(number, request, result, size, flags):
            fields = ctypes.cast(request, ctypes.POINTER(ctypes.c_uint32))
            output = ctypes.cast(result, ctypes.POINTER(ctypes.c_uint64))
            self.assertEqual((number.value, fields[0], fields[1], fields[4], size.value, flags),
                             (457, 32, 90, 1, 512, 1))
            output[1] = 1
            output[3] = 0xEF53
            return 0

        with (patch.object(_image_input.os, "uname", create=True,
                           return_value=type("Host", (), {"machine": "aarch64"})()),
              patch.object(_image_input.ctypes, "CDLL") as libc):
            libc.return_value.syscall.side_effect = syscall
            self.assertTrue(_image_input._local(90))
            libc.return_value.syscall.side_effect = None
            libc.return_value.syscall.return_value = -1
            with self.assertRaisesRegex(ValueError, "Use ImageInput.from_bytes"):
                _image_input._local(90)

    @unittest.skipUnless(sys.platform == "linux", "Linux metadata-only traversal")
    def test_strict_path_rejects_replaced_or_growing_leaf(self):
        from agent_subprocess import _image_input

        fstat = os.fstat
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            path = Path(temp, "source")
            path.write_bytes(b"synthetic path")
            if not self.qualified_linux_path(path):
                self.skipTest("The worktree lacks qualified descriptor-based statmount support")
            for replace_file in (True, False):
                inode = path.stat().st_ino
                changed = False

                def change_leaf(fd):
                    nonlocal changed
                    opened = fstat(fd)
                    if opened.st_ino == inode and not changed:
                        changed = True
                        if replace_file:
                            path.rename(path.with_name("old"))
                            path.write_bytes(b"synthetic path")
                        else:
                            with path.open("ab") as target:
                                target.write(bytes(1_048_576))
                    return opened

                with patch.object(_image_input.os, "fstat", change_leaf), self.assertRaises(ValueError):
                    ImageInput.from_path(path)


class ProtocolAdmission(unittest.TestCase):
    def test_independent_hello_bits(self):
        for opt_in, hello_feature in (("max_used_percent", "image_input"), ("images", "usage_headroom")):
            with self.subTest(opt_in=opt_in), self.assertRaises(MissingCoreFeature) as caught:
                InboundFrames("test", "claude", frozenset({opt_in})).accept(hello(hello_feature))
            self.assertEqual((caught.exception.code, caught.exception.message), ("core_error", OLDER_CORE))

    def test_guard_readings_are_ordered_requested_and_consistent(self):
        reading = {"kind": "session", "used_percent": 85, "window_minutes": 300, "resets_at": "2030-01-01T00:00:00Z"}

        def inbound(*opt, policy="refuse"):
            result = InboundFrames("test", "claude", frozenset(opt),
                                   thresholds={"session": 80, "weekly": 90} if opt else None,
                                   on_unavailable=policy)
            result.accept(hello(*CURRENT))
            return result

        accepted = inbound("max_used_percent").accept(finished("usage_headroom", usage_readings=[reading]))
        self.assertEqual(accepted.result.usage_readings[0].used_percent, 85)
        for frame in (
            finished("usage_headroom"),
            finished("usage_unavailable", usage_readings=[reading]),
            finished("usage_headroom", usage_readings=[reading, reading]),
            finished("usage_headroom", usage_readings=[{**reading, "window_minutes": 301}]),
            finished("usage_headroom", usage_readings=[{**reading, "resets_at": None}]),
            finished(None, usage_readings=[reading]),
        ):
            with self.assertRaises(WireError):
                inbound("max_used_percent").accept(frame)
        # A reported window that cannot be verified refuses under both policies.
        for policy in ("refuse", "allow"):
            refused = inbound("max_used_percent", policy=policy).accept(finished("usage_unavailable"))
            self.assertEqual(refused.result.error.code, "usage_unavailable")
        with self.assertRaises(WireError):
            inbound().accept(finished("usage_headroom", usage_readings=[reading]))

    def test_image_cleanup_companion(self):
        error = {"code": "image_cleanup_failed", "reason": "process_unsettled"}
        for opt, code, payload in (
            ((), "image_cleanup_failed", error),
            (("images",), None, error),
            (("images",), "image_cleanup_failed", {**error, "path": "/synthetic"}),
        ):
            frames = InboundFrames("test", "claude", frozenset(opt))
            frames.accept(hello(*CURRENT))
            with self.assertRaises(WireError):
                frames.accept(finished(code, image_cleanup_error=payload))
        for code, status in (
            ("image_cleanup_failed", "failed"), ("timeout", "timed_out"), ("cancelled", "cancelled")
        ):
            frames = InboundFrames("test", "claude", frozenset({"images"}))
            frames.accept(hello(*CURRENT))
            frame = json.loads(finished(code, image_cleanup_error=error))
            frame["result"]["status"] = status
            result = frames.accept(line(frame)).result
            self.assertEqual(result.error.code, code)
            self.assertEqual(result.image_cleanup_error.reason, "process_unsettled")

    def test_codex_request_and_result_with_images(self):
        stills = (png(), png(2, 2))
        request = RunRequest("codex", Path.cwd(), Prompt.text("x", images=tuple(map(ImageInput.from_bytes, stills))))
        frame, opt_ins = prepare_run("test", request, None)
        sent = json.loads(frame)
        self.assertEqual((sent["provider"], sent["prompt"], opt_ins), ("codex", "x", frozenset({"images"})))
        self.assertEqual([base64.b64decode(image["data"], validate=True) for image in sent["images"]], list(stills))
        frames = InboundFrames("test", "codex", opt_ins)
        frames.accept(hello(*CURRENT))
        result = frames.accept(finished(provider="codex", actual_model="gpt-fixture")).result
        self.assertEqual((result.provider, result.status, result.text, result.actual_model),
                         ("codex", "succeeded", "OK", "gpt-fixture"))

    def test_sdk_exact_frame_cap_with_images(self):
        # A legal prompt of escaped control characters and a large executable
        # operand fill the final frame with its fixed-width deadline slot.
        images = (ImageInput.from_bytes(bytes(1_048_576)),)
        request = RunRequest("claude", Path.cwd(), Prompt.text("\x01" * 1_048_576, images=images))
        operation = RunOperation("test", request, ("/synthetic", "x"), tags_fit=None)
        size = len(_request_frame(operation).data)
        operand = "x" * (1 + 8 * 1024 * 1024 - size)
        operation = replace(operation, executable=("/synthetic", operand))
        self.assertEqual(len(_request_frame(operation).data), 8 * 1024 * 1024)
        with self.assertRaises(WireError):
            _request_frame(replace(operation, executable=("/synthetic", operand + "x")))


class PublicAdmission(unittest.IsolatedAsyncioTestCase):
    async def test_entry_bounds_a_forged_prompt_before_encoding(self):
        image = ImageInput.from_bytes(b"synthetic")
        reads = []

        class FakeSequence:
            def __len__(self):
                return 0

            def __iter__(self):
                for _ in range(5):
                    reads.append(None)
                    yield image
                raise AssertionError("A sixth image was read.")

        class DerivedPrompt(Prompt):
            pass

        prompt = DerivedPrompt.text("Synthetic.")
        object.__setattr__(prompt, "images", FakeSequence())
        request = RunRequest("claude", Path.cwd(), prompt, model="haiku")
        with self.assertRaises(RunSettingError) as direct:
            Session(request, None)
        with self.assertRaises(RunSettingError) as run:
            await Client().run(request)
        with self.assertRaises(RunSettingError) as start:
            async with Client().start(request):
                self.fail("An invalid image sequence opened a session.")
        self.assertEqual([error.exception.code for error in (direct, run, start)], ["invalid_request"] * 3)
        self.assertEqual(len(reads), 15)

    async def test_thresholds_snapshot_and_argument_precedence(self):
        thresholds = {"session": 80}
        request = RunRequest("claude", Path.cwd(), Prompt.text("x"), max_used_percent=thresholds)
        snapshot = read_run(request, True).request
        thresholds["session"] = 60
        self.assertIn(b'"session":80.0', prepare_run("test", snapshot, None)[0])
        for bad in ({"session": True}, {"session": float("nan")}, {"weekly": -1}, {"unknown": 10}):
            candidate = replace(request, max_used_percent=bad, permissions="user_cli", workspace_trusted=True)
            with self.assertRaises(RunSettingError) as raised:
                await Client().run(candidate)
            self.assertEqual(raised.exception.code, "invalid_request")
        with self.assertRaises(RunSettingError):
            Session(replace(request, max_used_percent={}, on_unavailable="maybe"), None)
        with self.assertRaises(RunSettingError) as raised:
            async with Client().start(replace(request, permissions="user_cli", workspace_trusted=True)):
                self.fail("An excluded request opened a handle.")
        self.assertEqual(raised.exception.code, "limit_unsupported")

    def guard_open(self, provider):
        """Whether the bundled evidence opens the weekly guard on this system."""
        return any(row[:3] == ("usage_headroom", provider, host_os()) and row[5] == "weekly" and row[6]
                   for row in _tables.ADMISSION_ROUTES)

    async def check_guard(self, provider, path, scenario, inference):
        """Run once below, once above and once without the requested window."""
        client = Client(executables={provider: install_fake(path, provider, scenario)})
        request = RunRequest(provider, path, Prompt.text("Synthetic."), model="haiku" if provider == "claude" else None,
                             max_used_percent={"weekly": 80})
        if not self.guard_open(provider):
            for policy in ("refuse", "allow"):
                closed = await client.run(replace(request, on_unavailable=policy))
                self.assertEqual(closed.error.code, "limit_unsupported")
            self.assertEqual(launches(path, provider), [])
            return
        for thresholds, policy, code, readings, prompts in (
            ({"weekly": 80}, "refuse", None, ["weekly"], 1),
            ({"weekly": 39}, "allow", "usage_headroom", ["weekly"], 0),
            ({"session": 80}, "refuse", "usage_unavailable", [], 0),
            ({"session": 80}, "allow", None, [], 1),
        ):
            with self.subTest(thresholds=thresholds, policy=policy):
                before = inference()
                result = await client.run(replace(request, max_used_percent=thresholds, on_unavailable=policy))
                self.assertEqual(result.error and result.error.code, code)
                self.assertEqual([reading.kind for reading in result.usage_readings], readings)
                self.assertEqual(inference() - before, prompts)

    async def test_claude_guard_reads_its_usage_before_the_prompt(self):
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            path = Path(temp).resolve()
            (path / ".claude").mkdir()
            week = {"utilization": 40, "resets_at": "2031-01-01T00:00:00Z"}
            (path / ".claude.json").write_text(json.dumps({
                "oauthAccount": {"accountUuid": "synthetic-account", "organizationUuid": "synthetic-organization",
                                 "emailAddress": "user@example.test", "organizationName": "Synthetic",
                                 "profileFetchedAt": 1_700_000_000_000},
                "cachedUsageUtilization": {"accountUuid": "synthetic-account", "fetchedAtMs": int(time.time() * 1000),
                                           "utilization": {"seven_day": week}},
            }))

            def reply(id, response):
                return {"send": {"type": "control_response",
                                 "response": {"subtype": "success", "request_id": id, "response": response}}}

            script = [
                {"expect": {"type": "control_request", "request_id": "initialize"}},
                reply("initialize", {"account": {"email": "user@example.test", "organization": "Synthetic",
                                                 "subscriptionType": "max", "apiProvider": "firstParty"},
                                     "stored_login_organization_uuid": "synthetic-organization"}),
                {"expect": {"type": "control_request", "request_id": "usage"}},
                reply("usage", {"rate_limits_available": True, "rate_limits": {"seven_day": week}}),
                {"expect": {"type": "user"}},
                {"send": {"type": "system", "subtype": "init", "session_id": "synthetic", "tools": [],
                          "mcp_servers": [], "apiKeySource": "none", "permissionMode": "dontAsk"}},
                {"send": {"type": "result", "subtype": "success", "is_error": False, "result": "OK", "num_turns": 1,
                          "session_id": "synthetic"}},
            ]
            scenario = {
                "version": "999.0.0 (Claude Code)",
                "account": {"result": {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
                                       "subscriptionType": "max", "configDirectory": str(path / ".claude")}},
                "session": {"script": script},
            }

            def inference():
                return sum((entry.get("received") or {}).get("type") == "user" for entry in observations(path, "claude"))

            with patch.dict(os.environ, {"HOME": str(path), "USERPROFILE": str(path),
                                         "CLAUDE_CONFIG_DIR": str(path / "conflicting"),
                                         "ANTHROPIC_CONFIG_DIR": str(path / "conflicting"),
                                         "ANTHROPIC_PROFILE": "conflicting"}):
                await self.check_guard("claude", path, scenario, inference)

    async def test_codex_guard_reads_its_usage_before_exec(self):
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            path = Path(temp)
            account = {
                "account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": True,
                "workspaceRouting": {"chatgptAccountId": "synthetic", "backendOrigin": "https://chatgpt.com",
                                     "accountRoutingOverride": "NO_CONSTRAINT"},
            }
            auth = {"authMethod": "chatgpt", "requiresOpenaiAuth": True}
            config = {"config": {"model_provider": "openai", "chatgpt_base_url": "https://chatgpt.com/backend-api/"},
                      "origins": {}}
            quota = {"accountId": "synthetic", "rateLimits": {"limitId": "codex", "primary": {
                "windowDurationMins": 10080, "usedPercent": 40, "resetsAt": 1_950_000_000,
            }}}

            def rpc(id, method, result, **request):
                return [{"expect": {"id": id, "method": method, **request}},
                        {"send": {"id": id, "result": result}}]

            script = [
                *rpc(1, "initialize", {}, params={"capabilities": {"experimentalApi": True}}),
                {"expect": {"method": "initialized"}},
                *rpc(2, "account/read", account, params={"refreshToken": False}),
                *rpc(3, "getAuthStatus", auth, params={"includeToken": False, "refreshToken": False}),
                *rpc(4, "config/read", config, params={"includeLayers": False}),
                *rpc(5, "config/read", config, params={"includeLayers": False, "cwd": str(path.resolve())}),
                *rpc(6, "account/read", account),
                *rpc(7, "account/rateLimits/read", quota),
                *rpc(8, "account/read", account),
                *rpc(9, "getAuthStatus", auth),
                {"expect_eof": True},
            ]
            script[13]["exact"] = True  # Rate-limit requests carry no params.
            scenario = {"version": "codex-cli 999.0.0", "session": {"script": script}, "run": {"steps": [
                {"read_stdin": {"expect": "Synthetic."}},
                {"emit": {"type": "item.completed", "item": {"id": "answer", "type": "agent_message", "text": "OK"}}},
                {"emit": {"type": "turn.completed"}},
            ]}}

            def inference():
                return sum(entry["kind"] == "run" and "argv" in entry for entry in launches(path, "codex"))

            await self.check_guard("codex", path, scenario, inference)

    async def test_image_refusal_through_all_entry_points(self):
        real_core()
        media = RunRequest("codex", Path.cwd(), Prompt.text("x", images=[ImageInput.from_bytes(b"bad")]))
        # The open route reads the media. A closed one is refused before that.
        self.assertEqual((await Client().run(media)).error.code, "invalid_request")
        request = replace(media, max_used_percent={"weekly": 90})
        self.assertEqual((await Client().run(request)).error.code, "unsupported_input")
        claude = replace(media, provider="claude", model="haiku")
        for excluded in (
            replace(media, permissions="user_cli", workspace_trusted=True),
            replace(media, output_schema={"type": "object"}),
            replace(claude, permissions="user_cli", workspace_trusted=True),
            replace(claude, max_used_percent={"weekly": 90}),
            replace(claude, output_schema={"type": "object"}),
        ):
            self.assertEqual((await Client().run(excluded)).error.code, "unsupported_input")
        for model in (None, "sonnet", "opus", "claude-synthetic", "sonnet[1m]"):
            self.assertEqual((await Client().run(replace(claude, model=model))).error.code, "invalid_request")
        async with Client().start(request) as session:
            self.assertEqual((await session.wait()).error.code, "unsupported_input")
        session = Session(request, None)
        self.assertEqual((await session.wait()).error.code, "unsupported_input")


class CoreAdmission(unittest.TestCase):
    def request(self, data):
        request = {"type": "run", "run_id": "test", "provider": "codex", "cwd": str(Path.cwd()),
                   "prompt": "Synthetic.", "permissions": "prompt_only", "deadline_seconds": 10,
                   # Windows counts a path as absolute only with a drive.
                   "executable": [str(Path("/missing").absolute())], "images": [{"data": data}]}
        return request

    def raw(self, frame):
        with subprocess.Popen([real_core()], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as core:
            self.assertEqual(json.loads(core.stdout.readline())["type"], "hello")
            core.stdin.write(frame)
            core.stdin.flush()
            result = json.loads(core.stdout.readline())["result"]
            core.stdin.close()
            core.wait(timeout=10)
        return result

    def test_envelope_before_closed_route_and_decode(self):
        for data in ("AB==", "AA", "A A=", "", "AA==\n"):
            self.assertEqual(self.raw(line(self.request(data)))["error"]["code"], "invalid_request")
        for frame in (
            line({**self.request("AA=="), "images": []}),
            line(self.request("AA==")).replace(b'"data":"AA=="', b'"data":"AA==","data":"AA=="'),
            line({**self.request("AA=="), "on_unavailable": "bogus"}),
            line(self.request("AA==")).replace(b'"images":', b'"max_used_percent":{"session":80,"session":20},"images":'),
        ):
            self.assertEqual(self.raw(frame)["error"]["code"], "invalid_request")
        # The usage guard closes the image route, so nothing decodes the media.
        closed = {**self.request("AA=="), "max_used_percent": {"weekly": 90}}
        self.assertEqual(self.raw(line(closed))["error"]["code"], "unsupported_input")
        self.assertEqual(self.raw(line(self.request("AA==")))["error"]["message"],
                         "An image is malformed or outside the supported media limits.")
        guarded = self.request("AA==")
        del guarded["images"]
        guarded.update(permissions="user_cli", workspace_trusted=True, max_used_percent={"weekly": 85})
        self.assertEqual(self.raw(line(guarded))["error"]["code"], "limit_unsupported")


    def test_raw_frame_cap_includes_the_newline(self):
        # A closed route: its refusal shows that the frame itself was accepted.
        body = line({**self.request("AA=="), "max_used_percent": {"weekly": 90}})
        at_cap = body[:-1] + b" " * (8 * 1024 * 1024 - len(body)) + b"\n"
        self.assertEqual(self.raw(at_cap)["error"]["code"], "unsupported_input")
        oversized = subprocess.run([real_core()], input=b" " + at_cap, capture_output=True, timeout=10)
        self.assertEqual(oversized.returncode, 2)
        self.assertEqual(len(oversized.stdout.splitlines()), 1)

    def test_contained_decoder_png_and_malformed_media(self):
        def validate(*files):
            payload = line([{"data": base64.b64encode(data).decode()} for data in files])
            return subprocess.run([real_core(), "--validate-images"], input=payload, capture_output=True, timeout=10)
        portrait = png(1080, 1920)
        high_depth = png(100, 100, depth=16)
        tiny_jpeg = base64.b64decode(
            "/9j/4AAQSkZJRgABAQAASABIAAD/wAARCAACAAIDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL"
            "/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0"
            "NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5"
            "usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL"
            "/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygp"
            "KjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3"
            "uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9sAQwACAgICAgIDAgIDBQMDAwUGBQUFBQYIBgYGBgYI"
            "CggICAgICAoKCgoKCgoKDAwMDAwMDg4ODg4PDw8PDw8PDw8P/9sAQwECAgIEBAQHBAQHEAsJCxAQEBAQEBAQEBAQEBAQEBAQ"
            "EBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ/90ABAAB/9oADAMBAAIRAxEAPwD9YP2b/AfgfUv2ePhdqOo+HdOu"
            "ru68LaJLNNLaQvJJI9jCzO7MpLMxJJJOSeTXtH/Ctvh3/wBCtpX/AIAwf/EVwX7MX/Jtnwm/7FLQf/SCGvcaAP/Z"
        )
        outcome = validate(portrait, tiny_jpeg, high_depth, portrait)
        self.assertEqual(outcome.returncode, 0, outcome.stderr)
        self.assertEqual(json.loads(outcome.stdout), ["image/png", "image/jpeg", "image/png", "image/png"])
        palette = ((b"PLTE", b"\x00\x00\x00"),)
        self.assertEqual(validate(png(color=3, depth=1, extra=palette)).returncode, 0)
        for bad in (portrait[:-1], portrait + portrait, tiny_jpeg[:-1], tiny_jpeg * 2, png(4097, 1),
                    png(4096, 1025), png(zlib_suffix=zlib.compress(b"another raster")), png(extra=((b"acTL", b"\0" * 8),)), png(extra=((b"tRNS", b"\0"),)),
                    png(extra=palette), png(color=3, depth=1, extra=((b"PLTE", b"\0" * 4),)),
                    png(color=3, depth=1, extra=palette, pixels=b"\0\x80"),
                    png(extra=((b"zTXt", b"secret"),)), png(extra=((b"tEXt", b"name\0v"),))[:-1] + b"\0"):
            with self.subTest(size=len(bad)):
                self.assertEqual(validate(bad).returncode, 3)
