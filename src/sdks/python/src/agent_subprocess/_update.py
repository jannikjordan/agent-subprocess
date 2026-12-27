"""Types and wire codec for checking and running the official CLI updates."""

import re
from dataclasses import dataclass, field
from uuid import uuid4

from . import _protocol_tables as tables
from ._install import (
    _REMEDIES, InstalledCli, _text, accept_operation, artifact_field, decode_artifact, error_field,
    known_setup,
)
from ._models import Provider, RunError
from ._outcome import outcome_holds
from ._wire import (
    Field, Finished, _FORBIDDEN, _HELLO, _bad_frame, _encode, _is_bool, _is_object, _one_of, _provider,
)

_EARLY = (
    "invalid_request", "cancelled", "timeout", "core_error", "cli_missing", "permission_denied",
    "provider_error", "installer_verification_failed",
)
_STARTED = (
    "invalid_request", "cancelled", "timeout", "core_error", "installer_execution_failed",
    "installer_verification_failed",
)
_VERSION = re.compile(r"(?=.{1,32}\Z)[0-9]+\.[0-9]+\.[0-9]+")


@dataclass(frozen=True, slots=True)
class CliUpdateCheck:
    """The installed and available versions, or why no update can be offered."""

    provider: Provider
    outcome: str
    installed: InstalledCli | None = None
    available_version: str | None = None
    update_available: bool | None = None
    reason: str | None = None
    remedy: str | None = None
    setup_url: str | None = None
    error: RunError | None = None


@dataclass(frozen=True, slots=True)
class CliUpdateResult:
    """The versions before and after an update, or a typed failure.

    `updated` means that the version changed, not that it is the newest one.
    """

    provider: Provider
    outcome: str
    before: InstalledCli | None = None
    after: InstalledCli | None = None
    selected: InstalledCli | None = None
    remedy: str | None = None
    setup_url: str | None = None
    error: RunError | None = None


def _member(check):
    return Field(check, required=False, unique=True)


_RESULT = {
    "operation_id": Field(_text, unique=True),
    "provider": Field(_one_of(*tables.INSTALL_SOURCES), unique=True),
    "action": _member(_one_of("check", "update")),
    "outcome": Field(_one_of("checked", "updated", "unchanged", "error"), unique=True),
    "installed": artifact_field(),
    "before": artifact_field(),
    "after": artifact_field(),
    "selected": artifact_field(),
    "available_version": _member(lambda value: _text(value) and _VERSION.fullmatch(value) is not None),
    "update_available": _member(_is_bool),
    "reason": _member(_one_of("update_channel_unknown", "package_managed_installation")),
    "remedy": _member(_one_of(*_REMEDIES)),
    "setup_url": _member(_text),
    "error": error_field((*_EARLY, *_STARTED, "installer_busy", "installer_unavailable",
                          "installer_selection_mismatch", "update_check_failed")),
}
_FRAMES = {"hello": _HELLO, "finished": {
    "cli_update": Field(_is_object, inner=_RESULT, unique=True),
    "result": _FORBIDDEN, "providers": _FORBIDDEN, "session": _FORBIDDEN, "auth": _FORBIDDEN,
    "workspace_trust": _FORBIDDEN, "install_cli": _FORBIDDEN,
}}


@dataclass(slots=True)
class UpdateOperation:
    provider: Provider
    action: str
    budget: float
    custom_executable: bool
    operation_id: str = field(default_factory=lambda: uuid4().hex)
    greeted: bool = False
    terminal: bool = False

    def frame(self, seconds: float) -> bytes:
        _provider(self.provider, launch=True)
        return _encode(dict(type="cli_update", operation_id=self.operation_id, provider=self.provider,
                            action=self.action, deadline_seconds=seconds,
                            custom_executable=self.custom_executable))

    def inbound(self):
        return self

    def accept(self, line):
        hello, data = accept_operation(self, line, "cli_update", _FRAMES)
        if hello is not None:
            return hello
        error, outcome = data.get("error"), data["outcome"]
        success = outcome != "error"
        # A request the core could not read has no action to echo.
        unread = "action" not in data and not success and error is not None and error["code"] == "invalid_request"
        if self.action == "check":
            promised = "installed" in data and ("reason" in data or {"available_version", "update_available"} <= data.keys())
        else:
            promised = "before" in data and "after" in data
        if not ((data.get("action") == self.action or unread)
                and (not success or (outcome == "checked") == (self.action == "check"))
                and outcome_holds(success, error, promised)
                and known_setup(self.provider, data.get("setup_url"))):
            raise _bad_frame("Invalid update outcome.")
        self.terminal = True
        return Finished(self._result(outcome, data, RunError(**error) if error else None))

    def failure(self, error: RunError) -> Finished:
        return Finished(self._result("error", {}, error))

    def _result(self, outcome, data, error):
        shared = dict(remedy=data.get("remedy"), setup_url=data.get("setup_url"), error=error)
        if self.action == "check":
            return CliUpdateCheck(
                self.provider, outcome, decode_artifact(data.get("installed")),
                data.get("available_version"), data.get("update_available"), data.get("reason"), **shared,
            )
        return CliUpdateResult(
            self.provider, outcome, decode_artifact(data.get("before")),
            decode_artifact(data.get("after")), decode_artifact(data.get("selected")), **shared,
        )
