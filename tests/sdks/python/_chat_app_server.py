#!/usr/bin/env python3
"""A synthetic Codex CLI that keeps chats as files below its own `CODEX_HOME`.

`fake.json` there names the chats and what goes wrong:
`{"chats": {id: {"cwd": ..., "parent": ...}}, "mode": ...}`.
Each request it gets is appended to `requests.jsonl`.
"""

import json
import os
import signal
import sys
import time
import tomllib
from pathlib import Path

HELPS = Path("@HELPS@")


def run_turn(home, state):
    """An `exec` run, as `self_test` sends it: a fresh one stores its chat."""
    sys.stdin.read()
    run = state["run"]
    chat = run["id"]
    if "resume" in sys.argv:
        chat = run.get("resumed", chat)
    else:
        day = home / "sessions" / "2027" / "01" / "02"
        day.mkdir(parents=True, exist_ok=True, mode=0o700)
        (day / f"rollout-2027-01-02T00-00-00-{chat}.jsonl").write_text("{}\n", "utf-8")
        state["chats"][chat] = {"cwd": os.getcwd(), "parent": None}
        (home / "fake.json").write_text(json.dumps(state), "utf-8")
    for event in ({"type": "thread.started", "thread_id": chat}, {"type": "turn.started"},
                  {"type": "item.completed", "item": {"id": "item_0", "type": "agent_message", "text": "OK"}},
                  {"type": "turn.completed", "usage": {"input_tokens": 1}}):
        print(json.dumps(event), flush=True)


