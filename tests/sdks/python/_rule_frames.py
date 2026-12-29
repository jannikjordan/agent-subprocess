"""What each public route tells the application for each frame a core can send.

`replay` delivers result frames of the auth, install, update and trust routes,
`handshake` removes one feature at a time from an otherwise complete hello, then all.
"""

import asyncio
import json
import tempfile
import uuid
from pathlib import Path
from contextlib import contextmanager
from unittest.mock import patch

from _repository import REPOSITORY
from _rule_approvals import approval_cases, written
from _rule_answers import SYSTEM, settle, tracked
from _rule_facts import _HELLO, _READ, _RUN_ID, _SENT, FakeCore, check_steps, complete, control_lane, core_read
from _rule_older_core import CURRENT_HELLOS, REFUSED_RUNS
from _rule_public import reduce
from _rule_values import CASES, request_fields
from agent_subprocess import Client, RunRequest, SessionRequest, _auth, _install, _session_api, _trust, _update
from agent_subprocess._transport import core_process as _process, spawn as _spawn

_CONFORMANCE = REPOSITORY / "tests" / "conformance"
# Fake cores that answer side by side; each rewrites its own script.
_CORES = 6
# The file by which the app tells the fake core that it read a challenge.
_SEEN = "challenge.seen"


def _frames(name: str):
    return json.loads((_CONFORMANCE / f"{name}.json").read_text("utf-8"))


async def _auth_call(client, provider: str, action: str, method: str | None, seen: Path | None = None,
                     **options):
    if action == "status":
        return await client.auth_status(provider)
    if action == "sign_out":
        return await client.sign_out(provider)
    async with client.start_sign_in(provider, method=method, **options) as session:
        events = []
        async for event in session.events():
            events.append(event)
            if seen and type(event).__name__.endswith("Challenge"):
                seen.touch()
        return [events, await session.wait()]


def _auth_cases():
    """(name, call, frames after the hello) of every outcome on every auth route."""
    table = CASES["replay"]["auth"]
    for route in table["routes"]:
        provider, action, method = route
        call = lambda client, core, route=route: _auth_call(client, *route, core.path.with_name(_SEEN))
        base = {"auth_id": _RUN_ID, "provider": provider, "action": action}

        def event(sequence, kind, data, base=base):
            return {"emit": {"type": "auth_event", **base, "sequence": sequence, "kind": kind, "data": data}}

        def finished(outcome, status, plan=None, error=None, cancellation=None, base=base):
            return {"emit": {"type": "finished", "auth": {
                **base, "outcome": outcome, "status": status, "plan": plan, "error": error,
                "cancellation": cancellation}}}

        started = [event(1, "started", {})]
        kind = _challenge_kind(method) if action == "sign_in" else None
        challenged = [*started, event(2, kind, table["challenges"][kind])] if kind else started
        name = "/".join(map(str, route))
        for label, challenge in table["bad_challenges"].items():
            if challenge[0] == kind:
                yield f"{name}/challenge {label}", call, [*started, event(2, *challenge)]
        # The core ends only after the app read the challenge, so their order is fixed.
        seen = [{"wait_for_file": _SEEN, "timeout_ms": 10000}] if _is_challenge(challenged) else []
        for status in CASES["replay"]["auth_states"]:
            for plan in (None, "plus"):
                yield (f"{name}/succeeded {status} {plan}", call,
                       [*challenged, *seen, finished("succeeded", status, plan)])
        codes = [(code, "Synthetic.") for code in CASES["replay"]["auth_codes"]]
        codes += [("auth_flow_failed", message) for message in table["passed_messages"]]
        befores = {"unstarted": [], "started": started, "challenged": challenged}
        statuses = CASES["replay"]["auth_states"]
        # Only a GUI sign-in's answer depends on how far it got.
        if method != "gui":
            befores, statuses = {"started": started}, ("unknown", "signed_out")
        for code, message in codes:
            outcome = {"timeout": "timed_out", "cancelled": "cancelled"}.get(code, "failed")
            for label, before in befores.items():
                for status in statuses:
                    yield (f"{name}/{code} {message} {label} {status}", call,
                           [*before, finished(outcome, status, None, {"code": code, "message": message})])
        yield f"{name}/timeout as failed", call, [finished("failed", "unknown", error={"code": "timeout", "message": "x"})]
        yield f"{name}/cancellation", call, [finished("cancelled", "unknown", None,
                                                      {"code": "cancelled", "message": "x"}, "accepted")]
    for index, frame in enumerate(_frames("auth-invalid-frames")):
        yield f"invalid {index}", lambda client, core: client.auth_status("codex"), [{"emit": frame}]


