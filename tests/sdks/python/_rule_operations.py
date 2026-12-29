"""Every maintenance route of the public API on the current core, with fake CLIs."""

import os
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

import test_native_sessions as scripts
from _rule_frames import _SEEN, _auth_call
from _rule_launches import _claude as _claude_chat, _codex as _codex_chat
from _rule_public import reduce
from _rule_values import CASES, value
from _scenarios import install_sidecar
from agent_subprocess import Client, Prompt, RunRequest, SessionRequest
from test_host_auth import ELIGIBLE, HANDSHAKE, LOGIN_ID, OUT, challenge, completed, read_account, start
from test_workspace_trust import make_trust_profile

_DEADLINE = 60
_TRUST_SERVER = Path(__file__).with_name("_trust_app_server.py")


async def _sign_in(client, provider: str, method: str, **options):
    return await _auth_call(client, provider, "sign_in", method, **options)


def _cli(recorder, directory: Path, name: str, scenario: dict) -> str:
    """A CLI of its own: authentication refuses an executable with arguments."""
    binary = directory / f"{name}{recorder.fake.suffix}"
    install_sidecar(recorder.fake, binary, scenario, f"{name}.observations.jsonl")
    return str(binary)


def _codex(script: list) -> dict:
    return {"version": CASES["clis"]["current"]["codex"], "session": {"script": [*HANDSHAKE, *script]}}


def _claude(account: dict) -> dict:
    return {"version": CASES["clis"]["current"]["claude"], "record_env": ["CLAUDE_CONFIG_DIR"],
            "account": {"report_config_dir": True, "result": account}, "logout": {"expect_argv": ["auth", "logout"]}}


async def _made(**options) -> list:
    return sorted(Client(**options)._executables)


async def _answer(recorder, result: dict, case: str, call) -> None:
    try:
        found = await call()
    except Exception as error:
        found = error
    result[case] = {"answer": recorder.outcomes.number(reduce(recorder, found))}


async def _accounts(recorder, directory: Path, result: dict) -> None:
    """Status and sign-out of each account variant, and a device sign-in."""
    updated = {"send": {"method": "account/updated", "emittedAtMs": 1,
                        "params": {"authMode": None, "planType": None, "reason": None}}}
    for name, account in CASES["operations"]["codex_accounts"].items():
        client = Client(executables={"codex": _cli(recorder, directory, f"status-{name}",
                                                   _codex(read_account(2, account)))})
        await _answer(recorder, result, f"auth_status/codex/{name}",
                      lambda: client.auth_status("codex", deadline_seconds=_DEADLINE))
    logout = [*read_account(2, ELIGIBLE), {"expect": {"id": 3, "method": "account/logout"}},
              {"send": {"id": 3, "result": {}}}, updated, *read_account(4, OUT)]
    for name, script in (("signed_in", logout), ("signed_out", [*read_account(2, OUT), {"expect_eof": True}])):
        client = Client(executables={"codex": _cli(recorder, directory, f"logout-{name}", _codex(script))})
        await _answer(recorder, result, f"sign_out/codex/{name}",
                      lambda: client.sign_out("codex", deadline_seconds=_DEADLINE))
    # A challenge nobody has read is dropped when the sign-in ends, so the CLI ends it only after that.
    device = _codex([start(), completed(LOGIN_ID, True), challenge("SYNT-HETIC"),
                     {"wait_for_file": _SEEN, "timeout_ms": 10000}, *read_account(3, ELIGIBLE)])
    client = Client(executables={"codex": _cli(recorder, directory, "device", device)})
    await _answer(recorder, result, "start_sign_in/codex/device",
                  lambda: _sign_in(client, "codex", "device", seen=directory / _SEEN,
                                   deadline_seconds=_DEADLINE))
    for name, account in CASES["operations"]["claude_accounts"].items():
        client = Client(executables={"claude": _cli(recorder, directory, f"claude-{name}", _claude(account))})
        await _answer(recorder, result, f"auth_status/claude/{name}",
                      lambda: client.auth_status("claude", deadline_seconds=_DEADLINE))
        await _answer(recorder, result, f"sign_out/claude/{name}",
                      lambda: client.sign_out("claude", deadline_seconds=_DEADLINE))


