"""The inbound values that become public results, and the hello."""

from __future__ import annotations

import re
from dataclasses import dataclass
from datetime import datetime, timezone
from decimal import Decimal
from pathlib import Path
from typing import TYPE_CHECKING, Any

from .. import _protocol_tables
from .._models import (McpServer, ProviderInfo, Provider, RateLimitWindow, RunArtifact, RunError,
                       RunResult, RunUsage, ToolInventory,
                       _status_of)
from .._protocol_tables import PROTOCOL_VERSION
from .._session_events import SessionResult
from .errors import MissingCoreFeature, _bad_frame

if TYPE_CHECKING:
    from .._auth import AuthResult
    from .._install import InstallResult
    from .._trust import WorkspaceTrustResult
    from .._update import CliUpdateCheck, CliUpdateResult


_RFC_3339 = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?"
    r"(?:[Zz]|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])"
)


# Inbound frames to public models -------------------------------------------


class OperationFacts:
    """What the transport does for one operation; an operation that differs overrides."""

    __slots__ = ()
    #: Whether the core may be killed at watchdog expiry, where the platform does that.
    kill_core_at_expiry = True
    #: Whether the frames may reach the trace.
    trace_frames = True
    #: Whether it was asked with an API key, which keeps its frames out of the trace.
    keyed = False
    #: Whether an expiry or a broken frame stays the failure, as no result can verify the cleanup.
    unverifiable_cleanup = False
    #: The members the request asks for once the core said hello.
    opt_ins: tuple[str, ...] = ()

    def forget_key(self) -> None:
        """Drop a key held for this operation; only a run can have one."""

    def ended(self, error: RunError, inbound: object) -> Finished:
        """The result of a failure the transport found, given the decoder that read the frames."""
        return self.failure(error)


@dataclass(frozen=True, slots=True)
class Hello:
    """The first frame of every core, already checked."""

    protocol: int
    core_version: str
    features: tuple[str, ...] = ()


def _decode_hello(frame: dict[str, Any]) -> Hello:
    if frame["protocol"] != PROTOCOL_VERSION:
        raise _bad_frame("The core speaks an unsupported protocol version.")
    features = tuple(frame.get("features", ()))
    # The one comparison for every operation: an older core is sent nothing.
    if not set(_protocol_tables.REQUIRED_FEATURES) <= set(features):
        raise MissingCoreFeature(
            "core_error", "The core is older than this SDK. Update the core or remove AGENT_SUBPROCESS_CORE_PATH.")
    return Hello(frame["protocol"], frame["core_version"], features)


def _next_sequence(value: int | Decimal, previous: int) -> int:
    sequence = int(value)
    if sequence != previous + 1:
        raise _bad_frame("The core skipped or repeated an event sequence.")
    return sequence


@dataclass(frozen=True, slots=True)
class Finished:
    """The last frame: a run result or the inventory, per the operation.

    `truncated` is the core's own writer overflow and only a run reports it.
    """

    result: RunResult | tuple[ProviderInfo, ...] | SessionResult | AuthResult | WorkspaceTrustResult | InstallResult | CliUpdateCheck | CliUpdateResult
    truncated: bool = False
    synthesized: bool = False


def _run_error(raw: dict[str, str] | None) -> RunError | None:
    return None if raw is None else RunError(
        raw["code"], raw["message"], raw.get("reason"), raw.get("tool"), raw.get("remedy"),
        _timestamp(raw.get("resets_at")),
    )


def _timestamp(raw: str | None) -> datetime | None:
    """Parse an RFC 3339 time into aware UTC."""
    if raw is None:
        return None
    moment = None
    if _RFC_3339.fullmatch(raw):
        try:
            moment = datetime.fromisoformat(raw.upper()).astimezone(timezone.utc)
        except (ValueError, OverflowError):  # a date out of range in UTC
            moment = None
    if moment is None:
        raise _bad_frame("The core sent an invalid reset time.")
    return moment


def _run_usage(raw: dict[str, Any]) -> RunUsage:
    return RunUsage(**{name: int(value) for name, value in raw.items() if value is not None})


def _tool_inventory(raw: dict[str, Any]) -> ToolInventory:
    def names(value):
        if value is not None and len(set(value)) != len(value):
            raise _bad_frame("The core sent duplicate tool names.")
        return None if value is None else tuple(value)

    servers = tuple(McpServer(item["name"], item["status"], item["source"], names(item["tools"]))
                    for item in raw["mcp_servers"])
    if len({server.name for server in servers}) != len(servers):
        raise _bad_frame("The core sent duplicate MCP servers.")
    return ToolInventory(names(raw["native_tools"]), servers)


def _run_result(raw: dict[str, Any], run_id: str, provider: Provider, readings=()) -> RunResult:
    if raw["run_id"] != run_id or raw["provider"] != provider:
        raise _bad_frame("The core answered for a different run.")
    # The schema ties the text to success and the error to every other
    # status, and the status follows the error code.
    error = raw["error"]
    expected = (
        "succeeded" if error is None else _status_of(error["code"])
    )
    # Nor does a success carry the sentence of a failed compaction.
    if raw["status"] != expected or (error is None) != (raw["text"] is not None) or (
        error is None and "compact_message" in raw
    ):
        raise _bad_frame("The core sent a result that contradicts its status.")
    cleanup = raw.get("image_cleanup_error")
    if (cleanup is not None and error is None) or (
        error is not None and error["code"] == "image_cleanup_failed" and cleanup is None
    ):
        raise _bad_frame("The core sent an inconsistent image cleanup outcome.")
    usage = raw.get("usage")
    summary = _run_usage(raw["usage_summary"]) if "usage_summary" in raw else None
    if summary == RunUsage():
        raise _bad_frame("The core sent a terminal usage summary without a count.")
    output = raw.get("structured_output")
    artifacts = tuple(
        RunArtifact(Path(item["path"]), item["media_type"], int(item["byte_count"]))
        for item in raw.get("artifacts", ())
    )
    if any(not item.path.is_absolute() or "\0" in str(item.path) for item in artifacts) or (
        len({item.path for item in artifacts}) != len(artifacts)
    ):
        raise _bad_frame("The core sent invalid artifact paths.")
    return RunResult(
        run_id=run_id,
        provider=provider,
        status=raw["status"],
        text=raw["text"],
        error=_run_error(error),
        native_session_id=raw.get("native_session_id"),
        actual_model=raw.get("actual_model"),
        resolved_model=raw.get("resolved_model"),
        auth_source=raw.get("auth_source"),
        usage=None if usage is None else {key: int(n) for key, n in usage.items()},
        structured_output=None if output is None else output.value(),
        artifacts=artifacts,
        usage_summary=summary,
        limits_hit=tuple(raw.get("limits_hit", ())),
        partial_text=raw.get("partial_text"),
        tool_inventory=_tool_inventory(raw["tool_inventory"]) if "tool_inventory" in raw else None,
        usage_readings=readings,
        image_cleanup_error=None if cleanup is None else RunError(
            "image_cleanup_failed", _protocol_tables.IMAGE_CLEANUP_MESSAGE, reason=cleanup["reason"],
        ),
    )


def _rate_limit(raw: dict[str, Any]) -> RateLimitWindow:
    return RateLimitWindow(
        kind=raw["kind"],
        used_percent=float(raw["used_percent"]),
        resets_at=_timestamp(raw["resets_at"]),
        window_minutes=int(raw["window_minutes"]),
    )
