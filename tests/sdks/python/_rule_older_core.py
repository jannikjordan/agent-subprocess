"""The one rule by which answers may differ from the recording.

A core that lacks a required feature gets nothing from the SDK, and every
operation answers with one error. The recording predates this and stays as it
is, so the expected answer of those cases is built here, from the public
classes. The cases are picked by their names; no other case may differ, and
each of these has to give the new answer.
"""

import json
import re
from types import SimpleNamespace

from _rule_answers import SYSTEM
from _rule_public import reduce
from _rule_status import _STATUS_ROW
from _rule_values import CASES
from agent_subprocess import ProviderInfo, RunError, RunResult
from agent_subprocess._auth import AuthFinished, AuthResult
from agent_subprocess._install import InstallResult
from agent_subprocess._models import _Inventory
from agent_subprocess._session_events import SessionFailure, SessionResult
from agent_subprocess._trust import WorkspaceTrustError, WorkspaceTrustResult
from agent_subprocess._update import CliUpdateCheck, CliUpdateResult

TEXT = "The core is older than this SDK. Update the core or remove AGENT_SUBPROCESS_CORE_PATH."
# Cases of one system's recording that the rule covers, on every system the same.
CASES_PER_SYSTEM = 2549
# Run cases of the fake core's handshake section that are refusals, for each
# system. The fake core must not answer their check, so the real core does.
_OFF_MACOS = ("run max turns", "run native tools", "run reports")
REFUSED_RUNS = {"darwin": ("run native tools",), "linux": _OFF_MACOS, "win32": _OFF_MACOS}
# Event credit is not required (until B5), so a core without it is current and
# answers as recorded, like one with every feature.
CURRENT_HELLOS = ("/None", "/interactive_event_credit")
_PATTERN = re.compile(r"older_core |facts \w+/core without |replay handshake .+/(?!(?:None|interactive_event_credit)$)[^/]+$")
_ERROR = RunError("core_error", TEXT)
_ID = "0" * 32
_PLAIN = SimpleNamespace(scrub=lambda text: text)
# The auth actions and the provider each handshake or older core call names.
_AUTH = {"auth_status": ("codex", "status"), "sign_out": ("codex", "sign_out"),
         "start_sign_in": ("codex", "sign_in"), "gui": ("claude", "sign_in")}


def covered(key: str) -> bool:
    """Whether a case's hello lacks a required feature on purpose."""
    return _PATTERN.match(key) is not None


def check_refusals(expected: dict) -> None:
    """The refused runs are exactly the ones the fake core leaves to the real core,
    so no refusal is answered by the fake."""
    refused = {key.replace(CURRENT_HELLOS[1], CURRENT_HELLOS[0]) for key, answer in expected.items()
               if key.startswith(("replay handshake run ", "replay approvals run/")) and not covered(key)
               and json.dumps(answer[0] if key.startswith("replay approvals") else answer).startswith('["raise"')}
    named = {f"replay handshake {name}/None" for name in REFUSED_RUNS[SYSTEM]}
    if refused - named or named - refused:
        raise AssertionError(f"Refused runs differ from REFUSED_RUNS: {sorted(refused ^ named)}")


def answers(keys: list, queries) -> dict:
    """{case: the answer with a core lacking a feature}. `queries(operation)` gives
    the questions the facts section asks about an inventory."""
    return {key: json.loads(json.dumps(_answer(key, queries))) for key in keys}


def _entry(provider: str) -> ProviderInfo:
    return ProviderInfo(provider, error=_ERROR)


def _facts(key: str, queries) -> object:
    operation, provider, question = re.match(r"facts (\w+)/core without \w+/(\w+) (.+)$", key).groups()
    info = _entry(provider)
    # As the failed listing leaves it, so no question reaches a core.
    object.__setattr__(info, "_inventory", _Inventory(failure=_ERROR))
    if question == "inventory":
        return [info.version, info.compatible, [_ERROR.code, _ERROR.message, None, None, None]]
    query = dict(queries(operation))[question]
    try:
        return [list(_STATUS_ROW(row)) for row in info.feature_status(**query)]
    except Exception as error:
        return ["raise", type(error).__name__, str(error)]


def _answer(key: str, queries) -> object:
    if key.startswith("facts "):
        return _facts(key, queries)
    if key.startswith("older_core "):
        name = key.split(" ")[1]
        if name == "list_providers":
            return [[item.provider, item.version, item.compatible, item.auth_status, list(item.features)]
                    for item in map(_entry, ("codex", "claude"))]
        provider = "claude" if name == "inspect_workspace_trust" else "codex"
        return reduce(_PLAIN, _result(name, provider))
    name = key.removeprefix("replay handshake ").rsplit("/", 1)[0]
    for operation in ("run", "open_session"):
        if name.startswith(f"{operation} "):
            provider = CASES["handshake"][operation][name.removeprefix(f"{operation} ")][0]
            return reduce(_PLAIN, _result(operation, provider))
    if name == "list_providers":
        return reduce(_PLAIN, [_entry(provider) for provider in ("codex", "claude")])
    provider = {"gui": "claude", "inspect_workspace_trust": "claude"}.get(name, "codex")
    return reduce(_PLAIN, _result(name, provider))


def failed_auth(provider: str, action: str, error: RunError, stream: bool) -> object:
    """A sign-in operation that ends without an answer; a `stream` holds its events too."""
    result = AuthResult(_ID, provider, action, "failed", "unknown", error=error)
    return [[AuthFinished(result)], result] if stream else result


def _result(name: str, provider: str) -> object:
    """What the public call of `name` gives when the core is too old."""
    if name == "run":
        return RunResult(_ID, provider, "failed", error=_ERROR)
    if name == "open_session":
        failure = SessionFailure(_ERROR.code, TEXT, None, None, None)
        return [SessionResult(_ID, provider, "failed", failure, None)]
    if name in _AUTH:
        return failed_auth(*_AUTH[name], _ERROR, stream=name == "gui")
    if name == "install_cli":
        return InstallResult(provider, "error", error=_ERROR)
    if name == "check_cli_update":
        return CliUpdateCheck(provider, "error", error=_ERROR)
    if name == "update_cli":
        return CliUpdateResult(provider, "error", error=_ERROR)
    assert name == "inspect_workspace_trust", name
    return WorkspaceTrustError(WorkspaceTrustResult(
        _ID, provider, "error", "not_started", "stopped", code=_ERROR.code, reason="workspace_trust_transport",
        message="The core could not complete the workspace trust operation."))
