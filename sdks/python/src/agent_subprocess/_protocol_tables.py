"""Generated from the protocol schemas and runner settings. Do not edit.

Regenerate with `python scripts/gen_protocol_tables.py write`.
"""

PROVIDERS = frozenset({"claude", "codex"})
ERROR_CODES = frozenset({"auth_check_failed", "auth_required", "cancelled", "cli_missing",
    "core_error", "invalid_request", "permission_denied", "protocol_error", "provider_error",
    "quota_exceeded", "session_not_found", "subscription_required", "timeout",
    "unsupported_setting"})
SESSION_ERROR_CODES = frozenset({"session_busy", "session_closing", "turn_active",
    "unsupported_operation"})
SDK_ERROR_CODES = frozenset({"consumer_stalled"})
ERROR_REASONS = frozenset({"decision_not_offered", "event_backlog_full", "field_not_allowed",
    "request_not_pending", "workspace_untrusted", "wrong_kind"})
APPROVAL_MODES = frozenset({"accept_edits", "ask", "plan"})
PLAN_EXIT_MODES = frozenset({"accept_edits", "ask"})
SESSION_STATUSES = frozenset({"cancelled", "closed", "failed", "timed_out"})
TITLE_SOURCES = frozenset({"provider", "set", "unknown"})
SESSION_EVENT_KINDS = frozenset({"answer_delta", "answer_snapshot", "approval_request",
    "approval_resolved", "command_result", "notice", "plan", "session", "title", "tool_call",
    "turn_finished", "turn_started", "usage"})
SESSION_STATES = frozenset({"attested", "awaiting_attestation"})
TOOL_CATEGORIES = frozenset({"command", "delete", "edit", "mcp", "move", "other", "read", "search",
    "switch_mode", "task", "think", "web", "write"})
TOOL_STATUSES = frozenset({"completed", "declined", "failed", "started", "updated"})
APPROVAL_KINDS = frozenset({"command", "file_change", "permissions", "plan_exit", "question",
    "tool"})
DECISIONS = frozenset({"accept", "accept_for_session", "allow", "allow_for_session", "answer",
    "cancel", "decline", "deny", "grant"})
RESOLUTION_REASONS = frozenset({"answered", "attestation_failed", "draining", "provider_withdrawn",
    "timed_out", "turn_ended"})
FILE_CHANGE_KINDS = frozenset({"add", "delete", "move", "update"})
PLAN_STATUSES = frozenset({"completed", "in_progress", "pending"})
NOTICE_REASONS = frozenset({"claim_check_unavailable", "events_discarded", "unsupported_request",
    "updates_dropped"})
SDK_NOTICE_REASONS = frozenset({"stream_truncated"})
COMMAND_OUTCOMES = frozenset({"accepted", "rejected"})
TURN_OUTCOMES = frozenset({"completed", "failed", "interrupted", "plan_accepted"})
APPROVAL_DECISIONS = {
    "command": frozenset({"accept", "accept_for_session", "cancel", "decline"}),
    "file_change": frozenset({"accept", "accept_for_session", "cancel", "decline"}),
    "permissions": frozenset({"deny", "grant"}),
    "plan_exit": frozenset({"accept", "deny"}),
    "question": frozenset({"answer", "deny"}),
    "tool": frozenset({"allow", "allow_for_session", "cancel", "deny"}),
}
INCOMPLETE_APPROVAL_DECISIONS = frozenset({"cancel", "decline", "deny"})
REQUIRED_TURN_KINDS = frozenset({"answer_delta", "answer_snapshot", "approval_request",
    "approval_resolved", "tool_call", "turn_finished", "turn_started"})
NULL_TURN_KINDS = frozenset({"command_result", "session"})
INVENTORY_PROVIDERS = ("codex", "claude",)
SESSION_QUEUE_FRAMES = 256
CONTROL_RESERVE_BYTES = 34603008
# (kind, tool_call status or None): the frames a queue may drop.
DROPPABLE = frozenset({("answer_delta", None), ("tool_call", "updated")})
