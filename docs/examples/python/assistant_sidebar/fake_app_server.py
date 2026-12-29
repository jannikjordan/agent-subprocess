"""Serve a synthetic Codex thread, patch preview and approval over stdio."""

import json
import os
import sys
import time
from pathlib import Path

THREAD = "00000000-0000-4000-8000-000000000001"
PATCH = "+Synthetic workspace notes\n"
INTRO = "I prepared a patch."
TITLE = "Workspace notes"
CHILD = "00000000-0000-7000-8000-00000000c41d"
CHILD_TURN = "00000000-0000-7000-8000-0000000000b1"
REPORT = "The notes file does not exist yet."


def emit(**frame: object) -> None:
    """Write one App Server JSON-RPC frame."""
    print(json.dumps(frame), flush=True)


def notify(method: str, turn_id: str, **params: object) -> None:
    """Send an event for the synthetic turn."""
    emit(method=method, params={"threadId": THREAD, "turnId": turn_id, **params})


def run_agent(turn: str) -> None:
    """One sub-agent that reads and reports, then ends."""
    notify(
        "item/started",
        turn,
        item={"type": "subAgentActivity", "id": "spawn", "kind": "started",
              "agentThreadId": CHILD, "agentPath": "/root/reader"},
    )
    child = {"threadId": CHILD}
    native = {"id": CHILD_TURN, "rootTurnId": turn, "items": []}
    emit(method="turn/started", params={**child, "turn": {**native, "status": "inProgress"}})
    emit(method="item/completed", params={**child, "turnId": CHILD_TURN, "completedAtMs": 2, "item": {
        "type": "agentMessage", "id": "report", "text": REPORT, "phase": "final_answer"}})
    emit(method="turn/completed", params={**child, "turn": {**native, "status": "completed"}})


def start_turn(request: dict, cwd: str, turn: str, approval_id: str) -> dict:
    """Stream before issuing an approval, then let the host decide."""
    emit(
        id=request["id"],
        result={"turn": {"id": turn, "status": "inProgress", "items": []}},
    )
    notify("item/agentMessage/delta", turn, itemId="intro", delta=INTRO)
    notify(
        "turn/plan/updated",
        turn,
        plan=[{"step": "Review the notes patch", "status": "inProgress"}],
    )
    item = {
        "id": "edit",
        "type": "fileChange",
        "changes": [
            {
                "path": str(Path(cwd) / "notes.txt"),
                "kind": {"type": "add"},
                "diff": PATCH,
            }
        ],
        "status": "inProgress",
    }
    notify("item/started", turn, item=item, startedAtMs=1)
    emit(
        id=approval_id,
        method="item/fileChange/requestApproval",
        params={
            "threadId": THREAD,
            "turnId": turn,
            "itemId": item["id"],
            "startedAtMs": 1,
            "reason": "Add the notes previewed above.",
            "grantRoot": cwd,
        },
    )
    return item


def wait_for_test(trigger: Path) -> None:
    """Wait for the test to observe the console prompt."""
    deadline = time.monotonic() + 40
    while not trigger.exists():
        if time.monotonic() >= deadline:
            raise TimeoutError("The test did not release the provider.")
        time.sleep(0.02)