async def _refusals(recorder, directory: Path, result: dict) -> None:
    """Arguments every route refuses, an app's own executable and a missing CLI."""
    workspace = str(recorder.workspace)
    client = Client()
    calls = {
        "auth_status/provider": lambda: client.auth_status("other"),
        "auth_status/deadline": lambda: client.auth_status("codex", deadline_seconds=0),
        "sign_out/provider": lambda: client.sign_out("other"),
        "start_sign_in/method": lambda: _sign_in(client, "codex", "other"),
        "start_sign_in/provider": lambda: _sign_in(client, "other", "browser"),
        "start_sign_in/codex terminal": lambda: _sign_in(client, "codex", "terminal"),
        "start_sign_in/codex gui": lambda: _sign_in(client, "codex", "gui"),
        "start_sign_in/claude device": lambda: _sign_in(client, "claude", "device"),
        "install_cli/provider": lambda: client.install_cli("other"),
        "install_cli/deadline": lambda: client.install_cli("codex", deadline_seconds=-1),
        "check_cli_update/provider": lambda: client.check_cli_update("other"),
        "update_cli/provider": lambda: client.update_cli("other"),
        "list_providers/operation": lambda: client.list_providers(operation="other"),
        "list_providers/usage": lambda: client.list_providers(include_usage=1),
        "list_providers/models": lambda: client.list_providers(include_models=1),
    }
    run = RunRequest("codex", workspace, Prompt.text("Synthetic."), deadline_seconds=30)
    calls.update({
        "run/no executable parts": lambda: Client(executables={"codex": ()}).run(run),
        "run/empty executable part": lambda: Client(executables={"codex": ("",)}).run(run),
        "client/relative executable": lambda: _made(executables={"codex": "codex --flag"}),
        "client/empty executable": lambda: _made(executables={"codex": ""}),
        "client/unknown provider": lambda: _made(executables={"other": workspace}),
        "inspect_workspace_trust/relative folder": lambda: client.inspect_workspace_trust(
            "codex", "relative", maintenance_window=True),
        "grant_workspace_trust/flag": lambda: client.grant_workspace_trust(
            "codex", workspace, maintenance_window=True, dry_run=1),
        "grant_workspace_trust/token": lambda: client.grant_workspace_trust(
            "codex", workspace, maintenance_window=True, consent=True, preview_token="v1:x"),
    })
    own = Client(executables=dict.fromkeys(("claude", "codex"), str(directory / "absent")))
    for provider in ("claude", "codex"):
        calls.update({
            f"install_cli/{provider}/own": lambda provider=provider: own.install_cli(provider),
            f"check_cli_update/{provider}/own": lambda provider=provider: own.check_cli_update(provider),
            f"update_cli/{provider}/own": lambda provider=provider: own.update_cli(provider),
            f"check_cli_update/{provider}/missing": lambda provider=provider: client.check_cli_update(provider),
            f"update_cli/{provider}/missing": lambda provider=provider: client.update_cli(provider),
            f"auth_status/{provider}/missing": lambda provider=provider: client.auth_status(provider),
            f"inspect_workspace_trust/{provider}/no window": lambda provider=provider:
                client.inspect_workspace_trust(provider, workspace, maintenance_window=False),
        })
    for case, call in calls.items():
        await _answer(recorder, result, case, call)


