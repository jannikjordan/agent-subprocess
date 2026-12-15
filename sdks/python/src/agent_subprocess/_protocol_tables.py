"""Generated from the protocol schemas and runner settings. Do not edit.

Regenerate with `python scripts/gen_protocol_tables.py write`.
"""

PROVIDERS = frozenset({"claude", "codex"})
ERROR_CODES = frozenset({"auth_check_failed", "auth_required", "cancelled", "cli_missing",
    "core_error", "invalid_request", "permission_denied", "protocol_error", "provider_error",
    "quota_exceeded", "session_busy", "session_not_found", "subscription_required", "timeout",
    "unsupported_setting"})
RUN_ONLY_ERROR_CODES = frozenset({"output_invalid"})
SESSION_ERROR_CODES = frozenset({"command_limit", "session_closing", "turn_active",
    "unsupported_operation"})
SDK_ERROR_CODES = frozenset({"consumer_stalled"})
ERROR_REASONS = frozenset({"decision_not_offered", "effort_mismatch", "event_backlog_full",
    "field_not_allowed", "request_not_pending", "session_retention_mismatch",
    "unrestricted_ack_required", "workspace_untrusted", "wrong_kind"})
APPROVAL_MODES = frozenset({"accept_edits", "ask", "auto_review", "full_access", "plan"})
PLAN_EXIT_MODES = frozenset({"accept_edits", "ask"})
SESSION_STATUSES = frozenset({"cancelled", "closed", "failed", "timed_out"})
TITLE_SOURCES = frozenset({"provider", "set", "unknown"})
SESSION_EVENT_KINDS = frozenset({"answer_delta", "answer_snapshot", "approval_request",
    "approval_resolved", "approval_review_completed", "approval_review_started", "command_result",
    "notice", "plan", "session", "title", "tool_call", "turn_finished", "turn_started", "usage"})
SESSION_STATES = frozenset({"attested", "awaiting_attestation"})
TOOL_CATEGORIES = frozenset({"command", "delete", "edit", "mcp", "move", "other", "read", "search",
    "switch_mode", "task", "think", "web", "write"})
TOOL_STATUSES = frozenset({"completed", "declined", "failed", "started", "updated"})
APPROVAL_KINDS = frozenset({"command", "file_change", "permissions", "plan_exit", "question",
    "tool"})
APPROVAL_REVIEW_STATUSES = frozenset({"aborted", "approved", "denied", "timed_out"})
DECISIONS = frozenset({"accept", "accept_for_session", "allow", "allow_for_session", "answer",
    "cancel", "decline", "deny", "grant"})
RESOLUTION_REASONS = frozenset({"answered", "attestation_failed", "draining", "provider_withdrawn",
    "timed_out", "turn_ended"})
NETWORK_APPROVAL_PROTOCOLS = frozenset({"http", "https", "socks5Tcp", "socks5Udp"})
FILE_CHANGE_KINDS = frozenset({"add", "delete", "move", "update"})
PLAN_STATUSES = frozenset({"completed", "in_progress", "pending"})
NOTICE_REASONS = frozenset({"claim_check_unavailable", "events_discarded", "guardian_warning",
    "unsupported_request", "updates_dropped"})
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
APPROVAL_REQUIRED_ACTION = {
    "command": frozenset({}),
    "file_change": frozenset({"changes", "grant_root"}),
    "permissions": frozenset({"permissions"}),
    "plan_exit": frozenset({"next_modes", "plan"}),
    "question": frozenset({"questions"}),
    "tool": frozenset({"input", "paths", "tool"}),
}
INCOMPLETE_APPROVAL_DECISIONS = frozenset({"cancel", "decline", "deny"})
REQUIRED_TURN_KINDS = frozenset({"answer_delta", "answer_snapshot", "approval_request",
    "approval_resolved", "approval_review_completed", "approval_review_started", "tool_call",
    "turn_finished", "turn_started"})
NULL_TURN_KINDS = frozenset({"command_result", "session"})
TOOL_DATA_BYTES = 1048576
TOOL_DATA_FIELDS = {
    "approval_request": frozenset({"action.changes.*.diff", "action.command", "action.command_actions", "action.input", "action.network.host", "action.network.protocol", "action.permissions", "action.plan", "action.questions.*.header", "action.questions.*.options.*.description", "action.questions.*.options.*.label", "action.questions.*.question", "action.reason", "action.rule.text"}),
    "tool_call": frozenset({"command", "diff", "input", "output"}),
}
ERROR_REASONS_BY_CODE = {
    "cancelled": frozenset({"event_backlog_full"}),
    "invalid_request": frozenset({"decision_not_offered", "field_not_allowed", "request_not_pending", "wrong_kind"}),
    "permission_denied": frozenset({"unrestricted_ack_required"}),
    "unsupported_setting": frozenset({"effort_mismatch", "session_retention_mismatch", "workspace_untrusted"}),
}
INVENTORY_PROVIDERS = ("codex", "claude",)
SESSION_QUEUE_FRAMES = 256
CONTROL_RESERVE_BYTES = 34603008
# (kind, tool_call status or None): the frames a queue may drop.
DROPPABLE = frozenset({("answer_delta", None), ("tool_call", "updated"), ("approval_review_started", None)})
