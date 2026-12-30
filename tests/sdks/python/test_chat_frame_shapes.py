"""The `open_session` frame of each shape a chat setting can have, against literals,
and against the check frame that the same public call wrote first.

The literal tests start nothing: the operation reads the settings and encodes the frame.
"""

import asyncio
import json
import unittest
from pathlib import Path
from types import MappingProxyType

from _scenarios import wait_until
from agent_subprocess import AppToolsServers, Client, RunSettingError, SessionRequest
from agent_subprocess._operations.requests import SessionOperation
from agent_subprocess._protocol_tables import EVENT_WINDOW_BYTES, EVENT_WINDOW_FRAMES
from test_chat_check import ChatFixture, answer
from test_core_check import _EOF, _LINE, refusal
from test_run_frame_shapes import CLI, SERVER, UUID, WORK, P, S, app, assert_same_settings, Moving, changing, raising

BASE = {"type": "open_session", "session_ref": "s1", "provider": "codex", "cwd": WORK, "permissions": "user_cli",
        "workspace_trusted": True, "approval_mode": "ask"}
APP = {"type": "open_session", "session_ref": "s1", "provider": "claude", "cwd": WORK, "permissions": "app_tools",
       "session": "ephemeral"}


def frame(executable=None, **settings) -> dict:
    fields = {"provider": "codex", "cwd": WORK, "workspace_trusted": True, **settings}
    operation = SessionOperation("s1", SessionRequest(**fields), executable)
    operation.check_frame()  # reads the settings once, as before every chat
    sent = json.loads(operation.frame())
    assert sent.pop("event_window") == {"frames": EVENT_WINDOW_FRAMES, "bytes": EVENT_WINDOW_BYTES}
    return sent


class ChatFrameShapeTest(unittest.TestCase):
    def assert_frames(self, base, rows):
        for name, settings, members in rows:
            with self.subTest(name):
                # The text distinguishes 80 from 80.0.
                self.assertEqual(json.dumps(frame(**settings), sort_keys=True),
                                 json.dumps({**base, **members}, sort_keys=True))

    def test_each_setting_shape_is_written_as_listed(self):
        self.assert_frames(BASE, (
            ("defaults", {}, {}),
            ("str subclasses", {"provider": S("codex"), "cwd": S(WORK), "model": S("gpt-5-codex"),
                                "effort": S("low"), "approval_mode": S("plan"), "title": S("Synthetic")},
             {"model": "gpt-5-codex", "model_literal": False, "effort": "low", "approval_mode": "plan", "title": "Synthetic"}),
            ("Path cwd", {"cwd": Path(WORK)}, {}),
            ("PathLike cwd", {"cwd": P(S(WORK))}, {}),
            ("launcher", {"executable": [P(CLI), S("--x")]}, {"executable": [CLI, "--x"]}),
            ("resume", {"resume_session_id": S(UUID)}, {"resume_session_id": UUID}),
            ("ephemeral", {"session": S("ephemeral")}, {"session": "ephemeral"}),
            ("full access", {"approval_mode": "full_access", "acknowledge_unrestricted": True},
             {"approval_mode": "full_access", "acknowledge_unrestricted": True}),
            ("no acknowledgement", {"acknowledge_unrestricted": False}, {}),
            ("deadlines", {"startup_timeout_seconds": 30, "turn_deadline_seconds": 30.5,
                           "approval_timeout_seconds": 30, "idle_close_seconds": 80},
             {"startup_timeout_seconds": 30, "turn_deadline_seconds": 30.5, "approval_timeout_seconds": 30,
              "idle_close_seconds": 80}),
            ("environment list", {"env_passthrough": ["AWS_PROFILE", S("HTTPS_PROXY")]},
             {"env_passthrough": ["AWS_PROFILE", "HTTPS_PROXY"]}),
            ("trust", {"trust_workspace": False}, {"trust_workspace": False}),
            ("policy", {"approval_policy": "auto_deny", "session": "ephemeral"},
             {"approval_policy": "auto_deny", "policy_decision": True, "session": "ephemeral"}),
        ))

    def test_app_tool_shapes_are_written_as_listed(self):
        claude = {"provider": "claude", "permissions": "app_tools", "workspace_trusted": False, "session": "ephemeral"}
        server = {"command": SERVER, "args": ["--x"], "allowed_tools": ["ping"]}
        self.assert_frames(APP, (
            ("one server", {**claude, "app_tools": app(S("--x"))}, {"app_tools": server}),
            ("named servers", {**claude, "app_tools": AppToolsServers({S("one"): app("--x")})},
             {"app_tools": {"servers": [["one", server]]}}),
            ("system prompt", {**claude, "app_tools": app("--x"), "system_prompt": S("Be brief.")},
             {"app_tools": server, "system_prompt": "Be brief."}),
        ))


class ChatSnapshotTest(ChatFixture, unittest.IsolatedAsyncioTestCase):
    """What `open_session` carries is what was checked, whatever the caller's
    objects do between the two frames."""

    async def frames_of(self, request, executables=None, change=lambda: None):
        self.script(_LINE, {"touch": "asked"}, {"wait_for_file": "go", "timeout_ms": 30_000}, answer(), _LINE)
        # A client reads the core path when it is made, so only after `script`.
        opening = asyncio.create_task(Client(executables=executables).open_session(request))
        self.assertTrue(await wait_until(self.core.with_name("asked").exists, 15))
        change()
        self.core.with_name("go").touch()
        async with asyncio.timeout(15):
            session = await opening
            [event async for event in session.events()]
            await self.transports[0].closed()
        check, opened = self.sent()
        return check, opened

    async def test_values_the_caller_changes_after_the_check_are_not_sent(self):
        names = ["AWS_PROFILE"]
        check, opened = await self.frames_of(self.request(env_passthrough=names), change=lambda: names.append("MORE"))
        assert_same_settings(self, check, opened)
        self.assertEqual(opened["env_passthrough"], ["AWS_PROFILE"])

    async def test_a_path_that_changes_is_read_once(self):
        path = Moving()
        check, opened = await self.frames_of(self.request(cwd=path))
        assert_same_settings(self, check, opened)
        self.assertEqual(path.reads, 1)

    async def test_a_getter_that_raises_is_a_value_the_core_refuses(self):
        for name in ("provider", "title", "env_passthrough"):
            with self.subTest(name):
                self.script(_LINE, answer(refusal=refusal("setting")), _EOF)
                request = raising(SessionRequest, name, ValueError("Synthetic getter."), provider="codex",
                                  cwd=self.root, workspace_trusted=True)
                with self.assertRaisesRegex(RunSettingError, "Synthetic refusal."):
                    await self.opening(request)
                check, = self.sent()
                self.assertEqual(check["selection"][name], {"$invalid": True})

    async def test_a_request_subclass_is_not_built_again(self):
        request = changing(SessionRequest, "title", provider="codex", cwd=self.root, workspace_trusted=True)
        check, opened = await self.frames_of(request)
        assert_same_settings(self, check, opened)
        self.assertEqual(request.built, 1)

    async def test_the_launcher_is_looked_up_by_the_provider_that_is_checked(self):
        class Lying(str):
            def __hash__(self):
                return 0

        check, opened = await self.frames_of(self.request(provider=Lying("codex")),
                                             {"codex": CLI})
        self.assertEqual((check["executable"], opened["executable"]), ([CLI], [CLI]))


if __name__ == "__main__":
    unittest.main()