@contextmanager
def _trust_fixture(recorder, provider: str):
    """A trust store of its own and the CLI the core accepts for it."""
    root = Path(tempfile.mkdtemp(prefix="trust-", dir=recorder.root)).resolve()
    workspace, profile = root / "work", root / "profile"
    workspace.mkdir()
    make_trust_profile(profile)
    (root / "policy").mkdir()
    make_trust_profile(root / "elsewhere")
    (profile / "fixture-mode").write_text("normal", "utf-8")
    script = root / "app-server.py"
    source = _TRUST_SERVER.read_text("utf-8") if provider == "codex" else (
        "import sys\nassert sys.argv[1:] == ['--version']\nprint('2.1.360 (Claude Code)')\n")
    script.write_text(source, "utf-8")
    store = profile / ("config.toml" if provider == "codex" else ".claude.json")
    store.touch(mode=0o600)
    if provider == "claude":
        store.write_text("{}", "utf-8")
    executable = str(Path(sys.executable).resolve())
    environment = {
        "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(root), "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI": executable,
        "HOME": str(root / "elsewhere"), "USERPROFILE": str(root / "elsewhere"),
        "CODEX_HOME": str(profile), "CLAUDE_CONFIG_DIR": str(profile),
    }
    with patch.dict(os.environ, environment):
        recorder.add_path(root, f"$trust-{provider}")
        yield Client(executables={provider: (executable, str(script))}), workspace


async def _trust(recorder, result: dict) -> None:
    """Inspect, preview, grant and revoke, and each missing consent."""
    for provider in ("codex", "claude"):
        with _trust_fixture(recorder, provider) as (client, workspace):
            options = {"maintenance_window": True, "deadline_seconds": _DEADLINE}

            async def step(case, call):
                await _answer(recorder, result, f"{case}/{provider}", call)

            await step("inspect_workspace_trust", lambda: client.inspect_workspace_trust(provider, workspace, **options))
            for action in ("grant", "revoke"):
                change = getattr(client, f"{action}_workspace_trust")
                await step(f"{action}_workspace_trust/unconsented",
                           lambda: change(provider, workspace, **options))
                try:
                    preview = await change(provider, workspace, dry_run=True, **options)
                except Exception as error:
                    preview = error
                result[f"{action}_workspace_trust/preview/{provider}"] = {
                    "answer": recorder.outcomes.number(reduce(recorder, preview))}
                report = getattr(preview, "report", None)
                token = report.preview_token if report else None
                await step(f"{action}_workspace_trust/consent",
                           lambda: change(provider, workspace, consent=True, preview_token=token, **options))


async def _commands(recorder, directory: Path, result: dict) -> None:
    """What an open chat answers to commands it must refuse."""
    opened = {"cwd": str(recorder.workspace), "workspace_trusted": True}
    for provider in ("claude", "codex"):
        if provider == "claude":
            scenario = _claude_chat(recorder, "default")
        else:
            scenario = _codex_chat(recorder, "open_session", [], ephemeral=False)
            # No turn is sent: the chat only has to stay open while it refuses.
            script = scenario["session"]["script"]
            unused = len(scripts.codex_turn(7, "Synthetic.")) + 1
            scenario["session"]["script"] = [*script[:-unused], {"expect_eof": True}]
        client = Client(executables={provider: _cli(recorder, directory, f"commands-{provider}", scenario)})
        async with await client.open_session(SessionRequest(provider, **opened)) as session:
            async for event in session.events():
                if event.kind in ("session", "finished"):
                    break
            for name, method, arguments, options in CASES["operations"]["commands"]:
                await _answer(recorder, result, f"session/{name}/{provider}", lambda: getattr(session, method)(
                    *(value(item, "") for item in arguments), **options))


async def record_operations(recorder) -> dict:
    """{case: {"answer": outcome number}}."""
    directory = Path(tempfile.mkdtemp(prefix="operations-", dir=recorder.root))
    Path(os.environ["CLAUDE_CONFIG_DIR"]).mkdir(exist_ok=True)
    result: dict = {}
    await _accounts(recorder, directory, result)
    await _refusals(recorder, directory, result)
    await _trust(recorder, result)
    await _commands(recorder, directory, result)
    return result
