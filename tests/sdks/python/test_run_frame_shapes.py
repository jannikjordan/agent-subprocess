"""The run frame of each shape a setting can have, against literals.

Nothing starts: the operation reads the settings and encodes the frame.
"""

import json
import os
import unittest
from pathlib import Path
from types import MappingProxyType

from agent_subprocess import (AppToolsConfig, AppToolsServers, Prompt, ReportSpec, ReportType, RunRequest)
from agent_subprocess._core_operations import RunOperation

WORK = os.path.abspath("work")
CLI = os.path.abspath("cli")
SERVER = os.path.abspath("server")
UUID = "01234567-89ab-cdef-0123-456789abcdef"


class S(str):
    pass


class P(os.PathLike):
    def __init__(self, text):
        self.text = text

    def __fspath__(self):
        return self.text


BASE = {"type": "run", "run_id": "r1", "provider": "codex", "cwd": WORK, "prompt": "Synthetic.",
        "model": None, "effort": None, "permissions": "prompt_only", "deadline_seconds": 30.0}


def app(*args):
    return AppToolsConfig(SERVER, args, allowed_tools=("ping",))


def frame(executable=None, **settings) -> dict:
    fields = {"provider": "codex", "cwd": WORK, "prompt": Prompt.text("Synthetic."), **settings}
    operation = RunOperation("r1", RunRequest(**fields), executable)
    operation.check_frame(None)  # reads the settings once, as before every run
    return json.loads(operation.prepare(30.0)[0])


class RunFrameShapeTest(unittest.TestCase):
    def test_each_setting_shape_is_written_as_listed(self):
        server = {"command": SERVER, "args": [], "allowed_tools": ["ping"]}
        rows = (
            ("defaults", {}, {}),
            ("str subclasses", {"provider": S("codex"), "cwd": S(WORK), "model": S("gpt-5-codex")},
             {"model": "gpt-5-codex"}),
            ("Path cwd", {"cwd": Path(WORK)}, {}),
            ("PathLike cwd", {"cwd": P(S(WORK))}, {}),
            ("executable str", {"executable": CLI}, {"executable": [CLI]}),
            ("executable Path", {"executable": Path(CLI)}, {"executable": [CLI]}),
            ("launcher list", {"executable": [P(CLI), S("--x")]}, {"executable": [CLI, "--x"]}),
            ("effort", {"effort": S("low")}, {"effort": "low"}),
            ("persistent", {"session": "persistent"}, {"session": "persistent"}),
            ("resume", {"session": "persistent", "resume_session_id": S(UUID)},
             {"session": "persistent", "resume_session_id": UUID}),
            ("answer deltas", {"answer_deltas": True}, {"answer_deltas": True}),
            ("schema proxy", {"output_schema": MappingProxyType({"type": "object"})},
             {"output_schema": {"type": "object"}}),
            ("report list", {"reports": ReportSpec([ReportType("step", {"name": "string"})])},
             {"reports": {"reports": [{"name": "step", "fields": {"name": "string"}}]}}),
            ("native tools list", {"permissions": "workspace_read", "native_tools": ["web_search"]},
             {"permissions": "workspace_read", "native_tools": ["web_search"]}),
            ("artifact Path", {"artifact_dir": Path(WORK)}, {"artifact_dir": WORK}),
            ("max turns", {"max_turns": 3}, {"max_turns": 3}),
            ("int threshold", {"max_used_percent": {"session": 80}},
             {"max_used_percent": {"session": 80.0}, "on_unavailable": "refuse"}),
            ("float thresholds", {"max_used_percent": MappingProxyType({S("session"): 80.0, "weekly": 90.5}),
                                  "on_unavailable": "proceed"},
             {"max_used_percent": {"session": 80.0, "weekly": 90.5}, "on_unavailable": "proceed"}),
            ("one app config", {"permissions": "app_tools", "app_tools": app("--x")},
             {"permissions": "app_tools", "app_tools": {**server, "args": ["--x"], "native_tools": []}}),
            ("server mapping",
             {"permissions": "app_tools",
              "app_tools": AppToolsServers(MappingProxyType({S("one"): app()}), native_tools=["Read"])},
             {"permissions": "app_tools", "app_tools": {"servers": [["one", server]], "native_tools": ["Read"]}}),
            ("system prompt", {"permissions": "app_tools", "app_tools": app(), "system_prompt": S("Be brief.")},
             {"permissions": "app_tools", "app_tools": {**server, "native_tools": []}, "system_prompt": "Be brief."}),
            ("policy", {"approval_policy": "auto_deny", "permissions": "user_cli", "workspace_trusted": True,
                        "approval_timeout_seconds": 30},
             {"approval_policy": "auto_deny", "policy_decision": True, "permissions": "user_cli",
              "workspace_trusted": True, "approval_timeout_seconds": 30}),
        )
        for name, settings, members in rows:
            with self.subTest(name):
                # The text distinguishes 80 from 80.0.
                self.assertEqual(json.dumps(frame(**settings), sort_keys=True),
                                 json.dumps({**BASE, **members}, sort_keys=True))


if __name__ == "__main__":
    unittest.main()
