"""The inbound frames of one operation, checked in order."""

from __future__ import annotations

from collections.abc import Callable
from decimal import Decimal
from typing import Any

from .. import _protocol_tables
from .._models import AppToolEvent, Provider, RateLimitWindow, ReportSpec, RunEvent, TaskReport
from .._protocol_tables import MAX_REPORT_STRING_BYTES, USAGE_WINDOW_MINUTES
from .errors import _bad_frame
from .frame_reader import _TABLES, _validate, parse_frame
from .providers import _inventory
from .results import (Finished, Hello, _decode_hello, _next_sequence, _rate_limit, _run_result,
                      _run_usage, _tool_inventory)
from .run_request import APP_TOOLS_MULTI_SERVER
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
    the opt-in request fields the request carries (a name that is no such
    field stands for a feature of that name, for tests). `accept` takes each
    line from `LineReader` and returns `Hello`, then a `RunEvent` per event
    (still numbered by the wire), then `Finished`. After `Finished` it
    rejects every frame; the caller ignores them.

    `hello` must list the feature of every opt-in field, so a request never
    reaches a core that would skip one, and the core may send an opt-in value
    only for a request that carried its field.
    """

    def __init__(
        self,
        run_id: str | None = None,
        provider: Provider | None = None,
        opt_ins: frozenset[str] = frozenset(),
        reports: ReportSpec | None = None,
        *,
        thresholds=None,
        on_unavailable="refuse",
    ):
        self._run = None if run_id is None or provider is None else (run_id, provider)
        self._opt_ins = opt_ins
        self._thresholds = thresholds or {}
        self._on_unavailable = on_unavailable
        self._operation_facts = False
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

    def select_operation_facts(self) -> None:
        """Require the extension on every entry after the request opts in."""
        self._operation_facts = True

    def select_tool_inventory(self) -> None:
        """Permit typed inventory updates after feature negotiation."""
        self._opt_ins |= {"tool_inventory"}

    def select_run_usage(self) -> None:
        """Register the optional extension before sending the run request."""
        self._opt_ins |= {"run_usage"}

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
            if not self._greeted or self._finished or "workspace_trusted" not in self._opt_ins:
                raise _bad_frame("The core sent an unsolicited run control frame.")
            assert self._controls is not None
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

    def _solicited(self, field: str | None) -> None:
        """Reject an opt-in value whose request field the request did not carry."""
        if field is not None and field not in self._opt_ins:
            raise _bad_frame("The core sent a value the request did not opt into.")

    def _solicited_error(self, error: dict[str, str] | None) -> None:
        if error is not None:
            busy = error["code"] == "session_busy" and self._controls is not None  # which claims the CLI's ID
            self._solicited(None if busy else _protocol_tables.OPT_IN_ERROR_CODES.get(error["code"]))
            # Tool details of a quota failure exist only for the image limit.
            if error["code"] == "quota_exceeded" and error.keys() & {"reason", "tool", "remedy", "resets_at"}:
                self._solicited("artifact_dir")
            if "resets_at" in error and (
                "artifact_dir" not in self._opt_ins or error["code"] != "quota_exceeded"
                or error.get("tool") != "image_generation"
            ):
                raise _bad_frame("The core sent an unsolicited reset time.")
            details = error.keys() & {"reason", "tool", "remedy"}
            if error["code"] == "limit_unsupported":
                if not {"max_turns", "max_used_percent"} & self._opt_ins:
                    raise _bad_frame("The core sent an unsolicited limit refusal.")
                if details != {"remedy"}:
                    raise _bad_frame("The core sent an invalid turn-limit remedy.")
                return
            if details == {"reason"}:
                code = _protocol_tables.APP_TOOLS_ERROR_REASONS.get(error["reason"])
                if code is not None:
                    self._solicited("app_tools")
                    if self._run is None or self._run[1] != "claude" or error["code"] != code:
                        raise _bad_frame("The core sent an invalid app_tools error reason.")
                    return
                self._solicited("workspace_trusted")
                if (self._run is None or self._run[1] != "codex"
                        or error["code"] != "unsupported_setting"
                        or error["reason"] != "workspace_untrusted"):
                    raise _bad_frame("The core sent an invalid configured-run error reason.")
            elif details:
                if "artifact_dir" not in self._opt_ins:
                    self._solicited("native_tools")
                if len(details) != 3 or error["code"] not in _protocol_tables.NATIVE_TOOL_ERROR_CODES:
                    raise _bad_frame("The core sent inconsistent native tool error details.")

    def _event(self, frame: dict[str, Any]) -> RunEvent:
        if self._run is None:
            raise _bad_frame("The core sent an event for an inventory.")
        run_id, provider = self._run
        if frame["run_id"] != run_id or frame["provider"] != provider:
            raise _bad_frame("The core sent an event for a different run.")
        self._solicited(_protocol_tables.OPT_IN_EVENT_KINDS.get(frame["kind"]))
        if frame["kind"] == "answer_delta" and "workspace_trusted" in self._opt_ins and "answer_deltas" not in self._opt_ins:
            raise _bad_frame("The core sent configured deltas the request did not opt into.")
        for name in frame.keys() & _protocol_tables.OPT_IN_EVENT_MEMBERS.keys():
            self._solicited(_protocol_tables.OPT_IN_EVENT_MEMBERS[name])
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
            if "server" in item:
                self._solicited(APP_TOOLS_MULTI_SERVER)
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

    def _usage_readings(self, result: dict) -> tuple[RateLimitWindow, ...]:
        readings = tuple(_rate_limit(item) for item in result.get("usage_readings", ()))
        kinds = tuple(item.kind for item in readings)
        durations = USAGE_WINDOW_MINUTES
        if kinds != tuple(kind for kind in durations if kind in kinds) or any(
            item.kind not in self._thresholds or item.window_minutes != durations[item.kind]
            or item.resets_at is None for item in readings
        ):
            raise _bad_frame("The core sent invalid subscription usage readings.")
        code = (result["error"] or {}).get("code")
        over = any(item.used_percent > self._thresholds[item.kind] for item in readings)
        missing = len(readings) != len(self._thresholds)
        if over != (code == "usage_headroom") or (
            code == "usage_unavailable" and not missing
        ) or (code is None and missing and self._on_unavailable == "refuse") or (
            readings and code in ("usage_probe_failed", "limit_unsupported", "unsupported_input")
        ):
            raise _bad_frame("The core sent a result that contradicts the usage guard.")
        return readings

    def _finish(self, frame: dict[str, Any]) -> Finished:
        if self._run is not None:
            result = frame["result"]
            if self._controls is not None and self._controls.credited:
                barrier = self._controls.barrier
                status = "closed" if result["status"] == "succeeded" else result["status"]
                code = result["error"]["code"] if result["error"] else None
                if barrier is None or barrier["status"] != status or barrier["error_code"] != code:
                    raise _bad_frame("The terminal outcome does not match the command barrier.")
            for name in result.keys() & _protocol_tables.OPT_IN_RESULT_FIELDS.keys():
                self._solicited(_protocol_tables.OPT_IN_RESULT_FIELDS[name])
            self._solicited_error(result["error"])
            expects_output = "output_schema" in self._opt_ins and result["status"] == "succeeded"
            if expects_output != ("structured_output" in result):
                raise _bad_frame("The core sent a result with an invalid structured output presence.")
            expects_artifacts = "artifact_dir" in self._opt_ins and result["status"] == "succeeded"
            if expects_artifacts != ("artifacts" in result):
                raise _bad_frame("The core sent a result with an invalid artifact presence.")
            finished = Finished(
                _run_result(result, *self._run, self._usage_readings(result)), frame.get("truncated") is True, self._opt_ins
            )
        else:
            providers = frame["providers"]
            if any(("operation_facts_v1" in entry) != self._operation_facts for entry in providers):
                raise _bad_frame("The core sent an invalid operation facts presence.")
            for entry in providers:
                reported = entry.keys() & {"models", "model_catalog_error"}
                if len(reported) != int("model_catalog" in self._opt_ins):
                    raise _bad_frame("The core sent inconsistent model catalog facts.")
            finished = Finished(_inventory(providers))
        self._finished = True
        return finished
