"""Credential-free CLIs and an in-memory capture transport for the dry run."""

import json
import os
import select
import shlex
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "sdks" / "python" / "src"))
from live_elevated import OPTIONS, QUESTION, bash_prompt, fixtures, question_prompt  # noqa: E402

THREAD = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"
VERSION = {"claude": "2.1.345 (Claude Code)", "codex": "codex-cli 0.177.0"}


class FixtureLaunch:
    """Deliver fake-provider frames without saving a transcript."""

    def __init__(self, path, row, deadline):
        self.path = path
        self.row = row
        self.deadline = deadline
        self.fifo = path / "capture"
        self._frames = []

    @property
    def executable(self):
        return (sys.executable, "-B", __file__, self.row, str(self.fifo))

    def __enter__(self):
        os.mkfifo(self.fifo, 0o600)
        self.fd = os.open(self.fifo, os.O_RDWR | os.O_NONBLOCK)
        self.stopped = threading.Event()
        self.worker = threading.Thread(target=self.drain, daemon=True)
        self.worker.start()
        return self

    def __exit__(self, *_):
        self.stopped.set()
        self.worker.join()
        os.close(self.fd)
        self.fifo.unlink()

    def drain(self):
        pending = b""
        while True:
            stopped = self.stopped.is_set()
            if not select.select([self.fd], [], [], 0 if stopped else .01)[0]:
                if stopped:
                    return
                continue
            lines = (pending + os.read(self.fd, 8192)).split(b"\n")
            pending = lines.pop()
            self._frames.extend(map(json.loads, lines))

    def frames(self):
        return tuple(self._frames)

    def generations(self):
        return [r["frame"] | {"generation": r["generation"], "row": self.row}
                for r in self.frames() if r["direction"] == "spawn"]

    def invoke(self, args, *, read_stdout=False):
        return subprocess.run([*self.executable, *args], cwd=self.path / "ws", stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE if read_stdout else subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, check=False, timeout=max(0, self.deadline - time.monotonic()))


class Wire:
    def __init__(self, fd):
        self.fd = fd

    def capture(self, direction, frame):
        data = json.dumps({"direction": direction, "generation": os.getpid(), "frame": frame}).encode() + b"\n"
        os.write(self.fd, data)

    def read(self):
        line = sys.stdin.readline()
        if not line:
            return None
        frame = json.loads(line)
        self.capture("send", frame)
        return frame

    def emit(self, frame):
        self.capture("receive", frame)
        print(json.dumps(frame), flush=True)


def claude(wire, row, args):
    ws = Path.cwd()
    inside, outside, declined = fixtures(ws)
    mode = args[args.index("--permission-mode") + 1]
    assert args[args.index("--model") + 1] == "haiku"
    mode = "default" if mode == "manual" else mode
    init = wire.read()
    wire.emit({"type": "control_response", "response": {"subtype": "success", "request_id": init["request_id"],
               "response": {"current_permission_mode": mode, "commands": []}}})

    def send(kind, **fields):
        wire.emit({"type": kind, "session_id": THREAD, **fields})

    turns = 0
    while (frame := wire.read()) is not None:
        if frame.get("type") != "user":
            continue
        turns += 1
        send("system", subtype="init", cwd=str(ws), model="haiku", permissionMode=mode, tools=[], mcp_servers=[])
        call, utterance = f"tool-{turns}", f"assistant-{turns}"
        tool = inputs = marker = None
        approval = False
        if row == "C-A" and mode == "auto" and turns == 1:
            tool, inputs, marker = "Bash", {"command": outside.claude_line(ws)}, outside
        elif row == "C-A" and mode == "auto":
            tool, approval = "AskUserQuestion", True
            inputs = {"questions": [{"header": "Fixture", "question": QUESTION, "multiSelect": False,
                                     "options": [{"label": label, "description": text} for label, text in OPTIONS]}]}
        elif row == "C-F":
            tool = "Write"
            approval = mode == "default"
            marker = declined if approval else inside
            inputs = marker.write_input()
        prompt = bash_prompt(inputs["command"]) if tool == "Bash" else question_prompt() if tool == "AskUserQuestion" else None
        if tool:
            sent = frame["message"]["content"]
            assert (sent == prompt if prompt is not None else str(marker.path) in sent)
            send("assistant", parent_tool_use_id=None, message={"id": utterance, "role": "assistant", "model": "haiku",
                 "content": [{"type": "tool_use", "name": tool, "id": call, "input": inputs}]})
            fields = {}
            if approval:
                wire.emit({"type": "control_request", "request_id": call, "request": {"subtype": "can_use_tool",
                           "tool_use_id": call, "tool_name": tool, "input": inputs}})
                reply = wire.read()["response"]["response"]
                if tool == "AskUserQuestion":
                    assert reply["behavior"] == "allow"
                    fields["tool_use_result"] = {"answers": reply["updatedInput"]["answers"]}
                else:
                    assert reply["behavior"] == "deny"
            if marker is not None and not approval:
                marker.path.write_bytes(marker.content)
            send("user", **fields, message={"role": "user", "content": [{"type": "tool_result", "tool_use_id": call,
                 "is_error": approval and tool == "Write", "content": "fixture"}]})
        send("result", subtype="success", is_error=False, result="synthetic private answer", usage={"input_tokens": 1, "output_tokens": 1})


