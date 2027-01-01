"""Workspace trust result types and protocol codec."""

from dataclasses import dataclass, field
from pathlib import Path
from uuid import uuid4

from . import _protocol_frames as frames, _protocol_tables as tables
from ._install import accept_operation
from ._models import Provider, RunError
from ._outcome import outcome_holds
from ._codec.errors import _bad_frame, _bad_request
from ._codec.outbound import _encode, _path_text, _provider
from ._codec.results import Finished, OperationFacts


@dataclass(frozen=True, slots=True)
class WorkspaceTrustState:
    """Stored and effective trust, with the inherited source when present."""

    stored: str
    effective: str
    inherited_from: str | None = field(default=None, repr=False)


@dataclass(frozen=True, slots=True)
class WorkspaceTrustReport:
    """Validated display values and observed or proposed trust."""

    workspace: str = field(repr=False)
    profile: str = field(repr=False)
    disposition: str
    prior: WorkspaceTrustState = field(repr=False)
    current: WorkspaceTrustState = field(repr=False)
    preview_token: str | None = field(default=None, repr=False)
    future_linked_checkouts: str | None = field(default=None, repr=False)
    preview_note: str | None = field(default=None, repr=False)
    splits_hard_links: bool = False


@dataclass(frozen=True, slots=True)
class WorkspaceTrustResult:
    """Terminal outcome with independent mutation and helper states."""

    operation_id: str
    provider: Provider
    outcome: str
    mutation_state: str
    helper_state: str
    report: WorkspaceTrustReport | None = field(default=None, repr=False)
    code: str | None = None
    reason: str | None = None
    message: str | None = field(default=None, repr=False)
    effective_root: str | None = field(default=None, repr=False)


class WorkspaceTrustError(Exception):
    """A trust operation failed or was cancelled. See result for its state."""

    def __init__(self, result: WorkspaceTrustResult):
        """Keep the structured result without displaying paths or provider data."""
        super().__init__(result.code)
        self.result = result

    def __reduce__(self):
        return type(self), (self.result,), self.__dict__


_FRAMES = {"hello": frames.HELLO, "finished": frames.TRUST_FINISHED}


@dataclass(slots=True)
class TrustOperation(OperationFacts):
    provider: Provider
    folder: str | Path = field(repr=False)
    action: str
    budget: float
    maintenance_window: bool
    dry_run: bool
    consent: bool
    preview_token: str | None = field(repr=False)
    executable: tuple[str, ...] | None = field(repr=False)
    operation_id: str = field(default_factory=lambda: uuid4().hex)
    dispatched: bool = False
    greeted: bool = False
    terminal: bool = False

    def frame(self, seconds: float) -> bytes:
        folder = _path_text(self.folder, "workspace")
        _provider(self.provider, launch=True)
        if any(type(flag) is not bool for flag in (self.maintenance_window, self.dry_run, self.consent)):
            raise _bad_request("Workspace trust flags must be booleans.")
        frame = dict(type="workspace_trust", operation_id=self.operation_id, provider=self.provider,
                     folder=folder, action=self.action, deadline_seconds=seconds,
                     maintenance_window=self.maintenance_window, dry_run=self.dry_run, consent=self.consent)
        if self.preview_token is not None:
            if not isinstance(self.preview_token, str):
                raise _bad_request(tables.INPUT_MESSAGES["trust_token"])
            frame["preview_token"] = self.preview_token
        if self.executable is not None:
            frame["executable"] = self.executable
        return _encode(frame)

    def inbound(self):
        return self

    def accept(self, line):
        hello, data = accept_operation(self, line, "workspace_trust", _FRAMES, "workspace trust", order_first=True)
        if hello is not None:
            return hello
        report, error = data.pop("report", None), data.pop("error", None)
        success = data["outcome"] == "success"
        if not outcome_holds(success, error, report is not None):
            raise _bad_frame("Invalid workspace trust success." if success else "Invalid workspace trust error.")
        if success:
            if data["helper_state"] != "stopped":
                raise _bad_frame("Invalid workspace trust success.")
            disposition = report["disposition"]
            expected = ({"inspected"} if self.action == "inspect" else
                        {"previewed"} if self.dry_run else {"changed", "no_change"})
            mutation = "verified_changed" if disposition == "changed" else "verified_unchanged"
            if (disposition not in expected or data["mutation_state"] != mutation
                    or ("preview_token" in report) != self.dry_run
                    or ("preview_note" in report and not self.dry_run)
                    or ("splits_hard_links" in report and disposition not in {"previewed", "changed"})):
                raise _bad_frame("Workspace trust report disagrees with the request.")
            for key in ("prior", "current"):
                report[key] = WorkspaceTrustState(**report[key])
            data["report"] = WorkspaceTrustReport(**report)
        elif report is None:
            data.update(error)
        else:
            raise _bad_frame("Invalid workspace trust error.")
        self.terminal = True
        return Finished(WorkspaceTrustResult(**data))

    def failure(self, error: RunError) -> Finished:
        possible = self.dispatched and self.action != "inspect" and not self.dry_run
        # An argument the SDK could not encode never reached a core: say what it is.
        own = not self.dispatched and error.code == "invalid_request"
        return Finished(WorkspaceTrustResult(
            self.operation_id, self.provider, "error",
            "unknown" if possible else "not_started",
            "unconfirmed" if self.dispatched else "stopped",
            code=error.code, reason="workspace_trust_transport", message=error.message if own else "The core could not complete the workspace trust operation.",
        ))
