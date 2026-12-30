"""The usage guard and the usage inventory, with fake CLIs that answer the quota."""

import json
import os
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

from _rule_public import reduce
from _rule_values import CASES, CODEX_ACCOUNT, PROVIDERS, request_fields
from _scenarios import write_scenario
from agent_subprocess import Client, RunRequest

_ROUTING = {"chatgptAccountId": "synthetic", "backendOrigin": "https://chatgpt.com",
            "accountRoutingOverride": "NO_CONSTRAINT"}
_STORED_ACCOUNT = {"accountUuid": "synthetic-account", "organizationUuid": "synthetic-organization",
                   "emailAddress": "user@example.test", "organizationName": "Synthetic",
                   "profileFetchedAt": 1_700_000_000_000}
_RESETS = "2031-01-01T00:00:00Z"


def _rpc(number: int, method: str, result: dict) -> list:
    return [{"expect": {"id": number, "method": method}}, {"send": {"id": number, "result": result}}]


def _codex(workspace: Path, used: int) -> dict:
    """The App Server script that reads the quota, then one exec run."""
    account = {**CODEX_ACCOUNT, "workspaceRouting": _ROUTING}
    auth = {"authMethod": "chatgpt", "requiresOpenaiAuth": True}
    config = {"config": {"model_provider": "openai", "chatgpt_base_url": "https://chatgpt.com/backend-api/"},
              "origins": {}}
    window = {"windowDurationMins": 10080, "usedPercent": used, "resetsAt": 1_950_000_000}
    script = [
        *_rpc(1, "initialize", {"codexHome": str(workspace.parent / "home" / ".codex")}),
        {"expect": {"method": "initialized"}},
        *_rpc(2, "account/read", account), *_rpc(3, "getAuthStatus", auth), *_rpc(4, "config/read", config),
        *_rpc(5, "config/read", config), *_rpc(6, "account/read", account),
        *_rpc(7, "account/rateLimits/read",
              {"accountId": "synthetic", "rateLimits": {"limitId": "codex", "primary": window}}),
        *_rpc(8, "account/read", account), *_rpc(9, "getAuthStatus", auth), {"expect_eof": True},
    ]
    answer = {"type": "item.completed", "item": {"id": "answer", "type": "agent_message", "text": "OK"}}
    return {"version": CASES["clis"]["current"]["codex"], "account": {"result": account},
            "session": {"script": script},
            "run": {"steps": [{"read_stdin": {"expect": "Synthetic."}}, {"emit": answer},
                              {"emit": {"type": "turn.completed"}}]}}


def _claude(home: Path, used: int) -> dict:
    """A signed-in Claude CLI that reports the weekly quota before the prompt."""
    week = {"utilization": used, "resets_at": _RESETS}

    def reply(number, body):
        return {"send": {"type": "control_response",
                         "response": {"subtype": "success", "request_id": number, "response": body}}}

    script = [
        {"expect": {"type": "control_request", "request_id": "initialize"}},
        reply("initialize", {"account": {"email": "user@example.test", "organization": "Synthetic",
                                         "subscriptionType": "max", "apiProvider": "firstParty"},
                             "stored_login_organization_uuid": "synthetic-organization"}),
        {"expect": {"type": "control_request", "request_id": "usage"}},
        reply("usage", {"rate_limits_available": True, "rate_limits": {"seven_day": week}}),
        {"expect": {"type": "user"}},
        {"send": {"type": "system", "subtype": "init", "session_id": "synthetic", "tools": [],
                  "mcp_servers": [], "apiKeySource": "none", "permissionMode": "dontAsk"}},
        {"send": {"type": "result", "subtype": "success", "is_error": False, "result": "OK", "num_turns": 1,
                  "session_id": "synthetic"}},
    ]
    account = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
               "subscriptionType": "max", "configDirectory": str(home / ".claude")}
    return {"version": "999.0.0 (Claude Code)", "account": {"result": account}, "session": {"script": script}}


@contextmanager
def _signed_in(root: Path, used: int):
    """A home whose stored Claude account has `used` percent of the week."""
    home = Path(tempfile.mkdtemp(prefix="usage-", dir=root))
    (home / ".claude").mkdir()
    cached = {"accountUuid": "synthetic-account", "fetchedAtMs": int(time.time() * 1000),
              "utilization": {"seven_day": {"utilization": used, "resets_at": _RESETS}}}
    (home / ".claude.json").write_text(
        json.dumps({"oauthAccount": _STORED_ACCOUNT, "cachedUsageUtilization": cached}), "utf-8")
    elsewhere = str(home / "conflicting")
    with patch.dict(os.environ, {"HOME": str(home), "USERPROFILE": str(home),
                                 "ANTHROPIC_CONFIG_DIR": elsewhere, "ANTHROPIC_PROFILE": "conflicting"}):
        # The record lies beside the default store.
        os.environ.pop("CLAUDE_CONFIG_DIR", None)
        yield home


def _client(recorder, home: Path, name: str, used: int) -> Client:
    overrides = {}
    for provider in PROVIDERS:
        path = home / f"{provider}.scenario.json"
        scenario = _claude(home, used) if provider == "claude" else _codex(recorder.workspace, used)
        write_scenario(path, scenario, f"{name}.{provider}.observations.jsonl")
        overrides[provider] = (str(recorder.fake), str(path))
    return Client(executables=overrides)


async def record_usage(recorder) -> dict:
    """{case: {question: number}} of guarded runs below and above each threshold."""
    result = {}
    for used in CASES["usage"]["used"]:
        for name, provider, chosen in CASES["usage"]["runs"]:
            case = f"{provider}/{used}/{name}"
            base = CASES["bases"]["run"]["plain"]
            with _signed_in(recorder.root, used) as home:
                fields = request_fields(provider, base, chosen, str(recorder.workspace))
                try:
                    found = await _client(recorder, home, "run", used).run(RunRequest(**fields))
                except Exception as error:
                    found = error
                result[case] = {"answer": recorder.outcomes.number(reduce(recorder, found))}
        with _signed_in(recorder.root, used) as home:
            client = _client(recorder, home, "inventory", used)
            for operation in (None, "run"):
                infos = await client.list_providers(include_usage=True, operation=operation, deadline_seconds=60)
                result[f"inventory/{used}/{operation}"] = {
                    info.provider: recorder.outcomes.number(reduce(recorder, info)) for info in infos}
    return result
