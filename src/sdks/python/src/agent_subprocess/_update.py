"""Types and wire codec for checking and running the official CLI updates."""

from dataclasses import dataclass, field
from uuid import uuid4

from . import _protocol_frames as frames
from . import _protocol_tables as tables
from ._install import InstalledCli, accept_operation, decode_artifact, known_setup
from ._models import Provider, RunError, _restore_slots
from ._outcome import outcome_holds
from ._codec.errors import _bad_frame
from ._codec.outbound import _encode, _provider
from ._codec.results import Finished, OperationFacts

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
class VersionCheck:
    """Whether the version an update left starts and fits the library.

    `status` is `ok`, `unfit` or `unproven`. It is checked before the first
    prompt. `code` and `message` say why it is not `ok`.
    """

    status: str
    code: str | None = None
    message: str | None = None


@dataclass(frozen=True, slots=True)
class CliUpdateResult:
    """The versions before and after an update, or a typed failure.

    `updated` means that the version changed, not that it is the newest one.
    `after` is None when `check` is `unfit` because the new version has no
    version to name or is gone.
    """

    provider: Provider
    outcome: str
    before: InstalledCli | None = None
    after: InstalledCli | None = None
    selected: InstalledCli | None = None
    remedy: str | None = None
    setup_url: str | None = None
    error: RunError | None = None
    check: VersionCheck | None = None

    __setstate__ = _restore_slots


_FRAMES = {"hello": frames.HELLO, "finished": frames.UPDATE_FINISHED}


def _check_holds(data):
    """Whether a check, in any result, is as the schema's result shapes say:
    `ok` names the version, anything else says why."""
    check = data.get("check")
    if check is None:
        return True
    diagnostics = tables.CHECK_DIAGNOSTICS.get(check["status"])
    return "after" in data if diagnostics is None else set(diagnostics) <= check.keys()


@dataclass(slots=True)
class UpdateOperation(OperationFacts):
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
                            custom_executable=self.custom_executable,
                            version_check=True))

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
            # A success carries the check this SDK asked for.
            promised = "before" in data and "check" in data
        if not ((data.get("action") == self.action or unread)
                and (not success or (outcome == "checked") == (self.action == "check"))
                and outcome_holds(success, error, promised)
                and known_setup(self.provider, data.get("setup_url"))
                and _check_holds(data)):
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
        check = data.get("check")
        return CliUpdateResult(
            self.provider, outcome, decode_artifact(data.get("before")),
            decode_artifact(data.get("after")), decode_artifact(data.get("selected")), **shared,
            check=None if check is None else VersionCheck(check["status"], check.get("code"), check.get("message")),
        )
