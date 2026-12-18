"""Workspace trust result types and protocol codec."""

import re
import unicodedata
from dataclasses import dataclass, field
from pathlib import Path
from uuid import uuid4

from . import _protocol_tables as tables
from ._models import Provider, RunError
from ._wire import (
    Finished, Field, MissingCoreFeature, _FORBIDDEN, _HELLO, _bad_frame,
    _bad_request, _decode_hello, _encode, _is_object, _one_of, _path_text,
    _provider, _validate, parse_frame,
)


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
    staging_attempts: tuple[str, ...] = field(default=(), repr=False)


class WorkspaceTrustError(Exception):
    """A trust operation failed or was cancelled. See result for its state."""

    def __init__(self, result: WorkspaceTrustResult):
        """Keep the structured result without displaying paths or provider data."""
        super().__init__(result.code)
        self.result = result


_TOKEN = re.compile(r"v1:[0-9a-f]{64}")
_BIDI = "\u061c\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2066\u2067\u2068\u2069"


def _display(value):
    return isinstance(value, str) and Path(value).is_absolute() and all(
        unicodedata.category(char) != "Cc" and char not in _BIDI for char in value
    )


def _choice(values):
    return _one_of(*values)


def _optional(check):
    return Field(lambda value: value is None or check(value), required=False, unique=True)


def _short_message(value):
    return isinstance(value, str) and 0 < len(value) <= 256


_STATE = {
    "stored": Field(_choice(tables.TRUST_STORED), unique=True),
    "effective": Field(_choice(tables.TRUST_EFFECTIVE), unique=True),
    "inherited_from": _optional(_display),
}
_REPORT = {
    "workspace": Field(_display, unique=True),
    "profile": Field(_display, unique=True),
    "disposition": Field(_choice(tables.TRUST_DISPOSITIONS), unique=True),
    "prior": Field(_is_object, inner=_STATE, unique=True),
    "current": Field(_is_object, inner=_STATE, unique=True),
    "preview_token": Field(lambda value: isinstance(value, str) and bool(_TOKEN.fullmatch(value)),
                           required=False, unique=True),
    "future_linked_checkouts": _optional(_choice(tables.TRUST_LINKED_EFFECTS)),
    "preview_note": Field(_short_message, required=False, unique=True),
}
_ERROR = {
    "code": Field(_choice(tables.TRUST_CODES), unique=True),
    "reason": Field(_choice(tables.TRUST_REASONS), unique=True),
    "message": Field(_short_message, unique=True),
    "effective_root": Field(_display, required=False, unique=True),
    "staging_attempts": Field(
        lambda value: isinstance(value, list) and 1 <= len(value) <= 3 and all(map(_short_message, value)),
        inner=(None,), required=False, unique=True,
    ),
}
_RESULT = {
    "operation_id": Field(lambda value: isinstance(value, str), unique=True),
    "provider": Field(_choice(tables.PROVIDERS), unique=True),
    "outcome": Field(_choice(tables.TRUST_OUTCOMES), unique=True),
    "mutation_state": Field(_choice(tables.TRUST_MUTATIONS), unique=True),
    "helper_state": Field(_choice(tables.TRUST_HELPERS), unique=True),
    "report": Field(_is_object, inner=_REPORT, required=False, unique=True),
    "error": Field(_is_object, inner=_ERROR, required=False, unique=True),
}
_FINISHED = {
    "workspace_trust": Field(_is_object, inner=_RESULT, unique=True),
    "result": _FORBIDDEN, "providers": _FORBIDDEN, "session": _FORBIDDEN, "auth": _FORBIDDEN,
}


@dataclass(slots=True)
class TrustOperation:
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
        if not _display(folder):
            raise _bad_request("Use an absolute workspace path without control characters.")
        if any(type(flag) is not bool for flag in (self.maintenance_window, self.dry_run, self.consent)):
            raise _bad_request("Workspace trust flags must be booleans.")
        if self.action == "inspect" and self.dry_run:
            raise _bad_request("Workspace trust inspection cannot be a dry run.")
        frame = dict(type="workspace_trust", operation_id=self.operation_id, provider=self.provider,
                     folder=folder, action=self.action, deadline_seconds=seconds,
                     maintenance_window=self.maintenance_window, dry_run=self.dry_run, consent=self.consent)
        if self.preview_token is not None:
            if not isinstance(self.preview_token, str) or not _TOKEN.fullmatch(self.preview_token):
                raise _bad_request("Invalid workspace trust preview token.")
            frame["preview_token"] = self.preview_token
        if self.executable is not None:
            frame["executable"] = self.executable
        return _encode(frame)

    def inbound(self):
        return self

    def accept(self, line):
        frame = parse_frame(line, tables={"hello": _HELLO, "finished": _FINISHED})
        kind = frame["type"]
        if not self.greeted and kind == "hello":
            _validate(frame, kind, _HELLO)
            hello = _decode_hello(frame)
            if "workspace_trust" not in hello.features:
                raise MissingCoreFeature("unsupported_setting", "The core does not support workspace_trust.")
            self.greeted = True
            return hello
        if not self.greeted or self.terminal or kind != "finished":
            raise _bad_frame("Unexpected workspace trust frame.")
        _validate(frame, kind, _FINISHED)
        data = frame["workspace_trust"]
        if (data["operation_id"], data["provider"]) != (self.operation_id, self.provider):
            raise _bad_frame("Workspace trust result identity mismatch.")
        report, error = data.pop("report", None), data.pop("error", None)
        if data["outcome"] == "success":
            if report is None or error is not None or data["helper_state"] != "stopped":
                raise _bad_frame("Invalid workspace trust success.")
            disposition = report["disposition"]
            expected = ({"inspected"} if self.action == "inspect" else
                        {"previewed"} if self.dry_run else {"changed", "no_change"})
            mutation = "verified_changed" if disposition == "changed" else "verified_unchanged"
            if (disposition not in expected or data["mutation_state"] != mutation
                    or ("preview_token" in report) != self.dry_run
                    or ("preview_note" in report and not self.dry_run)):
                raise _bad_frame("Workspace trust report disagrees with the request.")
            for key in ("prior", "current"):
                report[key] = WorkspaceTrustState(**report[key])
            data["report"] = WorkspaceTrustReport(**report)
        elif error is not None and report is None:
            if "staging_attempts" in error:
                error["staging_attempts"] = tuple(error["staging_attempts"])
            data.update(error)
        else:
            raise _bad_frame("Invalid workspace trust error.")
        self.terminal = True
        return Finished(WorkspaceTrustResult(**data))

    def failure(self, error: RunError) -> Finished:
        possible = self.dispatched and self.action != "inspect" and not self.dry_run
        return Finished(WorkspaceTrustResult(
            self.operation_id, self.provider, "error",
            "unknown" if possible else "not_started",
            "unconfirmed" if self.dispatched else "stopped",
            code=error.code, reason="workspace_trust_transport", message="The core could not complete the workspace trust operation.",
        ))
