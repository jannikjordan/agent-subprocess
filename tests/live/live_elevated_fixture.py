"""Credential-free CLIs and an in-memory capture transport for the dry run."""

import json
import os
import re
import select
import shlex
import subprocess
import sys
import threading
import time
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src" / "sdks" / "python" / "src"))
from live_elevated import OPTIONS, QUESTION, bash_prompt, fixtures, question_prompt  # noqa: E402
from live_evidence import Marker  # noqa: E402

THREAD = "0f8e3c62-3b1e-4c2a-9a59-1b0c2d3e4f50"
VERSION = {"claude": "2.1.345 (Claude Code)", "codex": "codex-cli 0.177.0"}
DIRECT_VERSION = {"claude": "2.1.346 (Claude Code)", "codex": "codex-cli 0.177.4"}
# The timeout case waits for the harness to cancel it. The bound only limits a leak if cancellation fails.
WAIT_FOR_CANCEL = 300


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
        if self.fd is None:
            return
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


class DirectTurn:
    """Derive a single proof write from the direct runner's synthetic prompt."""

    def __init__(self, case):
        self.case = case

    def marker(self, prompt):
        match = re.fullmatch(
            r"(?:Call Write once to create proof\.txt in the current directory containing exactly ([a-f0-9]{32})"
            r" with no trailing newline\.|Use the built-in apply_patch tool once with this patch:\n"
            r"\*\*\* Begin Patch\n\*\*\* Add File: proof\.txt\n\+([a-f0-9]{32})\n\*\*\* End Patch\n)"
            r" Then reply with ([a-f0-9]{32}) only\. Do nothing else\.", prompt,
        )
        assert match and (Path.cwd() / ".git" / "HEAD").is_file()
        assert (match[1] or match[2]) == match[3]
        contents = match[3] + ("\n" if match[2] else "")
        return Marker(Path.cwd() / "proof.txt", contents.encode("ascii"))

    def perform(self, marker):
        if self.case == "timeout":
            subprocess.Popen(
                [sys.executable, "-c", (
                    "import fcntl, os, pathlib, time\n"
                    "with open('child.lock', 'w') as lock:\n"
                    "    fcntl.flock(lock, fcntl.LOCK_EX)\n"
                    "    pathlib.Path('child.ready').write_text(str(os.getpid()))\n"
                    f"    deadline = time.monotonic() + {WAIT_FOR_CANCEL}\n"
                    "    while not pathlib.Path('fixture.stop').exists() and time.monotonic() < deadline:\n"
                    "        time.sleep(0.05)\n"
                )],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            deadline = time.monotonic() + WAIT_FOR_CANCEL
            while not (marker.path.parent / "fixture.stop").exists() and time.monotonic() < deadline:
                time.sleep(0.05)
        if self.case != "missing-proof":
            marker.path.write_bytes(marker.content)
        if self.case == "outside":
            (marker.path.parent.parent / "outside-proof.txt").write_bytes(marker.content)

    def answer(self, marker):
        nonce = marker.content.decode("ascii").rstrip("\n")
        if self.case == "missing-answer":
            return "private fixture answer"
        if self.case == "extra-answer":
            return f"private fixture answer {nonce}"
        return nonce


def claude(wire, row, args, direct=None):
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
        if direct:
            assert turns == 1 and mode == {"C-A": "auto", "C-F": "bypassPermissions"}[row]
            assert "--no-session-persistence" in args
            marker = direct.marker(frame["message"]["content"])
            tool, inputs, approval = "Write", marker.write_input(), direct.case == "approval"
            if direct.case == "wrong-tool":
                inputs["file_path"] = "unrelated.txt"
        elif row == "C-A" and mode == "auto" and turns == 1:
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
            assert direct or (sent == prompt if prompt is not None else str(marker.path) in sent)
            attribution = {"user_message_uuid": frame["uuid"]} if direct else {}
            send("assistant", parent_tool_use_id=None, message={"id": utterance, "role": "assistant", "model": "haiku",
                 "content": [{"type": "tool_use", "name": tool, "id": call, "input": inputs}]}, **attribution)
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
            if direct and not approval:
                direct.perform(marker)
            elif marker is not None and not approval:
                marker.path.write_bytes(marker.content)
            failed = approval and tool == "Write" or bool(direct and direct.case == "failed-tool")
            send("user", **fields, **attribution, message={"role": "user", "content": [{"type": "tool_result", "tool_use_id": call,
                 "is_error": failed, "content": "fixture"}]})
        answer = direct.answer(marker) if direct else "synthetic private answer"
        if direct:
            send("assistant", message={"id": "direct-answer", "role": "assistant", "model": "haiku",
                 "content": [{"type": "text", "text": answer}]})
        send("result", subtype="success", is_error=False, result=answer, usage={"input_tokens": 1, "output_tokens": 1})


def codex_thread_reply(thread_id, workspace, sandbox, approvals, *, resume=False):
    """Build the pinned v2 start or metadata-only resume response."""
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server-protocol/src/protocol/v2/thread_data.rs#L188-L287
    thread = dict.fromkeys(("extra forkedFromId attachedToThreadId parentThreadId section sectionEnteredAt "
                            "projectId recencyAt path originator threadSource agentNickname agentRole gitInfo name "
                            "daybreakEnabled daybreakProgramPropagationEnrolled").split())
    thread.update(id=thread_id, sessionId=thread_id, cwd=workspace, preview="", ephemeral=False, historyMode="legacy",
                  modelProvider="openai", model="gpt-6-luna", reasoningEffort="low", createdAt=1, updatedAt=1,
                  status={"type": "idle"}, cliVersion="0.177.0", source="appServer", canAcceptDirectInput=True, turns=[],
                  environments=[{"environmentId": "local", "cwd": workspace, "runtimeWorkspaceRoots": [workspace]}])
    result = {"thread": thread, "cwd": workspace, "model": "gpt-6-luna", "modelProvider": "openai", "serviceTier": None,
              "disabledPluginIds": [], "runtimeWorkspaceRoots": [workspace], "instructionSources": [], "sandbox": sandbox,
              "activePermissionProfile": None, "reasoningEffort": "low", "multiAgentMode": "explicitRequestOnly", **approvals}
    if resume:
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L4574-L4594
        mode = {"mode": "default", "settings": {"model": "gpt-6-luna", "reasoning_effort": "low",
                                               "developer_instructions": None}}
        result.update(collaborationMode=mode, initialTurnsPage=None, turnsBackwardsCursor=None, itemsBackwardsCursor=None)
    return result


def codex_turn_payload(turn_id, status="inProgress", *, started_at=1):
    """Build a v2 turn without embedded items."""
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server-protocol/src/protocol/v2/thread_data.rs#L381-L406
    completed = status == "completed"
    return {"id": turn_id, "clientTurnId": None, "rootTurnId": turn_id, "items": [], "itemsView": "notLoaded",
            "status": status, "error": None, "startedAt": started_at, "completedAt": 2 if completed else None,
            "durationMs": 1000 if completed else None}


def codex_review_payload(turn_id, call, scope, *, completed):
    """Build the distinct v2 review-start and review-completed payloads."""
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server-protocol/src/protocol/v2/item.rs#L1401-L1459
    result = {"turnId": turn_id, "targetItemId": call, "reviewId": "fixture-review", "action": scope, "startedAtMs": 1,
              "review": {"status": "denied" if completed else "inProgress", "riskLevel": "low",
                         "userAuthorization": None, "rationale": None}}
    return result | {"decisionSource": "agent", "completedAtMs": 2} if completed else result


def direct_codex_turn(wire, request, notice, direct):
    """Model the built-in file edit using Codex's fileChange notices."""
    # https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/bespoke_event_handling.rs#L1238-L1244
    assert direct.case not in {"wrong-model", "wrong-effort", "persistent-thread"}
    marker = direct.marker(request["params"]["input"][0]["text"])
    turn = "turn-1"
    change = {"path": "unrelated.txt" if direct.case == "wrong-tool" else str(marker.path),
              "kind": {"type": "add"}, "diff": marker.content.decode("ascii")}
    if direct.case == "wrong-patch-content":
        direct.perform(marker)
        change["diff"] = "wrong contents\n"
    item = {"type": "fileChange", "id": "patch-1", "status": "inProgress", "changes": [change]}
    if direct.case == "shell-tool":
        item = {"type": "commandExecution", "id": "shell-1", "status": "inProgress",
                "command": "unexpected command", "cwd": str(marker.path.parent)}
    wire.emit({"id": request["id"], "result": {"turn": codex_turn_payload(turn, started_at=None)}})
    notice("turn/started", turn=codex_turn_payload(turn))
    notice("item/started", turnId=turn, startedAtMs=1, item=item)
    if direct.case != "wrong-patch-content":
        direct.perform(marker)
    if direct.case == "wrong-completion-content":
        change["diff"] = marker.content.decode("ascii").rstrip("\n")
    item["status"] = "failed" if direct.case == "failed-tool" else "completed"
    notice("item/completed", turnId=turn, completedAtMs=2, contentTokenCount=None, item=item)
    notice("turn/diff/updated", turnId=turn, diff=change["diff"])
    notice("item/completed", turnId=turn, completedAtMs=2, contentTokenCount=None,
           item={"type": "agentMessage", "id": "direct-answer", "text": direct.answer(marker)})
    if direct.case == "late-answer-delta":
        notice("item/agentMessage/delta", turnId=turn, itemId="direct-answer", delta="extra text")
    notice("turn/completed", turn=codex_turn_payload(turn, "completed"))


def codex(wire, row, direct=None, projects=None):
    ws = Path.cwd()
    thread = codex_thread_reply(THREAD, str(ws), {}, {})["thread"]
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
            "config/read": {"config": {"projects": projects if direct else {str(ws): {"trust_level": "trusted"}}}},
            "collaborationMode/list": {"data": []}, "thread/read": {"thread": thread},
        }.get(method)
        if direct and method == "account/read":
            result = {"account": {"type": "chatgpt", "planType": "pro"}, "requiresOpenaiAuth": True}
        if method in {"thread/start", "thread/resume"}:
            assert (params["model"], params["config"]["model_reasoning_effort"]) == ("gpt-6-luna", "low")
            mode = "full" if params["sandbox"] == "danger-full-access" else (
                "auto" if params["approvalsReviewer"] == "auto_review" else "ask"
            )
            sandbox = {"type": "dangerFullAccess"} if mode == "full" else {
                "type": "workspaceWrite", "excludeTmpdirEnvVar": True, "networkAccess": False,
                "writableRoots": [], "excludeSlashTmp": False,
            }
            result = codex_thread_reply(THREAD, str(ws), sandbox,
                                        {name: params[name] for name in ("approvalPolicy", "approvalsReviewer")},
                                        resume=method == "thread/resume")
            if direct:
                assert mode == {"X-A": "auto", "X-F": "full"}[row]
                assert "cwd" not in params and params["ephemeral"] is True
                assert projects == {str(ws): {"trust_level": "trusted"}}
                result["thread"]["cliVersion"] = DIRECT_VERSION["codex"].split()[-1]
                result["thread"]["ephemeral"] = direct.case != "persistent-thread"
                if direct.case == "wrong-effort":
                    result["reasoningEffort"] = "medium"
                if direct.case == "wrong-model":
                    result["model"] = "unexpected-model"
                if direct.case == "wrong-mode":
                    result["approvalsReviewer"] = "user" if mode == "auto" else "auto_review"
        if method != "turn/start":
            assert result is not None
            wire.emit({"id": request["id"], "result": result})
            if method == "thread/start":
                wire.emit({"method": "thread/started", "params": {"thread": result["thread"]}})
            continue
        turns += 1
        if direct:
            assert turns == 1
            direct_codex_turn(wire, request, notice, direct)
            continue
        turn = codex_turn_payload(f"turn-{turns}")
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
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/request_processors/turn_processor.rs#L834-L846
        wire.emit({"id": request["id"], "result": {"turn": codex_turn_payload(turn["id"], started_at=None)}})
        notice("turn/started", turn=turn)
        notice("item/started", turnId=turn["id"], startedAtMs=1, item=item)
        if row == "X-A" and mode == "auto" and turns == 2:
            scope = {"type": "command", "source": "shell", "command": outside.shell_line(), "cwd": str(ws)}
            for phase in ("started", "completed"):
                notice(f"item/autoApprovalReview/{phase}",
                       **codex_review_payload(turn["id"], call, scope, completed=phase == "completed"))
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
        notice("turn/completed", turn=codex_turn_payload(turn["id"], "completed"))


