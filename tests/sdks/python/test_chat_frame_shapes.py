"""The `open_session` frame of each shape a chat setting can have, against literals.

Nothing starts: the operation reads the settings and encodes the frame.
"""

import json
import unittest
from pathlib import Path
from types import MappingProxyType

from agent_subprocess import AppToolsServers, SessionRequest
from agent_subprocess._core_operations import SessionOperation
from test_run_frame_shapes import CLI, SERVER, UUID, WORK, P, S, app

BASE = {"type": "open_session", "session_ref": "s1", "provider": "codex", "cwd": WORK, "permissions": "user_cli",
        "workspace_trusted": True, "approval_mode": "ask"}
APP = {"type": "open_session", "session_ref": "s1", "provider": "claude", "cwd": WORK, "permissions": "app_tools",
       "session": "ephemeral"}


def frame(executable=None, **settings) -> dict:
    fields = {"provider": "codex", "cwd": WORK, "workspace_trusted": True, **settings}
    operation = SessionOperation("s1", SessionRequest(**fields), executable)
    operation.check_frame()  # reads the settings once, as before every chat
    return json.loads(operation.frame().legacy)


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
             {"model": "gpt-5-codex", "effort": "low", "approval_mode": "plan", "title": "Synthetic"}),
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


if __name__ == "__main__":
    unittest.main()
