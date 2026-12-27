"""Answers that depend on what a core reports, delivered by the fake core.

`facts` changes one reported fact per case and asks `feature_status`;
`older_core` asks each operation once with a core that lists no features.
"""

import dataclasses
import functools
import json
import os
import subprocess
import sys
import uuid
from contextlib import asynccontextmanager
from unittest.mock import patch

from _binaries import fake_core, real_core
from _repository import REPOSITORY
from _rule_answers import error_fields, settle, tracked
from _rule_public import reduce
from _rule_values import CASES
from _scenarios import install_sidecar, read_observations, write_scenario
from agent_subprocess import Client, Prompt, RunRequest, SessionRequest, _core

_HELLO = {"type": "hello", "protocol": 1, "core_version": "0.12.0"}
# The request may come in several lines, and ends with the SDK's end of input.
_READ = {"read_stdin": {"lines": 1}}
_EOF = {"read_stdin": {}}
_RUN_ID = "0" * 32
_OBSERVED = "core.observations.jsonl"
_APP_PARTS = ("app_tools_multi_server", "app_tools_system_prompt", "turn_usage", "text", "reports")
# What a current core lists beyond the hello of the case table.
_EXTRA_FEATURES = tuple(
    name for name in json.loads((REPOSITORY / "tests/conformance/core-features.json").read_text("utf-8"))["release"]
    if name not in CASES["facts"]["hello"])
# Marks an answer whose core was sent something, although its hello lacked a feature.
_SENT = "the core was sent something"


def complete(features: list, missing: str | None = None) -> list:
    """The features of a current core with `features`, without the one a case misses."""
    return [name for name in (*features, *(name for name in _EXTRA_FEATURES if name not in features))
            if name != missing]


def listing_steps(providers: list) -> tuple:
    """What the fake core does for a listing: read it and answer `providers`."""
    return _READ, {"emit": {"type": "finished", "providers": providers}}


def check_steps(lane: bool) -> list:
    """What the fake core does before a run's or chat's request: answer the check
    with no refusal. Nothing where the SDK does not ask (`lane` is the run's
    control lane, False for a chat)."""
    if "settings" not in _core.RunOperation.__dataclass_fields__:
        return []
    return [_READ, {"emit": {"type": "checked", "id": _RUN_ID, "refusal": None, "control_lane": lane}}]


def control_lane(fields: dict) -> bool:
    """The lane the core answers for the runs of the replay."""
    prompt = fields.get("prompt")
    return (fields.get("permissions") == "user_cli" and not fields.get("max_used_percent")
            and not getattr(prompt, "images", None))


def core_read(core) -> bool:
    """Whether the SDK wrote anything to the last core."""
    path = core.path.with_name(_OBSERVED)
    return path.exists() and any(entry["event"] == "read" and entry["hex"] for entry in read_observations(path))


class FakeCore:
    """One copied fake core whose script is rewritten for each case."""

    def __init__(self, root):
        self.path = root / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
        install_sidecar(fake_core(), self.path, {"stdin": "on_demand", "steps": []}, _OBSERVED)

    def script(self, hello: dict, *steps: dict) -> None:
        """Rewrite what this core answers and forget what the last one was told."""
        for name in (_OBSERVED, "challenge.seen"):
            self.path.with_name(name).unlink(missing_ok=True)
        write_scenario(self.path.with_name(self.path.name + ".scenario.json"),
                       {"stdin": "on_demand", "steps": [{"emit": hello}, *steps]}, _OBSERVED)

    def client(self) -> Client:
        """A client of this core. It reads which core to start when it is made. This
        changes the environment, so no process may be starting at the same time."""
        with patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(self.path)}):
            return Client()

    @asynccontextmanager
    async def answering(self, hello: dict, *steps: dict):
        """Make this the core of every operation started inside, and wait for it to
        exit, so the next case can rewrite its script."""
        self.script(hello, *steps)
        with tracked():
            try:
                yield self.client()
            finally:
                await settle()


@functools.cache
def _real_hello() -> dict:
    """What the real core of this run says about itself."""
    finished = subprocess.run([str(real_core())], input=b"\n", capture_output=True, check=False, timeout=60)
    return json.loads(finished.stdout.splitlines()[0])


def ask_real_core(info) -> None:
    """Point the status queries of an inventory the fake core listed at the real
    one, which holds every rule of the answers. The fake delivers no default
    answers, so each query asks."""
    if info._inventory is None or info._inventory.origin is None:
        return
    hello = _real_hello()
    origin = dataclasses.replace(info._inventory.origin, path=real_core(), core_version=hello["core_version"],
                                 features=tuple(hello["features"]), system=sys.platform)
    object.__setattr__(info, "_inventory", dataclasses.replace(info._inventory, origin=origin, answers={}))


def changed_entries(paths: list, auth: bool = False, only: str | None = None) -> list:
    """The two inventory entries with each path of a change applied to both,
    or to `only` that provider."""
    facts = CASES["facts"]
    entries = json.loads(json.dumps([facts["entries"][provider] for provider in ("codex", "claude")]))
    for entry in entries:
        if auth:
            # An auth inventory reports another candidate and no run or chat facts.
            entry.update(json.loads(json.dumps(facts["auth_entries"][entry["provider"]])))
            entry["feature_checks"] = {"auth": entry["feature_checks"]["auth"]}
        for path, value in paths if only in (None, entry["provider"]) else ():
            node = entry
            for key in path[:-1]:
                node = node[key]
            if value == "$delete":
                node.pop(path[-1], None)
            else:
                node[path[-1]] = value
    return entries


