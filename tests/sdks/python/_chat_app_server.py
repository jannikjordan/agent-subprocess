#!/usr/bin/env python3
"""A synthetic Codex CLI that keeps chats as files below its own `CODEX_HOME`.

`fake.json` there names the chats and what goes wrong:
`{"chats": {id: {"cwd": ..., "parent": ...}}, "mode": ...}`.
Each request it gets is appended to `requests.jsonl`.
"""

import json
import os
import sys
import time
import tomllib
from pathlib import Path

HELP = Path("@HELP@")


def main():
    if sys.argv[1:] == ["--version"]:
        print("codex-cli 0.185.0")
        return
    if "--help" in sys.argv:
        print(HELP.read_text("utf-8"))
        return
    home = Path(os.environ["CODEX_HOME"])
    state = json.loads((home / "fake.json").read_text("utf-8"))
    chats, mode = state["chats"], state.get("mode")
    lists = 0
    rows = {}  # what the state database still answers for a deleted chat

    def send(frame):
        print(json.dumps(frame), flush=True)

    def files(chat):
        return [path for folder in ("sessions", "archived_sessions")
                for path in (home / folder).glob(f"**/rollout-*{chat}.jsonl")]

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
            send({"id": request, "result": {"codexHome": str(home), "userAgent": "fake",
                                            "platformFamily": "unix", "platformOs": "linux"}})
        elif method == "configRequirements/read":
            send({"id": request, "result": {"requirements": None}})
        elif method == "config/read":
            # As Codex does, report what the launch set.
            settings = [value for flag, value in zip(sys.argv, sys.argv[1:]) if flag in ("-c", "--config")]
            send({"id": request, "result": {"config": tomllib.loads("\n".join(settings)),
                                            "layers": [{"name": {"type": "sessionFlags"}}]}})
        elif method == "thread/read":
            found = files(chat)
            if not found and chat not in rows:
                refuse(f"thread not loaded: {chat}")
                continue
            answered = "00000000-0000-4000-8000-00000000ffff" if mode == "wrong_id" else chat
            path = str(found[0]) if found else rows[chat]
            if mode == "outside":
                path = str(home / "elsewhere" / found[0].name)
            send({"id": request, "result": {"thread": {"id": answered, "path": path,
                                                       "cwd": chats[chat]["cwd"]}}})
        elif method == "thread/list":
            lists += 1
            if mode == "list_fails":
                refuse("list failed", -32603)
                continue
            wanted = "archived_sessions" if params["archived"] else "sessions"
            listed = [child for child in tree(params["ancestorThreadId"])[1:]
                    if any(wanted == path.relative_to(home).parts[0] for path in files(child))]
            if mode == "grows" and lists > 2 and not params["archived"]:
                listed.append("00000000-0000-4000-8000-0000000000ee")
            send({"id": request, "result": {"data": [{"id": row} for row in listed], "nextCursor": None}})
        elif method == "thread/delete":
            if mode == "active_writer":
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
            else:
                send({"id": request, "result": {}})
                for member in reversed(tree(chat)):
                    for path in files(member) if mode != "no_effect" else ():
                        if mode == "row_stays":
                            rows[member] = str(path)
                        if mode == "file_stays":
                            path.rename(path.with_name(f"{path.name}.moved"))
                        else:
                            path.unlink()
                    send({"method": "thread/deleted", "params": {"threadId": member}})
                    if mode == "foreign_notice":
                        send({"method": "thread/deleted",
                              "params": {"threadId": "00000000-0000-4000-8000-00000000ffff"}})
        elif method == "thread/archive":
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
                send({"method": "thread/archived", "params": {"threadId": member}})


if __name__ == "__main__":
    main()