def serve(trace: Path | None, scenario: str) -> None:
    """Answer only the native requests the example needs."""
    cwd = str(Path.cwd().resolve())
    thread = {
        "id": THREAD,
        "name": TITLE,
        "cwd": cwd,
        "environments": [
            {"environmentId": "local", "cwd": cwd, "runtimeWorkspaceRoots": [cwd]}
        ],
    }
    title = TITLE
    edit = None
    turn_number = 0
    turn = approval_id = None

    def record(**fields: object) -> None:
        if trace is not None:
            with trace.open("a", encoding="utf-8") as file:
                file.write(json.dumps(fields) + "\n")

    trigger = trace.with_suffix(".ready") if trace is not None else None
    record(pid=os.getpid(), workspace=cwd)
    for line in sys.stdin:
        frame = json.loads(line)
        if approval_id is not None and frame.get("id") == approval_id:
            decision = frame["result"]["decision"]
            assert decision in {"accept", "decline"}, frame
            record(decision=decision)
            assert edit is not None, "A withdrawn approval received a reply."
            status = "completed" if decision == "accept" else "declined"
            notify(
                "item/completed", turn, item={**edit, "status": status}, completedAtMs=2
            )
            notify(
                "item/completed",
                turn,
                item={"id": "intro", "type": "agentMessage", "text": INTRO},
            )
            notify(
                "turn/completed",
                turn,
                turn={"id": turn, "status": "completed", "items": []},
            )
            edit = None
            continue
        method = frame["method"]
        params = frame.get("params")
        if method == "initialized":
            continue
        if method == "initialize":
            result = {
                "userAgent": "assistant-sidebar-fixture",
                "codexHome": os.environ["CODEX_HOME"],
                "platformFamily": os.name,
                "platformOs": sys.platform,
            }
        elif method == "configRequirements/read":
            result = {"requirements": None}
        elif method == "config/read":
            result = {
                "config": {"projects": {cwd: {"trust_level": "trusted"}}},
                "origins": {},
            }
        elif method == "collaborationMode/list":
            result = {"data": []}
        elif method in {"thread/start", "thread/resume"}:
            if method == "thread/resume":
                assert params["threadId"] == THREAD
            record(method=method, thread_id=thread["id"])
            result = {
                "thread": {**thread, "name": title},
                "cwd": cwd,
                "model": "fixture-codex",
                "reasoningEffort": "low",
                "runtimeWorkspaceRoots": [cwd],
                "activePermissionProfile": None,
                "approvalPolicy": "on-request",
                "approvalsReviewer": "user",
                "sandbox": {
                    "type": "workspaceWrite",
                    "networkAccess": False,
                    "writableRoots": [],
                    "excludeTmpdirEnvVar": True,
                    "excludeSlashTmp": False,
                },
            }
        elif method == "thread/read" and params["threadId"] == CHILD:
            record(method=method, thread_id=CHILD)
            result = {"thread": {"id": CHILD, "parentThreadId": THREAD, "modelProvider": "openai"}}
        elif method == "thread/read":
            assert params == {"threadId": THREAD, "includeTurns": False}
            record(method=method)
            result = {"thread": {**thread, "name": title}}
        elif method == "thread/name/set":
            title = params["name"]
            record(method=method, thread_id=params["threadId"], title=title)
            result = {}
        elif method == "turn/start":
            assert params["threadId"] == THREAD
            turn_number += 1
            turn = f"turn-{turn_number}"
            approval_id = f"approval-{turn_number}"
            record(turn_text=params["input"][0]["text"])
            edit = start_turn(frame, cwd, turn, approval_id)
            if scenario == "agents":
                run_agent(turn)
            if trigger is not None and scenario == "withdraw" and turn_number == 1:
                wait_for_test(trigger)
                notify("serverRequest/resolved", turn, requestId=approval_id)
                notify(
                    "turn/completed",
                    turn,
                    turn={"id": turn, "status": "completed", "items": []},
                )
                edit = None
            continue
        elif method == "turn/interrupt":
            result = {}
        else:
            raise ValueError(f"Unexpected RPC method {method!r}")
        emit(id=frame["id"], result=result)
        if (
            trigger is not None
            and scenario == "exit"
            and method == "collaborationMode/list"
        ):
            wait_for_test(trigger)
            raise SystemExit(1)


def main(trace: Path | None = None, scenario: str = "normal") -> int:
    """Handle help probes and the interactive connection."""
    if sys.argv[-1] == "--help":
        help_dir = Path(__file__).resolve().parents[4] / "tests/conformance/help"
        name = "-".join(["codex", *sys.argv[1:-1]])
        print((help_dir / f"{name}.txt").read_text(encoding="utf-8"), end="")
    elif sys.argv[1:4] == ["app-server", "--listen", "stdio://"]:
        serve(trace, scenario)
    else:
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