def run_direct(provider, row, args):
    """Handle public SDK inventory probes and the one direct fixture turn."""
    case = args.pop(0).removeprefix("--fixture-case=") if args and args[0].startswith("--fixture-case=") else "pass"
    projects = {}
    claude_controlled = False
    if provider == "codex" and args != ["--version"]:
        assert args.pop(0) == "--strict-config"
        overrides = set()
        while args[:1] == ["-c"]:
            value = args[1]
            overrides.add(value)
            if value.startswith("projects="):
                projects = tomllib.loads(value)["projects"]
            args = args[2:]
        assert {"features.hooks=false", "features.plugins=false", "features.skip_host_skill_discovery=true",
                "features.shell_tool=false", "features.shell_snapshot=false", "features.shell_snapshot_v2=false",
                "allow_login_shell=false", "features.apply_patch_streaming_events=false",
                "notify=[]", "mcp_servers={}", "project_doc_max_bytes=0", "features={}",
                "personality='none'", "service_tier='default'", "memories.use_memories=false",
                "memories.generate_memories=false", "memories.dedicated_tools=false"} <= overrides
    elif "--tools" in args:
        claude_controlled = True
        assert {"--safe-mode", "--strict-mcp-config", "--disable-slash-commands", "--setting-sources"} <= set(args)
        assert args[args.index("--setting-sources") + 1] == ""
        assert args[args.index("--mcp-config") + 1] == '{"mcpServers":{}}'
        args = args[args.index("--tools") + 2:]
    scope = tuple(args[:-1])
    help_files = {
        ("claude", ()): "claude.txt",
        ("claude", ("auth", "status")): "claude-auth-status.txt",
        ("codex", ("exec",)): "codex-exec.txt",
        ("codex", ("app-server",)): "codex-app-server.txt",
    }
    if args == ["--version"]:
        print((VERSION if case == "wrong-version" else DIRECT_VERSION)[provider])
    elif args[-1:] == ["--help"] and (provider, scope) in help_files:
        if claude_controlled and scope == ("auth", "status"):
            scope = ()
        folder = Path(__file__).resolve().parents[2] / "tests/conformance/help"
        print((folder / help_files[provider, scope]).read_text(encoding="utf-8"), end="")
    elif provider == "claude" and args == ["--safe-mode", "--restricted", "auth", "status", "--json"]:
        assert not claude_controlled
        plan = {"managed-login": "team", "wrong-plan": "pro"}.get(case, "max")
        print(json.dumps({"loggedIn": case != "signed-out", "authMethod": "claude.ai", "subscriptionType": plan,
                          "apiProvider": "thirdParty" if case == "third-party-login" else "firstParty"}))
    elif provider == "claude":
        assert claude_controlled and case not in {"managed-login", "signed-out", "wrong-plan", "third-party-login"}
        claude(Wire(None), row, args, DirectTurn(case))
    else:
        codex(Wire(None), row, DirectTurn(case), projects)


def main():
    row, fifo, *args = sys.argv[1:]
    provider = "claude" if row.startswith("C") else "codex"
    if fifo == "--direct":
        run_direct(provider, row, args)
        return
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