def _is_challenge(frames: list) -> bool:
    """Whether the last frame is a challenge, which the app has to act on."""
    return bool(frames) and frames[-1]["emit"]["kind"].endswith("_challenge")


def _challenge_kind(method: str) -> str:
    return {"browser": "browser_challenge", "device": "device_challenge", "terminal": "terminal_started",
            "gui": "gui_started"}[method]


def _operation_frame(member: str, provider: str, body: dict) -> list:
    return [{"emit": {"type": "finished", member: {"operation_id": _RUN_ID, "provider": provider, **body}}}]


def _install_cases():
    for provider in CASES["replay"]["providers"]:
        call = lambda client, core, provider=provider: client.install_cli(provider)
        bodies = [*_frames("install-invalid-frames"), *CASES["replay"]["install"]]
        for index, body in enumerate(bodies):
            yield f"{provider}/{index}", call, _operation_frame("install_cli", provider, _filled(body, provider))


def _update_cases():
    valid, invalid = _frames("update-valid-frames"), _frames("update-invalid-frames")
    for provider in CASES["replay"]["providers"]:
        for label, bodies in (("valid", valid), ("invalid", invalid), ("changed", CASES["replay"]["update"])):
            for index, body in enumerate(bodies):
                action = body.get("action", "check")
                call = (lambda client, core, p=provider: client.check_cli_update(p)) if action == "check" else (
                    lambda client, core, p=provider: client.update_cli(p))
                body = _filled(body, provider)
                yield f"{provider}/{label} {index}", call, _operation_frame("cli_update", provider, body)


def _filled(body: dict, provider: str) -> dict:
    """Shared frames name the codex setup page; a claude request gets its own."""
    text = json.dumps(body)
    for name, pages in CASES["replay"]["setup_pages"].items():
        if provider == "claude" and name == "codex":
            text = text.replace(pages, CASES["replay"]["setup_pages"]["claude"])
    return json.loads(text)


def _trust_cases(recorder):
    shared = _frames("workspace-trust")
    folder = str(recorder.workspace)
    routes = {
        "inspect": lambda client, core: client.inspect_workspace_trust("codex", folder, maintenance_window=True),
        "preview": lambda client, core: client.grant_workspace_trust(
            "codex", folder, maintenance_window=True, dry_run=True),
        "grant": lambda client, core: client.grant_workspace_trust(
            "codex", folder, maintenance_window=True, consent=True, preview_token="v1:" + "0" * 64),
    }
    replies = {name: shared[name] for name in ("preview", "cancelled", "refused", "invalid_request")}
    replies.update(CASES["replay"]["trust"])
    for reason in CASES["replay"]["trust_reasons"]:
        replies[f"reason {reason}"] = {**shared["refused"], "error": {**shared["refused"]["error"], "reason": reason}}
    for code in CASES["replay"]["trust_codes"]:
        replies[f"code {code}"] = {**shared["refused"], "error": {**shared["refused"]["error"], "code": code}}
    for name, reply in replies.items():
        body = json.loads(json.dumps(reply).replace("$cwd", json.dumps(folder)[1:-1]))
        for route, call in routes.items():
            yield f"{route}/{name}", call, _operation_frame("workspace_trust", "codex", body)


