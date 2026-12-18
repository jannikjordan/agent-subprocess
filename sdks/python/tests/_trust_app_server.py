"""Synthetic config-only App Server for the SDK trust tests."""

import hashlib
import json
import os
import sys
import tomllib
from pathlib import Path


def main():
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
    for line in sys.stdin:
        frame = json.loads(line)
        method = frame["method"]
        if method == "initialized":
            continue
        if method == "initialize":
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
                projects = user.get("projects", {})
                origins = {
                    f"projects.{key}.trust_level": metadata
                    for key, project in projects.items() if "trust_level" in project
                }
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
                result = {"config": user, "origins": origins, "layers": None if mode == "missing" else layers}
            else:
                assert method == "config/value/write", method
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
                else:
                    assert params["value"] is None
                    del user["projects"][key]
                lines = [line for line in before.decode().splitlines() if line.startswith("#")]
                lines.extend(f"{name} = {json.dumps(value)}" for name, value in user.items() if name != "projects")
                lines.append("[projects]")
                for path, values in user["projects"].items():
                    lines.append(f"[projects.{json.dumps(path, ensure_ascii=False)}]")
                    lines.extend(f"{name} = {json.dumps(value)}" for name, value in values.items())
                store.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
                result = {"status": "ok", "version": "new-version", "filePath": str(store)}
        print(json.dumps({"id": frame["id"], "result": result}), flush=True)


if __name__ == "__main__":
    main()