def main():
    if sys.argv[1:] == ["--version"]:
        print("codex-cli 0.185.0")
        return
    if "--help" in sys.argv:
        name = "app-server" if "app-server" in sys.argv else "exec-resume" if "resume" in sys.argv else "exec"
        print((HELPS / f"codex-{name}.txt").read_text("utf-8"))
        return
    home = Path(os.environ["CODEX_HOME"])
    state = json.loads((home / "fake.json").read_text("utf-8"))
    if "exec" in sys.argv:
        run_turn(home, state)
        return
    chats, mode = state["chats"], state.get("mode")
    lists = 0
    if mode == "stays_on_stop":
        # Reads on after the core's first signal, so a request sent late still shows.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    reads = 0
    refused = False
    deleted = False
    rows = {}  # what the state database still answers for a deleted chat

    def send(frame):
        print(json.dumps(frame), flush=True)

    def files(chat):
        return [path for folder in ("sessions", "archived_sessions")
                for path in (home / folder).glob(f"**/rollout-*{chat}.jsonl")]

    def launched():
        """What the launch set, as Codex reports it."""
        settings = [value for flag, value in zip(sys.argv, sys.argv[1:]) if flag in ("-c", "--config")]
        return tomllib.loads("\n".join(settings))

    def swap_account():
        """Another account folder under the same name, with the same chat folders."""
        old = home.parent / "old"
        if not old.exists():
            home.rename(old)
            home.mkdir(mode=0o700)
            for name in ("sessions", "archived_sessions"):
                if (old / name).exists():
                    (old / name).rename(home / name)

    def notice(method, chat):
        send({"method": method, "params": {"threadId": chat}})

    def tree(chat):
        below = [child for child, row in chats.items() if row.get("parent") == chat]
        return [chat, *(found for child in below for found in tree(child))]

    for line in sys.stdin:
        frame = json.loads(line)
        method, params, request = frame.get("method"), frame.get("params") or {}, frame.get("id")
        with (home / "requests.jsonl").open("a", encoding="utf-8") as log:
            print(json.dumps({"method": method, "params": params}), file=log)

        def refuse(message, code=-32600):
            send({"id": request, "error": {"code": code, "message": message}})

        chat = params.get("threadId")
        if method == "initialize":
            reported = home.parent / "other" if mode == "foreign_store" else home
            send({"id": request, "result": {"codexHome": str(reported), "userAgent": "fake",
                                            "platformFamily": "unix", "platformOs": "linux"}})
        elif method == "account/read":
            send({"id": request, "result": {"requiresOpenaiAuth": True,
                                            "account": {"type": "chatgpt", "planType": "pro", "email": None}}})
        elif method == "configRequirements/read":
            send({"id": request, "result": {"requirements": {"allowedApprovalPolicies": ["never"]} if mode == "managed" else None}})
        elif method == "config/read":
            send({"id": request, "result": {"config": {**launched(), **state.get("config", {})},
                                            "layers": [{"name": {"type": "sessionFlags"}}]}})
        elif method == "experimentalFeature/list":
            rows = [{"name": name, "enabled": on, "defaultEnabled": False}
                    for name, on in launched().get("features", {}).items()]
            if mode == "feature_on":
                rows.append({"name": "surprise", "enabled": True, "defaultEnabled": False})
            send({"id": request, "result": {"data": rows, "nextCursor": None}})
        elif method == "thread/read":
            if refused:
                notice("thread/deleted", chat)
            if mode == "swaps_account_late" and deleted:
                swap_account()
            if mode == "reappears" and deleted and chat == max(chats.keys() - {"00000000-0000-4000-8000-0000000000b1"}):
                # A file of an already answered chat comes back during the proof.
                day = home / "sessions" / "2027" / "01" / "02"
                (day / f"rollout-2027-01-03T00-00-00-{min(chats)}.jsonl").write_text("{}\n", "utf-8")
            found = files(chat)
            reads += chat == min(chats)
            if mode == "leaf_unreadable" and chat == "00000000-0000-4000-8000-0000000000c2" and lists:
                found = []
            if mode == "named_vanishes" and chat == min(chats) and reads > 1:
                found = []
            if not found and not deleted and "row" in chats.get(chat, {}):
                rows[chat] = chats[chat]["row"]  # the database still names a file that is gone
            if not found and chat not in rows:
                refuse(f"thread not loaded: {chat}")
                continue
            answered = "00000000-0000-4000-8000-00000000ffff" if mode == "wrong_id" else chat
            path = str(found[0]) if found else rows[chat]
            if mode == "outside":
                path = str(home / "elsewhere" / found[0].name)
            row = chats[chat]
            parent = row.get("reports", row.get("parent"))
            send({"id": request, "result": {"thread": {"id": answered, "path": path, "cwd": row["cwd"],
                                                       "parentThreadId": parent}}})
        elif method == "thread/list":
            lists += 1
            if mode == "swaps_account_early":
                swap_account()
            if mode == "list_fails":
                refuse("list failed", -32603)
                continue
            wanted = "archived_sessions" if params["archived"] else "sessions"
            listed = [child for child in tree(params["ancestorThreadId"])[1:]
                    if any(wanted == path.relative_to(home).parts[0] for path in files(child))]
            if mode == "grows" and lists > 2 and not params["archived"]:
                listed.append("00000000-0000-4000-8000-0000000000ee")
            if mode == "swaps_root" and lists > 2 and not (home / "moved").exists():
                (home / "sessions").rename(home / "moved")
                (home / "sessions").symlink_to(home / "moved", target_is_directory=True)
            if mode == "swaps_database" and lists > 2 and (home / "alias").readlink().name == "first":
                (home / "alias").unlink()
                (home / "alias").symlink_to(home / "second", target_is_directory=True)
            if mode == "stale":
                notice("thread/deleted", params["ancestorThreadId"])
            result = {"data": [{"id": row} for row in listed], "nextCursor": 5 if mode == "bad_cursor" else None}
            if mode == "no_cursor":
                del result["nextCursor"]
            send({"id": request, "result": result})
        elif method == "thread/delete":
            if mode == "no_rollout":
                refuse(f"no rollout found for thread id {chat}")
            elif mode == "active_writer":
                refuse(f"thread {chat} already has an active writer")
            elif mode == "unknown_method":
                refuse("Invalid request: unknown variant `thread/delete`")
            elif mode == "no_right":
                refuse("failed to delete rollout file: Permission denied", -32603)
            elif mode == "dies":
                return
            elif mode == "dies_after":
                for member in tree(chat):
                    for path in files(member):
                        path.unlink()
                return
            elif mode == "hangs":
                time.sleep(120)
            elif mode == "malformed":
                send({"id": request, "result": "deleted"})
            elif mode == "other_held":
                refuse("thread 00000000-0000-4000-8000-00000000ffff already has an active writer")
            elif mode in ("refused_with_notice", "refused_after_a_child_notice"):
                notice("thread/deleted", chat if mode == "refused_with_notice" else tree(chat)[1])
                refuse(f"thread {chat} already has an active writer")
            elif mode == "stale":
                # The notice went out before the request; only the answer follows.
                for member in tree(chat):
                    for path in files(member):
                        path.unlink()
                send({"id": request, "result": {}})
            elif mode in ("no_notice", "bad_notice", "stray_response", "extra_answer"):
                for path in files(chat):
                    path.unlink()
                send({"id": request, "result": {"x": 1} if mode == "extra_answer" else {}})
                if mode == "bad_notice":
                    send({"method": "thread/deleted", "params": {}})
                if mode == "stray_response":
                    send({"id": 999, "result": {}})
                if mode in ("bad_notice", "stray_response", "extra_answer"):
                    notice("thread/deleted", chat)
                if mode == "no_notice":
                    return
            else:
                send({"id": request, "result": {}})
                deleted = True
                rows.clear()
                for member in [chat] if mode == "leaves_members" else reversed(tree(chat)):
                    for path in files(member) if mode != "no_effect" else ():
                        if mode == "row_stays":
                            rows[member] = str(path)
                        if mode == "renames_upper":
                            path.rename(path.with_name(path.name.upper() + ".moved"))
                        elif mode == "file_stays":
                            path.rename(path.with_name(f"{path.name}.moved"))
                        else:
                            path.unlink()
                    if mode == "wrong_kind" and member != chat:
                        notice("thread/archived", member)
                    send({"method": "thread/deleted", "params": {"threadId": member}})
                    if mode == "late_foreign" and member == chat:
                        notice("thread/deleted", "00000000-0000-4000-8000-00000000ffff")
                    if mode == "foreign_notice":
                        send({"method": "thread/deleted",
                              "params": {"threadId": "00000000-0000-4000-8000-00000000ffff"}})
        elif method == "thread/archive":
            if mode == "archive_refused_then_contradicted":
                refused = True
                refuse(f"thread {chat} already has an active writer")
                continue
            if mode == "archive_fails":
                refuse("failed to move the rollout")
                continue
            active = [path for path in files(chat) if path.relative_to(home).parts[0] == "sessions"]
            if not active:
                refuse(f"no rollout found for thread id {chat}")
                continue
            send({"id": request, "result": {}})
            for member in tree(chat):
                for path in files(member):
                    if path.relative_to(home).parts[0] == "sessions" and mode != "no_effect":
                        (home / "archived_sessions").mkdir(exist_ok=True)
                        path.rename(home / "archived_sessions" / path.name)
                if mode == "foreign_archive":
                    notice("thread/archived", "00000000-0000-4000-8000-00000000ffff")
                notice("thread/archived", member)

        elif request is not None:
            refuse(f"not faked: {method}", -32601)


if __name__ == "__main__":
    main()