def _handshake_cases(recorder):
    """One request per opt-in, against a hello that lacks exactly one feature."""
    workspace = str(recorder.workspace)
    calls, lanes = {}, {}
    for name, (provider, base, chosen) in CASES["handshake"]["run"].items():
        fields = request_fields(provider, CASES["bases"]["run"][base], chosen, workspace)
        calls[f"run {name}"] = lambda client, core, fields=fields: client.run(RunRequest(**fields))
        lanes[f"run {name}"] = control_lane(fields)
    for name, (provider, base, chosen) in CASES["handshake"]["open_session"].items():
        fields = request_fields(provider, CASES["bases"]["open_session"][base], chosen, workspace)

        async def open_session(client, core, fields=fields):
            session = await client.open_session(SessionRequest(**fields))
            return [event.result async for event in session.events() if event.kind == "finished"]

        calls[f"open_session {name}"] = open_session
        lanes[f"open_session {name}"] = False
    calls.update({
        "list_providers": lambda client, core: client.list_providers(operation="auth"),
        "auth_status": lambda client, core: client.auth_status("codex"),
        "gui": lambda client, core: _auth_call(client, "claude", "sign_in", "gui"),
        "install_cli": lambda client, core: client.install_cli("codex"),
        "check_cli_update": lambda client, core: client.check_cli_update("codex"),
        "inspect_workspace_trust": lambda client, core: client.inspect_workspace_trust(
            "claude", workspace, maintenance_window=True),
    })
    features = CASES["facts"]["hello"]
    for name, call in calls.items():
        for missing in (None, *features):
            yield f"{name}/{missing}", call, complete(features, missing), lanes.get(name)
        # With every bit gone, the order of two checks shows.
        yield f"{name}/all", call, [], lanes.get(name)


async def _replayed(recorder, cases, features: list | None = None, writes: bool = False) -> dict:
    """{name: outcome number} of each case, with as many fake cores as `_CORES`.

    A case is (name, call, steps): with `features` the steps follow the hello,
    else the case names the features of its own hello. A fourth member says that
    the fake core answers the check of this run or chat, with that control lane.
    """
    cores = asyncio.Queue()
    for number in range(_CORES):
        # Not named with uuid4, which this section holds still.
        core = FakeCore(Path(tempfile.mkdtemp(prefix="frames-", dir=recorder.root)))
        # Made before any case starts: a changing environment breaks a concurrent start.
        cores.put_nowait((core, core.client()))

    real = Client()

    async def one(name, call, extra, lane=None):
        if features is None:
            hello, steps = dict(_HELLO, features=extra), (_READ,)
        else:
            hello, steps = dict(_HELLO, features=features), (_READ, *extra)
        older = features is None and not name.endswith(CURRENT_HELLOS)
        if lane is not None and not older:
            steps = (*check_steps(lane), *steps)
        core, client = await cores.get()
        try:
            core.script(hello, *steps)
            with tracked():
                try:
                    refused = features is None and not older and name.rsplit("/", 1)[0] in REFUSED_RUNS[SYSTEM]
                    answer = await call(real if refused else client, core)
                except Exception as error:
                    answer = error
                await settle()
            found = reduce(recorder, answer)
            if writes:
                found = [found, recorder.scrub(written(core))]
            if older and core_read(core):
                found = [found, _SENT]
        finally:
            cores.put_nowait((core, client))
        return name, recorder.outcomes.number(found)

    async with asyncio.TaskGroup() as group:
        tasks = [group.create_task(one(*case)) for case in cases]
    return dict(task.result() for task in tasks)


@contextmanager
def _fixed_ids():
    """Every operation the shared frames answer gets the id they name."""
    fixed = uuid.UUID(_RUN_ID)
    with patch.object(uuid, "uuid4", return_value=fixed):
        with patch.multiple(_auth, uuid4=lambda: fixed), patch.multiple(_install, uuid4=lambda: fixed), \
                patch.multiple(_update, uuid4=lambda: fixed), patch.multiple(_trust, uuid4=lambda: fixed), \
                patch.multiple(_session_api, uuid4=lambda: fixed):
            yield


async def record_replay(recorder) -> dict:
    """{route: {case: {"answer": number}}}."""
    bits = complete(CASES["facts"]["hello"])
    # A terminal sign-in asks for a Windows console, which a test host may lack.
    console = patch.object(_process, "_windows_has_console", return_value=True)
    spawn_console = patch.object(_spawn, "_windows_has_console", return_value=True)
    with _fixed_ids(), console, spawn_console:
        found = {
            route: await _replayed(recorder, cases, bits)
            for route, cases in (("auth", _auth_cases()), ("install", _install_cases()),
                                 ("update", _update_cases()), ("trust", _trust_cases(recorder)))
        }
        found["handshake"] = await _replayed(recorder, _handshake_cases(recorder))
        # Event credit follows the pace of the reader, so the fake core, which reads
        # line by line, gets none.
        with patch.object(_session_api._ReceiptDispatcher, "acknowledge", lambda *_: None):
            found["approvals"] = await _replayed(recorder, approval_cases(recorder), bits, writes=True)
    return found
