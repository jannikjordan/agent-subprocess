"""Synthetic config-only App Server for the SDK trust tests."""

import copy
import hashlib
import json
import os
import sys
import tomllib
from pathlib import Path


def main():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    profile = Path(os.environ["CODEX_HOME"])
    if sys.argv[1:] == ["--version"]:
        assert profile == Path.cwd()
        mode = (Path(__file__).parent / "profile" / "fixture-mode").read_text("utf-8").strip()
        print("codex-cli 0.177.9" if mode == "old" else "codex-cli 0.185.0")
        return
    assert sys.argv[1:] == ["app-server", "--listen", "stdio://"]
    assert Path.cwd() != profile
    mode = (profile / "fixture-mode").read_text("utf-8").strip()
    store = profile / "config.toml"
    (profile / "known-side-effect").touch()
    events = profile / "helper-events.jsonl"
    earlier = [json.loads(line) for line in events.read_text("utf-8").splitlines()] if events.exists() else []
    helper = sum(event["event"] == "start" for event in earlier)
    after_write = any(event["event"] == "write" for event in earlier)

    def record(event, **fields):
        with events.open("a", encoding="utf-8") as output:
            print(json.dumps({"event": event, "helper": helper, **fields}), file=output)

    record("start")
    for line in sys.stdin:
        frame = json.loads(line)
        method = frame["method"]
        if method == "initialized":
            continue
        if method == "initialize":
            notice = "remoteControl/status/changed"
            if mode == "startup-notice" or (mode == "readback-notice" and after_write):
                print(json.dumps({"method": notice, "params": {"status": "disabled"},
                                  "emittedAtMs": 1}), flush=True)
            result = {
                "codexHome": str(profile), "userAgent": "fixture",
                "platformFamily": "windows" if os.name == "nt" else "unix",
                "platformOs": sys.platform,
            }
        else:
            before = store.read_bytes()
            user = tomllib.loads(before.decode())
            version = hashlib.sha256(json.dumps(user, sort_keys=True).encode()).hexdigest()
            metadata = {"name": {"type": "user", "file": str(store)}, "version": version}
            if method == "config/read":
                assert frame["params"]["includeLayers"] is True
                cwd = Path(frame["params"]["cwd"])
                exact = user.get("projects", {}).get(str(cwd), {})
                effective = copy.deepcopy(user)
                effective["projects"] = {str(cwd): copy.deepcopy(exact)} if exact else {}
                if (cwd / ".codex/config.toml").is_file() and exact.get("trust_level") == "trusted":
                    effective.update(tomllib.loads((cwd / ".codex/config.toml").read_text("utf-8")))
                record("read", cwd=str(cwd), model=effective.get("model"))
                projects = user.get("projects", {})
                origins = {
                    f"projects.{key}.trust_level": metadata
                    for key, project in projects.items() if "trust_level" in project
                }
                if mode == "config-warning":
                    print(json.dumps({"method": "configWarning",
                                      "params": {"summary": "Legacy setting"}}), flush=True)
                if mode == "normalized":
                    user = {key: value for key, value in user.items() if key != "notify"}
                layers = [{**metadata, "config": user}]
                if mode == "managed":
                    layers.append({
                        "name": {"type": "system", "file": str(profile / "managed.toml")},
                        "version": "managed", "config": {"projects": projects},
                    })
                if mode == "unknown":
                    layers.append({"name": {"type": "future"}, "version": "1", "config": {}})
                if mode == "origin":
                    origins = {key: {"name": {"type": "system"}, "version": "bad"} for key in origins}
                if (mode == "commit-effective" and helper == 1) or (mode == "wrong-effective" and after_write):
                    effective["projects"][str(cwd)] = {"trust_level": "untrusted"}
                if mode == "commit-origin" and helper == 1:
                    origins[f"projects.{cwd}.trust_level"] = {"name": {"type": "system"}, "version": version}
                result = {"config": effective, "origins": origins, "layers": None if mode == "missing" else layers}
            else:
                assert method == "config/value/write", method
                record("write")
                params = frame["params"]
                assert params["expectedVersion"] == version
                assert params["mergeStrategy"] == "replace"
                assert "filePath" not in params
                if mode == "conflict":
                    print(json.dumps({"id": frame["id"], "error": {
                        "code": -32600, "message": "stale version",
                        "data": {"config_write_error_code": "configVersionConflict"},
                    }}), flush=True)
                    continue
                path = params["keyPath"].removeprefix("projects.")
                key, end = json.JSONDecoder().raw_decode(path)
                tail = path[end:]
                assert tail in ("", ".trust_level")
                assert isinstance(key, str)
                project = user.setdefault("projects", {}).setdefault(key, {})
                if params["value"] == "trusted":
                    assert tail == ".trust_level"
                    project["trust_level"] = "trusted"
                elif tail:
                    assert params["value"] is None
                    project.pop("trust_level")
                    assert project, "Removing the last project field must delete its table"
                else:
                    assert params["value"] is None
                    del user["projects"][key]
                if mode == "wrong-disk":
                    user["model"] = "unexpected"
                newline = b"\r\n" if b"\r\n" in before else b"\n"
                comments = b"".join(
                    line if line.endswith(b"\n") else line + newline
                    for line in before.splitlines(keepends=True) if line.startswith(b"#")
                )
                lines = []
                lines.extend(f"{name} = {json.dumps(value)}" for name, value in user.items() if name != "projects")
                lines.append("[projects]")
                for path, values in user["projects"].items():
                    lines.append(f"[projects.{json.dumps(path, ensure_ascii=False)}]")
                    lines.extend(f"{name} = {json.dumps(value)}" for name, value in values.items())
                store.write_bytes(comments + newline.join(line.encode() for line in lines) + newline)
                result = {"status": "ok", "version": "new-version", "filePath": str(store)}
        print(json.dumps({"id": frame["id"], "result": result}), flush=True)
    record("exit")
    if mode == "readback-nonzero" and after_write:
        sys.exit(1)


if __name__ == "__main__":
    main()
