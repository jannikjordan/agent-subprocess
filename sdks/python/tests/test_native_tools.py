"""Native tool negotiation and refusals through the public SDK."""

from datetime import datetime, timezone
import json
from pathlib import Path
import unittest
from unittest.mock import patch

from agent_subprocess import (
    Client,
    Prompt,
    ProviderInfo,
    RunRequest,
    RunSettingError,
    SessionError,
    SessionRequest,
)
from agent_subprocess._wire import InboundFrames, MissingCoreFeature, WireError, prepare_run


class NativeToolTest(unittest.IsolatedAsyncioTestCase):
    async def test_configured_routes_refuse_before_core_launch(self):
        client = Client()
        run = RunRequest("codex", ".", Prompt.text("Synthetic."), permissions="user_cli",
                         workspace_trusted=True, native_tools=["image_generation"])
        with patch("agent_subprocess._client.CoreTransport", side_effect=AssertionError("run reached launch")):
            with self.assertRaises(RunSettingError) as run_error:
                await client.run(run)
        session = SessionRequest(provider="codex", cwd=".", workspace_trusted=True,
                                 native_tools=["image_generation"])
        with patch("agent_subprocess._session_api.CoreTransport", side_effect=AssertionError("session reached launch")):
            with self.assertRaises(SessionError) as session_error:
                await client.open_session(session)
        self.assertEqual(run_error.exception.code, "unsupported_setting")
        self.assertEqual(session_error.exception.code, "unsupported_setting")
        for field in ("tool", "reason", "remedy"):
            self.assertEqual(getattr(run_error.exception, field), getattr(session_error.exception, field))
        self.assertEqual(run_error.exception.reason, "configured")

    async def test_discovery_matches_refusal_and_freezes_the_selection(self):
        tools = ["web_search"]
        request = RunRequest("codex", ".", Prompt.text("Synthetic."), session="persistent", native_tools=tools)
        tools.clear()
        self.assertEqual(request.native_tools, ("web_search",))

        with patch("agent_subprocess._client.CoreTransport", side_effect=AssertionError("run reached launch")):
            with self.assertRaises(RunSettingError) as refused:
                await Client().run(request)
        checks = {row.name: row for row in ProviderInfo("codex").feature_status(operation="run", session="persistent")}
        status = checks["web_search"]
        self.assertFalse(status.available)
        self.assertEqual(status.reason, "unverified")
        self.assertEqual(status.message, refused.exception.message)
        self.assertEqual(status.remedy, refused.exception.remedy)
        self.assertEqual(checks["web_fetch"].reason, "unmapped")
        self.assertEqual(checks["codex_memories"].reason, "deferred")

    def test_search_discovery_marks_live_evidence_pending(self):
        from test_operation_discovery import BITS, entry

        info = entry("claude", bits=(*BITS, "native_tools"))
        checks = dict(dict(info._feature_checks)["run"])
        checks["route_checks"] = (*checks["route_checks"], ("prompt_only/ephemeral/web_search", None))
        object.__setattr__(info, "_feature_checks", (("run", tuple(checks.items())),))
        statuses = {row.name: row for row in info.feature_status(operation="run")}
        self.assertTrue(statuses["web_search"].available)
        self.assertIs(statuses["web_search"].live_verified, False)
        self.assertIn("effective_tools", statuses["web_search"].deferred_checks)
        mixed = {row.name: row for row in info.feature_status(operation="run", selected=("output_schema",))}
        self.assertFalse(mixed["web_search"].available)

    async def test_codex_restricted_search_refuses_before_core_launch(self):
        for permissions in ("prompt_only", "workspace_read"):
            with self.subTest(permissions=permissions):
                request = RunRequest("codex", ".", Prompt.text("Never sent."),
                                     permissions=permissions, native_tools=["web_search"])
                with patch("agent_subprocess._client.CoreTransport", side_effect=AssertionError("run reached launch")):
                    with self.assertRaises(RunSettingError) as refused:
                        await Client().run(request)
                error = refused.exception
                self.assertEqual((error.code, error.tool, error.reason),
                                 ("unsupported_setting", "web_search", "unverified"))
                self.assertIn("verify that the local exec tool is absent", error.message)

    def test_artifact_metadata_is_decoded_only_for_an_image_destination(self):
        request = RunRequest("codex", ".", Prompt.text("Synthetic."), native_tools=["image_generation"],
                             artifact_dir=Path.cwd())
        _, opt_ins = prepare_run("run", request, None)
        hello = json.dumps({
            "type": "hello", "protocol": 1, "core_version": "0.8.0",
            "features": ["native_tools", "image_generation"],
        }).encode()
        path = Path.cwd() / "unique-published-dir" / "example.png"
        finished = json.dumps({
            "type": "finished",
            "result": {
                "run_id": "run", "provider": "codex", "status": "succeeded", "text": "", "error": None,
                "artifacts": [{"path": str(path), "media_type": "image/png", "byte_count": 16}],
            },
        }).encode()

        legacy = InboundFrames("run", "codex")
        legacy.accept(hello)
        with self.assertRaises(WireError):
            legacy.accept(finished)

        frames = InboundFrames("run", "codex", opt_ins)
        frames.accept(hello)
        result = frames.accept(finished).result
        self.assertEqual(result.artifacts[0].path, path)
        self.assertEqual(result.artifacts[0].media_type, "image/png")
        self.assertEqual(result.artifacts[0].byte_count, 16)

    @staticmethod
    def _image_frames(features, **request):
        request = RunRequest("codex", ".", Prompt.text("Synthetic."), **request)
        frames = InboundFrames("run", "codex", prepare_run("run", request, None)[1])
        frames.accept(json.dumps({
            "type": "hello", "protocol": 1, "core_version": "0.8.0", "features": features,
        }).encode())
        return frames

    @staticmethod
    def _failed(**error):
        return json.dumps({"type": "finished", "result": {
            "run_id": "run", "provider": "codex", "status": "failed", "text": None,
            "error": {"message": "Synthetic.", **error},
        }}).encode()

    def test_an_older_core_gets_no_image_request(self):
        with self.assertRaises(MissingCoreFeature) as refused:
            self._image_frames(["native_tools"], native_tools=["image_generation"], artifact_dir=Path.cwd())
        self.assertEqual(refused.exception.tool, "image_generation")

    def test_the_image_limit_carries_its_reset_time(self):
        frames = self._image_frames(["native_tools", "image_generation"],
                                    native_tools=["image_generation"], artifact_dir=Path.cwd())
        error = frames.accept(self._failed(
            code="quota_exceeded", tool="image_generation", reason="image_limit", remedy="Wait.",
            resets_at="2030-03-17T17:46:40+00:00",
        )).result.error
        self.assertEqual(error.resets_at, datetime(2030, 3, 17, 17, 46, 40, tzinfo=timezone.utc))

    def test_image_failures_nobody_asked_for_are_refused(self):
        image = {"native_tools": ["image_generation"], "artifact_dir": Path.cwd()}
        unsolicited = (
            ({}, {"code": "image_generation_failed"}),
            ({}, {"code": "quota_exceeded", "resets_at": "2030-03-17T17:46:40+00:00"}),
            (image, {"code": "quota_exceeded", "resets_at": "2030-03-17T17:46:40+00:00"}),
        )
        for request, error in unsolicited:
            with self.subTest(error=error, request=sorted(request)):
                frames = self._image_frames(["native_tools", "image_generation"], **request)
                with self.assertRaises(WireError):
                    frames.accept(self._failed(**error))

    def test_quota_tool_details_need_an_image_destination(self):
        frames = self._image_frames(["native_tools", "image_generation"], native_tools=["web_search"])
        with self.assertRaises(WireError):
            frames.accept(self._failed(code="quota_exceeded", tool="image_generation",
                                       reason="image_limit", remedy="Wait."))

    def test_image_discovery_needs_the_route_minimum_and_names_what_is_deferred(self):
        from test_operation_discovery import BITS, entry

        def status(version, bits=("native_tools", "image_generation")):
            info = entry("codex", bits=(*BITS, *bits))
            checks = dict(dict(info._feature_checks)["run"])
            checks["version"] = version
            checks["route_checks"] = (*checks["route_checks"], ("prompt_only/ephemeral/image_generation", None))
            object.__setattr__(info, "_feature_checks", (("run", tuple(checks.items())),))
            return {row.name: row for row in info.feature_status(operation="run")}["image_generation"]

        with patch("agent_subprocess._client.CoreTransport", side_effect=AssertionError("started")):
            found = status("codex-cli 0.180.0")
            newer = status("codex-cli 9.0.0")
            old = status("codex-cli 0.179.9")
            old_core = status("codex-cli 0.180.0", bits=("native_tools",))
        self.assertEqual((old_core.available, old_core.reason), (False, "worker"))
        self.assertTrue(found.available and newer.available)
        self.assertIs(found.live_verified, True)
        self.assertEqual(found.minimum_version, "0.180.0")
        self.assertLessEqual({"account", "effective_settings", "model_catalog", "mcp", "image_quota"},
                             set(found.deferred_checks))
        self.assertFalse(old.available)
        self.assertEqual(old.minimum_version, "0.180.0")

    def test_template_discovery_needs_both_parts(self):
        from test_operation_discovery import BITS, entry

        def rows(bits=("native_tools", "image_generation", "image_input"), generation=None, provider="codex", **kwargs):
            info = entry(provider, bits=(*BITS, *bits))
            checks = dict(dict(info._feature_checks)["run"])
            checks["version"] = "codex-cli 0.180.0"
            checks["route_checks"] = (*checks["route_checks"], ("prompt_only/ephemeral/image_generation", generation),
                                      ("prompt_only/ephemeral/image_input", None))
            object.__setattr__(info, "_feature_checks", (("run", tuple(checks.items())),))
            return {row.name: row for row in info.feature_status(
                operation="run", native_tools=["image_generation"], **kwargs)}

        for asked in ({}, {"selected": ("image_input",)}):
            found = rows(**asked)
            images = found["image_input"]
            self.assertTrue(images.available, images.message)
            self.assertIs(images.live_verified, True)
            self.assertIsNone(images.message)
            self.assertIn("image_validation", images.deferred_checks)
            self.assertIn("image_quota", images.deferred_checks)
        both = rows(selected=("image_input",))["image_generation"]
        self.assertTrue(both.available)
        self.assertIs(both.live_verified, True)
        self.assertIs(rows()["image_generation"].live_verified, True)
        self.assertFalse(rows(bits=("native_tools", "image_generation"))["image_input"].available)
        self.assertEqual(rows(generation="Refused here.", selected=("image_input",))["image_generation"].message,
                         "Refused here.")
        for closed in ({"provider": "claude"}, {"session": "persistent"}, {"selected": ("image_input", "output_schema")},
                       {"selected": ("image_input", "usage_headroom")}):
            self.assertFalse(rows(**closed)["image_input"].available, closed)

    def test_a_receipt_of_the_combination_adds_its_floor_and_the_live_claim(self):
        from agent_subprocess import _protocol_tables as tables
        from agent_subprocess._run_rules import host_os
        from test_operation_discovery import BITS, entry

        def images(minimum, version):
            rows = tuple(row if row[0] != "image_generation_with_images" or row[2] != host_os()
                         else (*row[:6], minimum) for row in tables.ADMISSION_ROUTES)
            info = entry("codex", bits=(*BITS, "native_tools", "image_generation", "image_input"))
            checks = dict(dict(info._feature_checks)["run"])
            checks["version"] = version
            checks["route_checks"] = (*checks["route_checks"], ("prompt_only/ephemeral/image_generation", None),
                                      ("prompt_only/ephemeral/image_input", None))
            object.__setattr__(info, "_feature_checks", (("run", tuple(checks.items())),))
            with patch.object(tables, "ADMISSION_ROUTES", rows):
                return {row.name: row for row in info.feature_status(
                    operation="run", native_tools=["image_generation"])}["image_input"]

        unproven = images(None, "codex-cli 0.180.0")
        self.assertEqual((unproven.available, unproven.live_verified), (True, False))
        self.assertIn("no live test", unproven.message)
        found = images((0, 181, 0), "codex-cli 0.181.0")
        self.assertEqual((found.available, found.live_verified, found.minimum_version), (True, True, "0.181.0"))
        old = images((0, 181, 0), "codex-cli 0.180.0")
        self.assertEqual((old.available, old.live_verified, old.minimum_version), (False, False, "0.181.0"))

    def test_empty_list_keeps_the_legacy_request_bytes(self):
        legacy = RunRequest("codex", ".", Prompt.text("Synthetic."))
        explicit = RunRequest("codex", ".", Prompt.text("Synthetic."), native_tools=[])
        self.assertEqual(prepare_run("test", legacy, None), prepare_run("test", explicit, None))