def _queries(operation: str):
    """(name, keyword arguments) of each question about one changed inventory."""
    if operation == "auth":
        yield "auth", {"operation": "auth"}
        return
    yield "legacy", {}
    yield "legacy user_cli", {"permissions": "user_cli"}
    operation = "run" if operation == "models" else operation
    for permissions in ("prompt_only", "user_cli", "app_tools"):
        # The app profile is verified for ephemeral runs and chats only.
        only = (("ephemeral", False),) if permissions == "app_tools" else ()
        for session, resume in ((None, False), ("persistent", True), *only):
            base = {"operation": operation, "permissions": permissions, "session": session, "resume": resume}
            key = f"{permissions}|{session}|{resume}"
            yield key, base
            # The app profile has one entry; only its parts can be asked for besides it.
            names = _APP_PARTS if permissions == "app_tools" else CASES["queries"]["features"]
            for name in names:
                yield f"{key}|{name}", dict(base, selected=(name,))
            for tool in ("web_search", "image_generation"):
                yield f"{key}|{tool}", dict(base, native_tools=(tool,))
            yield f"{key}|templates", dict(base, selected=("image_input",), native_tools=("image_generation",))


async def record_facts(recorder) -> dict:
    """{"operation/change/provider": {query: outcome number}}."""
    core = FakeCore(recorder.root)
    facts = CASES["facts"]
    result = {}
    for operation, changes in facts["changes"].items():
        for name, paths, *only in changes:
            await _ask(recorder, core, result, operation, name, complete(facts["hello"]), paths, *only)
    for bit in facts["hello_missing"]:
        await _ask(recorder, core, result, "run", f"core without {bit}", complete(facts["hello"], bit), [],
                   missing=True)
    return result


async def _ask(recorder, core, result: dict, operation: str, name: str, features: list, paths: list,
               only: str | None = None, missing: bool = False) -> None:
    """Every query about the inventory of one changed fact, per provider."""
    # Auth facts carry the extension a request has to opt into.
    auth = operation == "auth"
    hello = dict(_HELLO, features=features)
    options = {"include_models": True} if operation == "models" else {"operation": operation}
    try:
        async with core.answering(hello, *listing_steps(changed_entries(paths, auth, only))) as client:
            infos = await client.list_providers(**options)
    except Exception as error:
        result[f"{operation}/{name}"] = {"list_providers": recorder.outcomes.number(recorder.failure(error))}
        return
    sent = [_SENT] if missing and core_read(core) else []
    for info in infos:
        ask_real_core(info)
        case = f"facts {operation}/{name}/{info.provider}"
        numbers = recorder.status_outcomes(info, {f"{case} {key}": query for key, query in _queries(operation)})
        answers = {key.removeprefix(f"{case} "): number for key, number in numbers.items()}
        # Invalid facts come back as an entry with an error instead of an exception.
        answers["inventory"] = recorder.outcomes.number([
            info.version, info.compatible, None if info.error is None else error_fields(info.error), *sent])
        if operation == "models":
            answers["models"] = recorder.outcomes.number([
                None if info.models is None else [list(dataclasses.astuple(model)) for model in info.models],
                None if info.model_catalog_error is None else error_fields(info.model_catalog_error)])
        result[f"{operation}/{name}/{info.provider}"] = answers


def _operations(recorder) -> dict:
    """{operation: (steps of the older core, call)}, each with a request today's code sends as usual."""
    workspace = str(recorder.workspace)

    async def sign_in(client):
        async with client.start_sign_in("codex", method="browser") as session:
            return await session.wait()

    async def open_session(client):
        session = await client.open_session(SessionRequest("codex", workspace, workspace_trusted=True))
        return [event.result async for event in session.events() if event.kind == "finished"]

    async def providers(client):
        return [[item.provider, item.version, item.compatible, item.auth_status, item.features]
                for item in await client.list_providers()]

    run = RunRequest("codex", workspace, Prompt.text("Synthetic."), deadline_seconds=30)
    done = {"run_id": _RUN_ID, "provider": "codex", "status": "succeeded", "text": "Ready.", "error": None}
    entries = [{key: value for key, value in entry.items() if key not in ("feature_checks", "features")}
               for entry in changed_entries([])]
    return {
        "run": ([_READ, {"emit": {"type": "finished", "result": done}}], lambda client: client.run(run)),
        "list_providers": ([_READ, {"emit": {"type": "finished", "providers": entries}}], providers),
        "open_session": ([_EOF], open_session),
        "start_sign_in": ([_EOF], sign_in),
        "auth_status": ([_EOF], lambda client: client.auth_status("codex")),
        "sign_out": ([_EOF], lambda client: client.sign_out("codex")),
        "install_cli": ([_EOF], lambda client: client.install_cli("codex")),
        "check_cli_update": ([_EOF], lambda client: client.check_cli_update("codex")),
        "update_cli": ([_EOF], lambda client: client.update_cli("codex")),
        "inspect_workspace_trust": ([_EOF], lambda client: client.inspect_workspace_trust(
            "claude", workspace, maintenance_window=True)),
    }


async def record_older_core(recorder) -> dict:
    """{operation: {"answer": outcome number}}."""
    core = FakeCore(recorder.root)
    hello = dict(_HELLO, core_version="0.1.0")
    result = {}
    with patch.object(uuid, "uuid4", return_value=uuid.UUID(_RUN_ID)):
        operations = _operations(recorder)
        for name in CASES["older_core"]["changes with Q4"]:
            steps, call = operations[name]
            try:
                async with core.answering(hello, *steps) as client:
                    found = await call(client)
            except Exception as error:
                found = error
            answer = reduce(recorder, found)
            result[name] = {"answer": recorder.outcomes.number([answer, _SENT] if core_read(core) else answer)}
    return result
