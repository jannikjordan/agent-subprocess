"""Native tool negotiation and refusals through the public SDK."""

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
from agent_subprocess._wire import InboundFrames, WireError, prepare_run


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
            "type": "hello", "protocol": 1, "core_version": "0.8.0", "features": ["native_tools"],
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

    def test_empty_list_keeps_the_legacy_request_bytes(self):
        legacy = RunRequest("codex", ".", Prompt.text("Synthetic."))
        explicit = RunRequest("codex", ".", Prompt.text("Synthetic."), native_tools=[])
        self.assertEqual(prepare_run("test", legacy, None), prepare_run("test", explicit, None))