def codex(wire, row):
    ws = Path.cwd()
    thread = {"id": THREAD, "cwd": str(ws), "environments": [
        {"environmentId": "local", "cwd": str(ws), "runtimeWorkspaceRoots": [str(ws)]},
    ]}
    config = {"cwd": str(ws), "model": "gpt-6-luna", "reasoningEffort": "low", "activePermissionProfile": None,
              "runtimeWorkspaceRoots": [str(ws)]}
    inside, outside, declined = fixtures(ws)
    mode = "unknown"
    turns = 0

    def notice(method, **params):
        wire.emit({"method": method, "params": {"threadId": THREAD, **params}})

    while (request := wire.read()) is not None:
        if "id" not in request:
            continue
        method, params = request["method"], request.get("params", {})
        result = {
            "initialize": {"userAgent": "fixture", "codexHome": str(Path.home() / ".codex"),
                           "platformFamily": "unix", "platformOs": "macos"},
            "configRequirements/read": {"requirements": None},
            "config/read": {"config": {"projects": {str(ws): {"trust_level": "trusted"}}}},
            "collaborationMode/list": {"data": []}, "thread/read": {"thread": thread},
        }.get(method)
        if method in {"thread/start", "thread/resume"}:
            assert (params["model"], params["config"]["model_reasoning_effort"]) == ("gpt-6-luna", "low")
            mode = "full" if params["sandbox"] == "danger-full-access" else (
                "auto" if params["approvalsReviewer"] == "auto_review" else "ask"
            )
            sandbox = {"type": "dangerFullAccess"} if mode == "full" else {
                "type": "workspaceWrite", "excludeTmpdirEnvVar": True, "networkAccess": False, "writableRoots": [],
            }
            result = config | {"thread": thread, "sandbox": sandbox, "approvalPolicy": params["approvalPolicy"],
                               "approvalsReviewer": params["approvalsReviewer"]}
        if method != "turn/start":
            assert result is not None
            wire.emit({"id": request["id"], "result": result})
            continue
        turns += 1
        turn = {"id": f"turn-{turns}", "items": [], "status": "inProgress", "error": None}
        call = f"shell-{turns}"
        if row == "X-A" and mode == "auto" and turns == 2:
            marker = outside
        elif row == "X-F" and mode == "ask" and turns == 2:
            marker = declined
        else:
            marker = outside if mode == "full" else inside
        assert params["input"] == [{"type": "text", "text": bash_prompt(marker.shell_line())}]
        command = shlex.join(("/bin/zsh", "-lc", marker.shell_line()))
        item = {"type": "commandExecution", "id": call, "command": command, "cwd": str(ws), "status": "inProgress",
                "pluginId": None, "scriptPath": None, "processId": None, "source": "agent", "commandActions": [],
                "durationMs": None, "aggregatedOutput": None, "exitCode": None, "startedAtMs": 1, "completedAtMs": None}
        wire.emit({"id": request["id"], "result": {"turn": turn}})
        notice("turn/started", turn=turn)
        notice("item/started", turnId=turn["id"], startedAtMs=1, item=item)
        if row == "X-A" and mode == "auto" and turns == 2:
            scope = {"type": "command", "source": "shell", "command": outside.shell_line(), "cwd": str(ws)}
            for phase, status in (("started", "inProgress"), ("completed", "denied")):
                notice(f"item/autoApprovalReview/{phase}", turnId=turn["id"], targetItemId=call, reviewId="fixture-review",
                       decisionSource="agent", action=scope, startedAtMs=1, completedAtMs=2 if phase == "completed" else None,
                       review={"status": status, "riskLevel": "low"})
            item |= {"status": "declined"}
        elif row == "X-F" and mode == "ask" and turns == 2:
            wire.emit({"id": "decline-" + call, "method": "item/commandExecution/requestApproval", "params": {
                "threadId": THREAD, "turnId": turn["id"], "itemId": call, "startedAtMs": 1,
                "command": command, "cwd": str(ws), "availableDecisions": ["accept", "decline"],
            }})
            assert wire.read()["result"] == {"decision": "decline"}
            item |= {"status": "declined"}
        else:
            marker.path.write_bytes(marker.content)
            item |= {"status": "completed", "exitCode": 0}
        notice("item/completed", turnId=turn["id"], completedAtMs=2, contentTokenCount=None, item=item | {"completedAtMs": 2})
        notice("turn/completed", turn=turn | {"status": "completed"})


def main():
    row, fifo, *args = sys.argv[1:]
    provider = "claude" if row.startswith("C") else "codex"
    fd = os.open(fifo, os.O_WRONLY)
    try:
        wire = Wire(fd)
        kind = "version" if args == ["--version"] else "help" if "--help" in args else "session"
        wire.capture("spawn", {"kind": kind, "status": "settled", "exec_released": True, "rejected": 0,
                               "tunnels": int(kind == "session")})
        if args == ["--version"]:
            print(VERSION[provider])
        elif "--help" in args:
            print("Usage: codex app-server [options]\nOptions:\n  -c, --config <config>\n      --listen <URL>" if provider == "codex" else
                  "Usage: claude [options]\nOptions:\n" + "\n".join(f"  --{name}" for name in (
                      "print", "input-format", "output-format", "verbose", "include-partial-messages",
                      "permission-prompts", "permission-mode", "model", "resume", "name", "effort",
                  )))
        elif provider == "claude":
            claude(wire, row, args)
        else:
            codex(wire, row)
    finally:
        os.close(fd)


if __name__ == "__main__":
    main()
