"""The inbound frames of one operation, checked in order."""

from __future__ import annotations

from collections.abc import Callable
from decimal import Decimal
from typing import Any

from .. import _protocol_tables
from .._models import AppToolEvent, Provider, RateLimitWindow, ReportSpec, RunEvent, TaskReport
from .._protocol_tables import MAX_REPORT_STRING_BYTES
from .errors import _bad_frame
from .frame_reader import _TABLES, _validate, parse_frame
from .providers import _inventory
from .results import (Finished, Hello, _decode_hello, _next_sequence, _rate_limit, _run_result,
                      _run_usage, _tool_inventory)
from .session import SessionFrames


# The exact values each declared report field type accepts (S1a numbers:
# integral values decode to int, fractions to Decimal; bool is distinct).
_REPORT_CHECKS: dict[str, Callable[[object], bool]] = {
    "string": lambda value: type(value) is str
    and len(value.encode("utf-8", "surrogatepass")) <= MAX_REPORT_STRING_BYTES,
    "number": lambda value: type(value) in (int, Decimal),
    "integer": lambda value: type(value) is int,
    "boolean": lambda value: type(value) is bool,
}


def _reject(_value: object) -> bool:
    """A declared kind the SDK cannot check accepts nothing."""
    return False


class InboundFrames:
    """Checks the frames of one operation, in order, and converts them.

    Pass the run's ID and provider for a run, nothing for an inventory, and
    the opt-in request fields the request carries. `accept` takes each line
    from `LineReader` and returns `Hello`, then a `RunEvent` per event (still
    numbered by the wire), then `Finished`. After `Finished` it rejects every
    frame; the caller ignores them.

    The frames are checked for their shape, their run and their order. That
    their values fit the request is the core's guarantee.
    """

    def __init__(
        self,
        run_id: str | None = None,
        provider: Provider | None = None,
        opt_ins: frozenset[str] = frozenset(),
        reports: ReportSpec | None = None,
    ):
        self._run = None if run_id is None or provider is None else (run_id, provider)
        # The request's frozen types, so every report is checked against them.
        self._reports = {} if reports is None else {
            kind.name: dict(kind.fields) for kind in reports.reports
        }
        self._operation = "inventory" if self._run is None else "run"
        self._greeted = False
        self._finished = False
        self._last_sequence = 0
        self._controls = None
        self._tables = _TABLES[self._operation]
        if "workspace_trusted" in opt_ins and not {"images", "max_used_percent"} & opt_ins:
            self._controls = SessionFrames(*self._run, configured_run=True)
            self._controls._greeted = True
            # Read each control frame with the table that checks it.
            self._tables = {**self._tables, **{kind: self._controls._tables[kind]
                                               for kind in ("session_event", "commands_done")}}

    # The transport names what it negotiated; no check here depends on it.
    def select_operation_facts(self) -> None:
        pass

    def select_tool_inventory(self) -> None:
        pass

    def select_run_usage(self) -> None:
        pass

    def select_credit(self, enabled: bool) -> None:
        """Use the shared command ledger for configured run controls."""
        assert self._controls is not None
        self._controls.select_credit(enabled)

    def command_sent(self, command_id: str, closing: bool) -> None:
        """Record configured reply transmission before it reaches stdin."""
        assert self._controls is not None
        self._controls.command_sent(command_id, closing)

    def accept(self, line: bytes | bytearray) -> Hello | RunEvent | Finished | dict[str, Any]:
        frame = parse_frame(line, tables=self._tables)
        kind = frame["type"]
        if kind in ("session_event", "commands_done"):
            if not self._greeted or self._finished or self._controls is None:
                raise _bad_frame("The core sent an unsolicited run control frame.")
            self._controls._sequence = self._last_sequence
            control = self._controls.accept_frame(frame, len(line))
            if kind == "commands_done":
                return control
            if control["kind"] not in ("approval_request", "approval_resolved", "command_result", "notice"):
                raise _bad_frame("The core sent an unsupported run control frame.")
            self._last_sequence = self._controls._sequence
            return control
        expected = ("event", "finished") if self._greeted else ("hello",)
        if self._finished or kind not in expected:
            raise _bad_frame("The core sent an unexpected or out-of-order frame.")
        _validate(frame, kind, _TABLES[self._operation][kind])
        handler = {"hello": self._hello, "event": self._event, "finished": self._finish}
        return handler[kind](frame)

    def _hello(self, frame: dict[str, Any]) -> Hello:
        hello = _decode_hello(frame)
        self._greeted = True
        return hello

    def _event(self, frame: dict[str, Any]) -> RunEvent:
        if self._run is None:
            raise _bad_frame("The core sent an event for an inventory.")
        run_id, provider = self._run
        if frame["run_id"] != run_id or frame["provider"] != provider:
            raise _bad_frame("The core sent an event for a different run.")
        sequence = _next_sequence(frame["sequence"], self._last_sequence)
        text, activity = frame.get("text"), frame.get("activity")
        if frame["kind"] in ("answer_delta", "answer_snapshot") and text is None:
            raise _bad_frame("The core sent an answer event without text.")
        # Only the SDK may name truncation, so the core must not.
        if activity in (_protocol_tables.SDK_ACTIVITY, "") or (
            frame["kind"] == "activity" and activity is None
        ):
            raise _bad_frame("The core sent an invalid activity event.")
        report = None
        if frame["kind"] == "report" or "report" in frame:
            report = self._report(frame, text, activity)
        usage = None
        if frame["kind"] == "usage":
            if "usage_summary" not in frame or frame.keys() & {"text", "activity", "report"}:
                raise _bad_frame("The core sent an invalid usage event.")
            usage = _run_usage(frame["usage_summary"])
        elif "usage_summary" in frame:
            raise _bad_frame("The core sent usage on a different event kind.")
        for name in ("tool_inventory", "app_tool"):
            if (frame["kind"] == name) != (name in frame) or (
                name in frame and frame.keys() & {"text", "activity", "report", "usage_summary"}
            ):
                raise _bad_frame("The core sent inconsistent app tool or inventory event fields.")
        inventory = _tool_inventory(frame["tool_inventory"]) if "tool_inventory" in frame else None
        call = None
        if "app_tool" in frame:
            item = frame["app_tool"]
            if (item["phase"] == "result") != ("is_error" in item):
                raise _bad_frame("The core sent an invalid app tool phase.")
            call = AppToolEvent(**item)
        self._last_sequence = sequence
        return RunEvent(run_id, provider, sequence, frame["kind"], text, activity, report=report,
                        usage_summary=usage, tool_inventory=inventory, app_tool=call)

    def _report(self, frame: dict[str, Any], text: str | None, activity: str | None) -> TaskReport:
        """Accept only a report of a declared type, alone on a report event."""
        payload = frame["report"].value() if "report" in frame else None
        if frame["kind"] != "report" or text is not None or activity is not None or not (
            isinstance(payload, dict) and payload.keys() == {"name", "fields"}
            and isinstance(payload["fields"], dict)
        ):
            raise _bad_frame("The core sent an invalid report event.")
        declared = self._reports.get(payload["name"]) if isinstance(payload["name"], str) else None
        fields = payload["fields"]
        if declared is None or fields.keys() != declared.keys() or not all(
            _REPORT_CHECKS.get(declared[name], _reject)(value) for name, value in fields.items()
        ):
            raise _bad_frame("The core sent a report the request did not declare.")
        return TaskReport(payload["name"], fields)

    def _finish(self, frame: dict[str, Any]) -> Finished:
        if self._run is not None:
            result = frame["result"]
            if self._controls is not None and self._controls.credited:
                barrier = self._controls.barrier
                status = "closed" if result["status"] == "succeeded" else result["status"]
                code = result["error"]["code"] if result["error"] else None
                if barrier is None or barrier["status"] != status or barrier["error_code"] != code:
                    raise _bad_frame("The terminal outcome does not match the command barrier.")
            readings = tuple(map(_rate_limit, result.get("usage_readings", ())))
            finished = Finished(_run_result(result, *self._run, readings), frame.get("truncated") is True)
        else:
            finished = Finished(_inventory(frame["providers"]))
        self._finished = True
        return finished
