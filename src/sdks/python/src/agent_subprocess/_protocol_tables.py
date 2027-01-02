"""Generated from the protocol schemas and runner settings. Do not edit.

Regenerate with `python scripts/checks/gen_protocol_tables.py write`.
"""

AUTH_ACTIONS = frozenset({"sign_in", "sign_out", "status"})
CHECK_RAISE_AS = frozenset({"result", "session", "setting"})
AUTH_METHODS = frozenset({"browser", "code", "device", "gui", "terminal"})
AUTH_FEATURES = frozenset({"auth_status", "browser_sign_in", "code_sign_in", "device_sign_in",
    "sign_out", "terminal_sign_in"})
INVENTORY_OPERATIONS = frozenset({"auth", "interactive", "run"})
TRUST_STORED = frozenset({"absent", "denied", "trusted"})
TRUST_EFFECTIVE = frozenset({"denied", "trusted", "undecided"})
TRUST_DISPOSITIONS = frozenset({"changed", "inspected", "no_change", "previewed"})
TRUST_LINKED_EFFECTS = frozenset({"does_not_inherit", "may_inherit"})
TRUST_CODES = frozenset({"cancelled", "cli_missing", "core_error", "invalid_request",
    "local_only_refused", "local_only_required", "policy_invalid", "protocol_error",
    "provider_error", "timeout", "unsupported_setting"})
TRUST_REASONS = frozenset({"workspace_trust_cancelled", "workspace_trust_config",
    "workspace_trust_consent", "workspace_trust_denied", "workspace_trust_drift",
    "workspace_trust_executable", "workspace_trust_invalid", "workspace_trust_lock_busy",
    "workspace_trust_managed", "workspace_trust_path", "workspace_trust_preview",
    "workspace_trust_profile_busy", "workspace_trust_scope", "workspace_trust_teardown",
    "workspace_trust_timeout", "workspace_trust_unqualified", "workspace_trust_verification_failed",
    "workspace_trust_window"})
TRUST_OUTCOMES = frozenset({"error", "success"})
TRUST_MUTATIONS = frozenset({"not_started", "unknown", "verified_changed", "verified_unchanged"})
TRUST_HELPERS = frozenset({"stopped", "unconfirmed"})
NATIVE_TOOL_NAMES = frozenset({"codex_browser_use", "codex_computer_use", "codex_memories",
    "codex_view_image", "image_generation", "sub_agents", "web_fetch", "web_search"})
PROVIDERS = frozenset({"claude", "codex"})
AUTH_SOURCES = frozenset({"api_key", "subscription"})
ERROR_CODES = frozenset({"agent_limit", "auth_check_failed", "auth_mismatch", "auth_required",
    "cancelled", "cli_missing", "core_error", "credentials_refused", "credit_exhausted",
    "invalid_request", "local_only_refused", "local_only_required", "permission_denied",
    "policy_invalid", "protocol_error", "provider_error", "quota_exceeded", "session_busy",
    "session_not_found", "subscription_required", "timeout", "unsupported_setting"})
RUN_ONLY_ERROR_CODES = frozenset({"image_cleanup_failed", "image_generation_failed",
    "image_validation_failed", "limit_turns", "limit_unsupported", "model_catalog_unavailable",
    "model_effort_unsupported", "model_family_unverifiable", "model_selection_mismatch",
    "output_invalid", "unknown_model_family", "unsupported_input", "usage_headroom",
    "usage_probe_failed", "usage_unavailable"})
CONFIGURED_RUN_ONLY_ERROR_CODES = frozenset({"limit_unsupported", "model_catalog_unavailable",
    "model_effort_unsupported", "model_family_unverifiable", "model_selection_mismatch",
    "unknown_model_family"})
SESSION_ERROR_CODES = frozenset({"command_limit", "session_closing", "turn_active",
    "unsupported_operation"})
SDK_ERROR_CODES = frozenset({"consumer_stalled"})
ERROR_REASONS = frozenset({"answer_unassigned", "app_mcp_timeout", "app_server_lost",
    "app_server_startup", "configured", "decision_not_offered", "effort_mismatch",
    "event_backlog_full", "field_not_allowed", "invalid", "managed_mcp_conflict",
    "mcp_server_filtered", "mcp_sideload_disabled", "model_catalog_unavailable",
    "model_effort_unsupported", "model_family_unverifiable", "model_selection_mismatch",
    "request_not_pending", "session_retention_mismatch", "unknown_model_family",
    "unrestricted_ack_required", "workspace_untrusted", "wrong_kind"})
APPROVAL_MODES = frozenset({"accept_edits", "ask", "auto_review", "full_access", "plan"})
PLAN_EXIT_MODES = frozenset({"accept_edits", "ask"})
SESSION_STATUSES = frozenset({"cancelled", "closed", "failed", "timed_out"})
TITLE_SOURCES = frozenset({"provider", "set", "unknown"})
SESSION_EVENT_KINDS = frozenset({"agent_update", "agents_finished", "answer_delta",
    "answer_snapshot", "approval_request", "approval_resolved", "approval_review_completed",
    "approval_review_started", "command_result", "compaction", "context", "notice", "plan",
    "session", "title", "tool_call", "turn_finished", "turn_started", "usage"})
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
NOTICE_REASONS = frozenset({"agent_limit", "claim_check_unavailable", "events_discarded",
    "guardian_warning", "unsupported_request", "updates_dropped"})
SDK_NOTICE_REASONS = frozenset({"stream_truncated"})
COMMAND_OUTCOMES = frozenset({"accepted", "rejected"})
TURN_OUTCOMES = frozenset({"completed", "failed", "interrupted", "plan_accepted"})
AGENT_STATES = frozenset({"completed", "failed", "running", "stopped"})
COMPACTION_STATUSES = frozenset({"completed", "failed", "interrupted", "started"})
COMPACTION_TRIGGERS = frozenset({"automatic", "requested"})
PROTECTED_KINDS = frozenset({"agent_update", "agents_finished", "command_result", "compaction",
    "session", "turn_finished"})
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
REQUIRED_TURN_KINDS = frozenset({"agent_update", "agents_finished", "answer_delta",
    "answer_snapshot", "approval_request", "approval_resolved", "approval_review_completed",
    "approval_review_started", "compaction", "tool_call", "turn_finished", "turn_started"})
NULL_TURN_KINDS = frozenset({"command_result", "context", "session"})
CHECK_DIAGNOSTICS = {
    "unfit": frozenset({"code", "message"}),
    "unproven": frozenset({"code", "message"}),
}
TOOL_DATA_BYTES = 1048576
TOOL_DATA_FIELDS = {
    "approval_request": frozenset({"action.changes.*.diff", "action.command", "action.command_actions", "action.input", "action.network.host", "action.network.protocol", "action.permissions", "action.plan", "action.questions.*.header", "action.questions.*.options.*.description", "action.questions.*.options.*.label", "action.questions.*.question", "action.reason", "action.rule.text"}),
    "tool_call": frozenset({"command", "diff", "input", "output"}),
}
ERROR_REASONS_BY_CODE = {
    "cancelled": frozenset({"event_backlog_full"}),
    "invalid_request": frozenset({"decision_not_offered", "field_not_allowed", "invalid", "request_not_pending", "wrong_kind"}),
    "permission_denied": frozenset({"unrestricted_ack_required"}),
    "provider_error": frozenset({"answer_unassigned", "app_mcp_timeout", "app_server_lost", "app_server_startup"}),
    "unsupported_setting": frozenset({"configured", "effort_mismatch", "managed_mcp_conflict", "mcp_server_filtered", "mcp_sideload_disabled", "model_catalog_unavailable", "model_effort_unsupported", "model_family_unverifiable", "model_selection_mismatch", "session_retention_mismatch", "unknown_model_family", "workspace_untrusted"}),
}
INVENTORY_PROVIDERS = ("codex", "claude",)
SESSION_QUEUE_FRAMES = 256
CONTROL_RESERVE_BYTES = 34603008
EVENT_WINDOW_FRAMES = 512
EVENT_WINDOW_BYTES = 34603008
RECEIPT_BYTES = 2048
RECEIPT_FRAMES = 16385
TITLE_PERMITS = 256
BUFFERED_EVENTS = 128
BUFFERED_USAGE_EVENTS = 128
WATCHDOG_SECONDS = 30
SESSION_HANDSHAKE_SECONDS = 120
CHECK_RUN_SETTINGS = ("provider", "cwd", "prompt", "model", "effort", "permissions", "deadline_seconds", "session", "resume_session_id", "output_schema", "reports", "answer_deltas", "approval_policy", "approval_timeout_seconds", "workspace_trusted", "native_tools", "artifact_dir", "tags", "max_turns", "app_tools", "system_prompt", "max_used_percent", "on_unavailable", "model_literal", "auth",)
CHECK_CHAT_SETTINGS = ("provider", "cwd", "model", "effort", "permissions", "session", "resume_session_id", "workspace_trusted", "approval_mode", "acknowledge_unrestricted", "title", "startup_timeout_seconds", "turn_deadline_seconds", "approval_timeout_seconds", "idle_close_seconds", "env_passthrough", "trust_workspace", "approval_policy", "native_tools", "app_tools", "system_prompt", "model_literal", "sub_agents", "context_window",)
REQUIRED_FEATURES = ("auth", "claude_gui_auth", "claude_code_sign_in", "account_identity", "operation_facts_v1", "install_cli", "cli_update", "cli_version_check", "windows_install", "run_user_cli", "run_usage", "turn_usage", "max_turns", "usage_headroom", "image_input", "session", "interactive", "interactive_event_credit", "interactive_permission_modes", "interactive_ephemeral", "interactive_app_tools", "agent_approvals", "provider_turns", "sub_agents", "chat_context", "chat_compact", "app_tools_multi_server", "app_tools_system_prompt", "output_schema", "reports", "answer_deltas", "workspace_trust", "approval_policy", "native_tools", "image_generation", "tool_inventory", "app_tools", "auth_source", "model_catalog", "codex_model_aliases", "model_names", "chat_model_names", "settings_check", "policy_decision", "feature_status",)
CONFIGURED_RUN = {'policy_route': 'Run approval policies require permissions="user_cli", workspace_trusted=True, session="ephemeral".', 'unavailable': 'Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions="user_cli", workspace_trusted=True, session="ephemeral".', 'consent': 'Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.', 'shape': 'Configured runs require session="ephemeral", omit resume_session_id, output_schema and reports. Request answer_deltas=True only on a worker with verified configured delta support.', 'timeout': 'Invalid approval_timeout_seconds. Expected a finite number of seconds above zero within ten years.'}
# (kind, tool_call status or None): the frames a queue may drop.
DROPPABLE = frozenset({("answer_delta", None), ("tool_call", "updated"), ("approval_review_started", None)})
PERSISTENT_SESSION_COMMANDS = ('set_mode', 'set_title')
DISCOVERY_FEATURES = ('text', 'workspace_read', 'user_cli', 'output_schema', 'reports', 'answer_deltas', 'persistent', 'resume', 'approval_forwarding', 'timeout', 'auto_approve', 'auto_deny', 'interactive', 'ask', 'accept_edits', 'plan', 'auto_review', 'full_access', 'interrupt', 'set_mode', 'set_title', 'usage', 'run_usage', 'live_usage', 'turn_usage', 'context_usage', 'compact', 'context_window', 'max_turns', 'usage_headroom', 'image_input', 'model_catalog', 'codex_model_aliases', 'app_tools_multi_server', 'app_tools_system_prompt', 'sub_agents', 'api_key_auth')
DISCOVERY_SCOPES = {'turn_usage': 'chat', 'context_usage': 'chat', 'compact': 'chat', 'context_window': 'chat', 'usage_headroom': 'run', 'image_input': 'run', 'model_catalog': 'run', 'app_tools_multi_server': 'selected', 'app_tools_system_prompt': 'selected', 'sub_agents': 'selected', 'api_key_auth': 'run'}
NATIVE_TOOL_RULES = {'tools': {'web_search': ['codex', 'claude'], 'web_fetch': ['claude'], 'image_generation': ['codex'], 'sub_agents': ['codex', 'claude'], 'codex_browser_use': [], 'codex_computer_use': [], 'codex_memories': [], 'codex_view_image': []}, 'messages': {'invalid': 'native_tools must contain distinct registered tool names.', 'configured': 'native_tools is unavailable with permissions="user_cli".', 'resume': 'native_tools is unavailable when resuming a native session.', 'unmapped': 'The provider has no qualified mapping for this native tool.', 'deferred': 'This native tool is deferred pending reach and usage qualification.', 'codex_search_unavailable': "Restricted Codex runs offer no web search: Codex's web tool also opens and clicks pages, a domain limit holds only for the search, its events are incomplete and Codex does not report which tools it offers.", 'unverified': 'This native tool or its requested combination is unavailable on this route.', 'remedy': 'Omit native_tools or use a worker with verified support for the requested tool and route.', 'configured_remedy': 'Omit native_tools for a configured run or interactive user_cli session.', 'resume_remedy': 'Omit native_tools or start a fresh run.', 'artifact_dir': 'Provide a nonempty artifact_dir only when native_tools includes image_generation.', 'invalid_remedy': 'Pass a list of distinct registered tool names.', 'artifact_remedy': 'Supply a destination with image_generation or omit artifact_dir.', 'worker': 'The core does not support native_tools. Upgrade the SDK and bundled core together.'}}
APP_SERVER_RESERVED_NAMES = ('workspace', 'claude-in-chrome', 'computer-use', 'widgets')
APP_TOOLS_NATIVE = ('Read', 'Grep', 'Glob')
# Sign-in reasons of an inventory entry that are public error codes.
PUBLIC_AUTH_REASONS = ('cli_too_old',)
IMAGE_CLEANUP_MESSAGE = 'Image processing could not be fully cleaned up.'
ADMISSION_ROUTES = (('image_generation_with_images', 'codex', 'darwin', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('image_generation_with_images', 'codex', 'linux', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('image_generation_with_images', 'codex', 'win32', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('image_input', 'claude', 'darwin', 'prompt_only', 'ephemeral', '', (2, 1, 357)), ('image_input', 'claude', 'linux', 'prompt_only', 'ephemeral', '', (2, 1, 357)), ('image_input', 'claude', 'win32', 'prompt_only', 'ephemeral', '', (2, 1, 357)), ('image_input', 'codex', 'darwin', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('image_input', 'codex', 'linux', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('image_input', 'codex', 'win32', 'prompt_only', 'ephemeral', '', (0, 180, 0)), ('usage_headroom', 'claude', 'darwin', 'prompt_only', 'ephemeral', 'session', None), ('usage_headroom', 'claude', 'darwin', 'prompt_only', 'ephemeral', 'weekly', (2, 1, 357)), ('usage_headroom', 'claude', 'linux', 'prompt_only', 'ephemeral', 'session', (2, 1, 357)), ('usage_headroom', 'claude', 'linux', 'prompt_only', 'ephemeral', 'weekly', (2, 1, 357)), ('usage_headroom', 'claude', 'win32', 'prompt_only', 'ephemeral', 'session', (2, 1, 357)), ('usage_headroom', 'claude', 'win32', 'prompt_only', 'ephemeral', 'weekly', (2, 1, 357)), ('usage_headroom', 'codex', 'darwin', 'prompt_only', 'ephemeral', 'session', None), ('usage_headroom', 'codex', 'darwin', 'prompt_only', 'ephemeral', 'weekly', (0, 180, 0)), ('usage_headroom', 'codex', 'linux', 'prompt_only', 'ephemeral', 'session', None), ('usage_headroom', 'codex', 'linux', 'prompt_only', 'ephemeral', 'weekly', (0, 180, 0)), ('usage_headroom', 'codex', 'win32', 'prompt_only', 'ephemeral', 'session', None), ('usage_headroom', 'codex', 'win32', 'prompt_only', 'ephemeral', 'weekly', (0, 180, 0)), ('usage_headroom_with_images', 'claude', 'darwin', 'prompt_only', 'ephemeral', '', None), ('usage_headroom_with_images', 'claude', 'linux', 'prompt_only', 'ephemeral', '', None), ('usage_headroom_with_images', 'claude', 'win32', 'prompt_only', 'ephemeral', '', None))
# (tool, provider, os, operation, permissions, retention, minimum, live_verified)
NATIVE_TOOL_CANDIDATES = (('web_search', 'claude', 'darwin', 'run', 'prompt_only', 'ephemeral', None, False), ('web_search', 'claude', 'linux', 'run', 'prompt_only', 'ephemeral', None, False), ('web_search', 'claude', 'win32', 'run', 'prompt_only', 'ephemeral', None, False), ('web_search', 'claude', 'darwin', 'run', 'workspace_read', 'ephemeral', None, False), ('image_generation', 'codex', 'darwin', 'run', 'prompt_only', 'ephemeral', (0, 180, 0), True), ('image_generation', 'codex', 'linux', 'run', 'prompt_only', 'ephemeral', (0, 180, 0), True), ('image_generation', 'codex', 'win32', 'run', 'prompt_only', 'ephemeral', (0, 180, 0), True))
MAX_OUTBOUND_FRAME_BYTES = 8388608
MAX_INBOUND_FRAME_BYTES = 33554432
MAX_SCHEMA_BYTES = 16384
MAX_STRUCTURED_OUTPUT_BYTES = 1048576
MAX_REPORT_SPEC_BYTES = 65536
MAX_REPORT_BYTES = 16384
MAX_REPORT_STRING_BYTES = 1024
MAX_CONTENT_BYTES = 262144
MAX_NOTICE_MESSAGE_BYTES = 4096
MAX_COMPACTION_MESSAGE_BYTES = 4096
MAX_QUESTION_TOOLS = 1024
MAX_RUN_TAGS = 16
MAX_RUN_TAG_KEY_BYTES = 64
MAX_RUN_TAG_VALUE_BYTES = 256
MAX_RUN_TAGS_BYTES = 2048
MAX_COMPACTION_PLACES = 32
MAX_PROMPT_BYTES = 1048576
MAX_EXACT_CONTAINERS = 32
MAX_EXACT_VALUES = 65536
MAX_EXACT_NUMBER_BYTES = 64
MAX_EXACT_DIGITS = 34
MAX_EXACT_EXPONENT = 999
MAX_EXACT_ADJUSTED = 18
MAX_EXACT_NEGATIVE_ADJUSTED = 308
PROTOCOL_VERSION = 1
WIRE_ID_PATTERN = '[A-Za-z0-9._:-]{1,128}'
IDENTIFIER_PATTERN = '-{0,2}[A-Za-z][A-Za-z0-9_-]{0,63}'
SDK_ACTIVITY = 'stream_truncated'
STATUS_OF_CODE = {'timeout': 'timed_out', 'cancelled': 'cancelled'}
PERMISSIONS = ('prompt_only', 'workspace_read', 'user_cli', 'app_tools')
QUERY_OPERATIONS = ('run', 'interactive')
QUERY_SESSIONS = ('ephemeral', 'persistent')
MAX_COUNT = 18446744073709551615
MAX_IMAGE_BYTES = 1048576
MAX_IMAGE_COUNT = 4
MAX_IMAGE_BASE64_BYTES = 1572864
PLAN_AUTH = ('subscription',)
APP_TOOLS_PERMISSION = 'app_tools'
INPUT_MESSAGES = {
    'api_key': 'ApiKeyAuth takes a str or a callable that returns one.',
    'api_key_pickle': 'ApiKeyAuth holds a secret and cannot be pickled.',
    'old_core_api_key': 'The core is older than this SDK and takes no API key. Update the core or omit auth.',
    'old_core_compact': 'The core is older than this SDK and offers no compact(). Update the core.',
    'old_core_chat_change': 'The core is older than this SDK and offers no delete_chat() or archive_chat(). Update the core.',
    'old_core_self_test': 'The core is older than this SDK and offers no self_test(). Update the core.',
    'attested_removed': 'App tools no longer run under an attested supervisor. Build the request again.',
    'image_bytes': 'An image must contain between 1 byte and 1 MiB.',
    'image_count': 'Attach at most four images.',
    'image_total': 'The encoded images exceed the 1.5 MiB limit.',
    'image_object': 'Images must be bounded ImageInput objects.',
    'image_text': 'Supply nonempty text without NUL characters with images.',
    'prompt_rejected': 'The prompt or image attachments are invalid.',
    'executables': 'Use a trusted codex or claude command with an absolute executable path.',
    'executable_path': 'The executable override needs a nonempty path.',
    'inventory_operation': 'operation must be run, interactive or auth.',
    'question_operation': 'operation must be run or interactive.',
    'native_tools_operation': 'native_tools requires operation="run" or operation="interactive".',
    'run_features': 'selected must be a tuple of registered run feature names.',
    'features': 'selected must be a tuple of registered feature names.',
    'session_resume': 'Invalid session or resume selector.',
    'permissions_selector': 'Invalid permissions selector.',
    'approval_mode_selector': 'Invalid approval_mode selector.',
    'auth_provider': 'provider must be codex or claude.',
    'auth_method': 'method must be browser, code, device, gui or terminal.',
    'include_identity': 'include_identity must be a boolean.',
    'local_only_options': 'local_only and require_local_only must be booleans.',
    'old_core_local_only': 'The core is older than this SDK and has no local calls only. Update the core or remove the option.',
    'run_id': 'The run ID must be 1 to 128 safe characters.',
    'session_ref': 'The session reference must be 1 to 128 safe characters.',
    'command_id': 'The command ID must be 1 to 128 safe characters.',
    'session_command': 'Unknown session command.',
    'frame_limit': 'The request exceeds the 8 MiB frame limit.',
    'request_too_large': 'The {request} request is too large.',
    'command_too_large': 'The session command is too large.',
    'auth': 'Set auth to "subscription" or ApiKeyAuth(key).',
    'provider': 'The provider must be codex or claude.',
    'provider_launch': 'Choose the codex or claude provider.',
    'permission_profile': 'Unknown permission profile.',
    'approval_mode': 'The approval mode must be an identifier.',
    'acknowledgement': 'The full-access acknowledgement must be true or false.',
    'payload': 'The request payload must be a strict JSON object within its limits.',
    'prompt_file_size': 'The prompt exceeds the 1 MiB limit.',
    'prompt': 'Supply a Prompt with text for the provider.',
    'model_literal': 'model_literal must be a boolean.',
    'report_spec': 'Describe reports with a ReportSpec of named ReportType entries.',
    'unencodable': 'The request cannot be encoded as UTF-8 JSON.',
    'trust_token': 'Invalid workspace trust preview token.',
    'auth_bad_frame': 'The core sent an invalid authentication frame.',
}
CHECK_LONG_BYTES = 65536
RUN_SESSION_DEFAULT = 'ephemeral'
RUN_SESSION_FIELDS = {'ephemeral': {}, 'persistent': {'session': 'persistent'}}
RUN_SESSION_ERROR = 'Choose an ephemeral or persistent session.'
RUN_OPT_INS = ('run_usage', 'tool_inventory')
INVENTORY_OPT_INS = {'auth': ('operation_facts_v1', 'windows_install')}
INSTALL_OPT_INS = ('windows_install',)
APP_SESSION_OMITTED = ('workspace_trusted', 'approval_mode')
CHAT_SESSION_FIELDS = {'persistent': {}, 'ephemeral': {'session': 'ephemeral'}}
CHECK_CHAT_LEFT_OUT = ('context_window', 'sub_agents')
MODEL_OPERATIONS = (None, 'run')
MODEL_OPERATION = 'run'
POLICY_MANUAL_REPLY = ('invalid_request', 'Manual replies are unavailable while approval_policy is active.')
QUERY_RETENTION_PAIRS = {None: (('ephemeral', False), ('persistent', False), ('persistent', True), (None, False)), 'run': (('ephemeral', False), ('persistent', False), ('persistent', True), (None, False)), 'interactive': (('ephemeral', False), ('persistent', False), ('persistent', True), (None, False), (None, True))}
QUERY_DISCOVERY = {'run': ((None, 'run'), True), 'interactive': ((None, 'chat'), False)}
QUERY_PROFILE_SELECTION_ORDER = {'app_tools': ('app_tools_multi_server', 'app_tools_system_prompt', 'sub_agents', 'turn_usage', 'context_usage', 'compact', 'context_window', 'text', 'workspace_read', 'user_cli', 'output_schema', 'reports', 'answer_deltas', 'persistent', 'resume', 'approval_forwarding', 'timeout', 'auto_approve', 'auto_deny', 'interactive', 'ask', 'accept_edits', 'plan', 'auto_review', 'full_access', 'interrupt', 'set_mode', 'set_title', 'usage', 'run_usage', 'live_usage', 'max_turns', 'usage_headroom', 'image_input', 'model_catalog', 'codex_model_aliases', 'api_key_auth')}
# What a sign-in address must look like before an app may show or open it.
AUTH_BROWSER_ADDRESS = {'prefix': 'https://auth.openai.com/oauth/authorize?', 'redirect_uris': ['http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback', 'http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback'], 'key_punctuation': '_', 'value_punctuation': '-._~+', 'refused': '#\\', 'refused_escaped': '%#\\', 'max_length': 4096}
AUTH_DEVICE_ADDRESS = {'url': 'https://auth.openai.com/codex/device', 'code_min': 4, 'code_max': 32, 'code_punctuation': '-'}
# (provider, sign-in method) of each route that runs in the caller's terminal.
AUTH_TERMINAL_ROUTES = frozenset((('claude', 'terminal'),))
AUTH_NO_CONSOLE = 'Terminal sign-in needs an existing Windows console.'
AUTH_TIMEOUT_HINTS = {('codex', 'device'): 'If the verification page reported an error, check that device code authorization is enabled in ChatGPT Settings > Security.', ('claude', 'gui'): 'Run `claude auth login` once in a terminal on this host, then try again.'}
AUTH_TIMEOUT_REQUIRES_GUI = {('codex', 'device'): False, ('claude', 'gui'): True}
AUTH_TIMEOUT_CODES = ('timeout',)
AUTH_GUI_PROGRESS = {('claude', 'gui'): 2}
# Whether a sign-in's core is killed at watchdog expiry, and whether its frames may be traced.
AUTH_KILL_CORE_AT_EXPIRY = False
AUTH_TRACE_FRAMES = False
# (provider, sign-in method) of each route whose cleanup no result of the SDK can verify.
AUTH_UNVERIFIABLE_CLEANUP = {('claude', 'gui'): True}
AUTH_CODE_NOT_AWAITED = 'No sign-in code is awaited now.'
AUTH_CODE_UNCONFIRMED = "The sign-in ended before the code's delivery was confirmed. Its result says how it ended."
# ((Unix source, Windows source), setup page) of each provider's installer.
INSTALL_SOURCES = {'claude': (('https://claude.ai/install.sh', 'https://claude.ai/install.cmd'), 'https://code.claude.com/docs/en/setup'), 'codex': (('https://chatgpt.com/codex/install.sh', 'https://chatgpt.com/codex/install.ps1'), 'https://developers.openai.com/codex/cli/')}
# The pages an installer or update result may name: none, or the provider's own.
INSTALL_SETUP_PAGES = {'claude': (None, 'https://code.claude.com/docs/en/setup'), 'codex': (None, 'https://developers.openai.com/codex/cli/')}
AUTH_EVENT_KINDS = {None: ('started', 'code_answer'), 'browser': ('started', 'code_answer', 'browser_challenge'), 'device': ('started', 'code_answer', 'device_challenge'), 'gui': ('started', 'code_answer', 'gui_started'), 'terminal': ('started', 'code_answer', 'terminal_started'), 'code': ('started', 'code_answer', 'code_challenge')}
INSTALL_AVAILABILITY_MEMBERS = frozenset({'reason', 'remedy', 'setup_url', 'source'})
INSTALL_CODES = frozenset({'cancelled', 'core_error', 'installer_busy', 'installer_download_failed', 'installer_execution_failed', 'installer_no_change', 'installer_selection_mismatch', 'installer_unavailable', 'installer_verification_failed', 'invalid_request', 'local_only_refused', 'local_only_required', 'policy_invalid', 'timeout'})
INSTALL_REASONS = frozenset({'custom_executable', 'elevated_context', 'local_only', 'missing_prerequisite', 'package_managed_installation', 'prerequisite_check_failed', 'unqualified_platform', 'unsafe_home'})
INSTALL_REMEDIES = frozenset({'manual_install', 'update_override', 'use_verified_executable'})
APPROVAL_POLICY = {'values': ['auto_approve', 'auto_deny'], 'modes': ['ask', 'accept_edits', 'plan'], 'invalid': 'Invalid approval_policy. Expected auto_approve or auto_deny.', 'elevated': 'Approval policies require ask, accept_edits or plan. Omit approval_policy to use elevated modes.', 'qualified_reasons': {'codex': ['file-change scope qualification incomplete'], 'claude': ['file-tool scope qualification incomplete']}, 'unavailable_configured': 'auto_approve is unavailable for configured {provider} runs on {os}: {qualified_reason}. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy="auto_deny" on a qualified worker.', 'unavailable': 'Approval policies are unverified for this operation, provider, OS, mode and retention. Omit approval_policy and handle approvals with events() and reply().'}
POLICY_EVIDENCE = (('interactive', 'claude', 'darwin', 'ask', 'ephemeral', 'auto_deny'), ('interactive', 'claude', 'linux', 'ask', 'ephemeral', 'auto_deny'), ('interactive', 'claude', 'win32', 'ask', 'ephemeral', 'auto_deny'), ('interactive', 'codex', 'darwin', 'ask', 'ephemeral', 'auto_deny'), ('interactive', 'codex', 'linux', 'ask', 'ephemeral', 'auto_deny'), ('interactive', 'codex', 'win32', 'ask', 'ephemeral', 'auto_deny'), ('run', 'claude', 'darwin', 'ask', 'ephemeral', 'auto_approve'), ('run', 'claude', 'darwin', 'ask', 'ephemeral', 'auto_deny'), ('run', 'claude', 'linux', 'ask', 'ephemeral', 'auto_approve'), ('run', 'claude', 'linux', 'ask', 'ephemeral', 'auto_deny'), ('run', 'claude', 'win32', 'ask', 'ephemeral', 'auto_approve'), ('run', 'claude', 'win32', 'ask', 'ephemeral', 'auto_deny'), ('run', 'codex', 'darwin', 'ask', 'ephemeral', 'auto_approve'), ('run', 'codex', 'darwin', 'ask', 'ephemeral', 'auto_deny'), ('run', 'codex', 'linux', 'ask', 'ephemeral', 'auto_approve'), ('run', 'codex', 'linux', 'ask', 'ephemeral', 'auto_deny'), ('run', 'codex', 'win32', 'ask', 'ephemeral', 'auto_approve'), ('run', 'codex', 'win32', 'ask', 'ephemeral', 'auto_deny'))
POLICY_DISABLED = {}
# Run-mode rules and evidence (x-run-mode-rules, src/protocol/run-evidence.json).
RUN_LABELS = {'provider': {'claude': 'Claude', 'codex': 'Codex'}, 'os': {'darwin': 'macOS', 'linux': 'Linux', 'win32': 'Windows'}, 'permissions': {'prompt_only': 'prompt_only', 'workspace_read': 'workspace_read', 'user_cli': 'user_cli'}, 'retention': {'ephemeral': 'fresh ephemeral', 'persistent': 'fresh persistent', 'resume': 'persistent resume'}}
RUN_SELECTOR_DOMAINS = {'permissions': 'prompt_only, workspace_read or user_cli', 'session': 'ephemeral or persistent', 'resume_session_id': 'a lowercase UUID', 'answer_deltas': 'a boolean'}
RUN_VALIDATION_MESSAGES = {'deadline': 'The deadline must be a finite number of seconds above zero.', 'selector': 'Invalid {parameter}. Expected {domain}.', 'retention_pair': 'resume_session_id requires session="persistent". Remove resume_session_id to start fresh.'}
RUN_FEATURES = ({'keep': 'keep output_schema', 'label': 'structured output (output_schema)', 'name': 'output_schema', 'omit': 'omit output_schema', 'subject': 'structured output (output_schema)', 'future': {}}, {'keep': 'keep reports', 'label': 'task reports (reports)', 'name': 'reports', 'omit': 'omit reports', 'subject': 'task reporting (reports)', 'future': {}}, {'keep': 'answer_deltas=True', 'label': 'live answer deltas (answer_deltas=True)', 'name': 'answer_deltas', 'omit': 'answer_deltas=False', 'subject': 'live answer streaming (answer_deltas=True)', 'future': {'codex': 'Requires a Codex build and worker advertising run_user_cli_answer_deltas for user_cli and fresh ephemeral. Only after approving the workspace and CLI setup, use permissions="user_cli", workspace_trusted=True, session="ephemeral", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, omit approval_policy, omit approval_timeout_seconds for live answer deltas (answer_deltas=True).'}})
RUN_USAGE_FEATURES = ('run_usage', 'live_usage')
MAX_TURNS = 2147483647
RUN_RULES = (
    {'id': 'configured_features', 'provider': (), 'os': (), 'permissions': ('user_cli',), 'retention': (), 'features': ('output_schema', 'reports'), 'min_features': 0, 'fallback': False, 'code': 'unsupported_setting', 'reason': '{provider} {features} require clean permissions in this build. Configured runs support ordinary text and separately verified native answer deltas.'},
    {'id': 'combined', 'provider': (), 'os': (), 'permissions': (), 'retention': (), 'features': (), 'min_features': 2, 'fallback': False, 'code': 'unsupported_setting', 'reason': '{provider} cannot combine {features} in one run.'},
    {'id': 'codex_answer_deltas', 'provider': ('codex',), 'os': (), 'permissions': ('workspace_read',), 'retention': (), 'features': ('answer_deltas',), 'min_features': 0, 'fallback': False, 'code': 'unsupported_setting', 'reason': 'Codex live answer deltas (answer_deltas=True) are unavailable with permissions="{permissions}". A restricted Codex run streams on a thread without a shell tool, which Codex needs to read the workspace.'},
    {'id': 'codex_reports_retention', 'provider': ('codex',), 'os': (), 'permissions': (), 'retention': ('persistent', 'resume'), 'features': ('reports',), 'min_features': 0, 'fallback': False, 'code': 'unsupported_setting', 'reason': 'Codex task reports (reports) require fresh ephemeral exec instructions.'},
    {'id': 'workspace_read_os', 'provider': (), 'os': ('linux', 'win32'), 'permissions': ('workspace_read',), 'retention': (), 'features': (), 'min_features': 0, 'fallback': False, 'code': 'unsupported_setting', 'reason': '{provider} {features} cannot use permissions="workspace_read" on {os}. Workspace reads require macOS.'},
    {'id': 'unverified', 'provider': (), 'os': (), 'permissions': (), 'retention': (), 'features': (), 'min_features': 0, 'fallback': True, 'code': 'unsupported_setting', 'reason': '{provider} {subject} is unverified for permissions="{permissions}" with {retention} on {os} in this build.'},
)
RUN_REMEDY = {'fallback_permissions': 'prompt_only', 'retention': 'ephemeral', 'settings': ('permissions="{permissions}"', 'workspace_trusted=False', 'session="ephemeral"', 'omit resume_session_id'), 'alternative': 'For {feature}, use {settings}, omit approval_policy, omit approval_timeout_seconds.', 'missing_build': 'Requires a {provider} build and worker advertising {capability} for {permissions} and {retention}.'}
# (feature, provider, os, permissions, retention) of each verified route.
RUN_EVIDENCE = frozenset({
    ('output_schema', 'claude', 'darwin', 'prompt_only', 'ephemeral'),
    ('output_schema', 'claude', 'darwin', 'prompt_only', 'persistent'),
    ('output_schema', 'claude', 'darwin', 'prompt_only', 'resume'),
    ('output_schema', 'claude', 'linux', 'prompt_only', 'ephemeral'),
    ('output_schema', 'claude', 'linux', 'prompt_only', 'persistent'),
    ('output_schema', 'claude', 'linux', 'prompt_only', 'resume'),
    ('output_schema', 'claude', 'win32', 'prompt_only', 'ephemeral'),
    ('output_schema', 'claude', 'win32', 'prompt_only', 'persistent'),
    ('output_schema', 'claude', 'win32', 'prompt_only', 'resume'),
    ('output_schema', 'codex', 'darwin', 'prompt_only', 'ephemeral'),
    ('output_schema', 'codex', 'darwin', 'prompt_only', 'persistent'),
    ('output_schema', 'codex', 'darwin', 'prompt_only', 'resume'),
    ('output_schema', 'codex', 'linux', 'prompt_only', 'ephemeral'),
    ('output_schema', 'codex', 'linux', 'prompt_only', 'persistent'),
    ('output_schema', 'codex', 'linux', 'prompt_only', 'resume'),
    ('output_schema', 'codex', 'win32', 'prompt_only', 'ephemeral'),
    ('output_schema', 'codex', 'win32', 'prompt_only', 'persistent'),
    ('output_schema', 'codex', 'win32', 'prompt_only', 'resume'),
    ('reports', 'claude', 'darwin', 'prompt_only', 'ephemeral'),
    ('reports', 'claude', 'darwin', 'prompt_only', 'persistent'),
    ('reports', 'claude', 'darwin', 'prompt_only', 'resume'),
    ('reports', 'codex', 'darwin', 'prompt_only', 'ephemeral'),
    ('reports', 'codex', 'linux', 'prompt_only', 'ephemeral'),
    ('reports', 'codex', 'win32', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'claude', 'darwin', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'claude', 'darwin', 'prompt_only', 'persistent'),
    ('answer_deltas', 'claude', 'darwin', 'prompt_only', 'resume'),
    ('answer_deltas', 'claude', 'darwin', 'workspace_read', 'ephemeral'),
    ('answer_deltas', 'claude', 'darwin', 'workspace_read', 'persistent'),
    ('answer_deltas', 'claude', 'darwin', 'workspace_read', 'resume'),
    ('answer_deltas', 'claude', 'darwin', 'user_cli', 'ephemeral'),
    ('answer_deltas', 'claude', 'linux', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'claude', 'linux', 'prompt_only', 'persistent'),
    ('answer_deltas', 'claude', 'linux', 'prompt_only', 'resume'),
    ('answer_deltas', 'claude', 'linux', 'user_cli', 'ephemeral'),
    ('answer_deltas', 'claude', 'win32', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'claude', 'win32', 'prompt_only', 'persistent'),
    ('answer_deltas', 'claude', 'win32', 'prompt_only', 'resume'),
    ('answer_deltas', 'claude', 'win32', 'user_cli', 'ephemeral'),
    ('answer_deltas', 'codex', 'darwin', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'codex', 'darwin', 'prompt_only', 'persistent'),
    ('answer_deltas', 'codex', 'darwin', 'prompt_only', 'resume'),
    ('answer_deltas', 'codex', 'darwin', 'user_cli', 'ephemeral'),
    ('answer_deltas', 'codex', 'linux', 'prompt_only', 'ephemeral'),
    ('answer_deltas', 'codex', 'linux', 'prompt_only', 'persistent'),
    ('answer_deltas', 'codex', 'linux', 'prompt_only', 'resume'),
    ('answer_deltas', 'codex', 'linux', 'user_cli', 'ephemeral'),
    ('answer_deltas', 'codex', 'win32', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'claude', 'darwin', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'claude', 'linux', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'claude', 'win32', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'codex', 'darwin', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'codex', 'linux', 'user_cli', 'ephemeral'),
    ('run_user_cli', 'codex', 'win32', 'user_cli', 'ephemeral'),
    ('run_usage', 'claude', 'darwin', 'prompt_only', 'ephemeral'),
    ('run_usage', 'claude', 'darwin', 'prompt_only', 'persistent'),
    ('run_usage', 'claude', 'darwin', 'prompt_only', 'resume'),
    ('run_usage', 'claude', 'darwin', 'workspace_read', 'ephemeral'),
    ('run_usage', 'claude', 'darwin', 'user_cli', 'ephemeral'),
    ('run_usage', 'claude', 'linux', 'prompt_only', 'ephemeral'),
    ('run_usage', 'claude', 'linux', 'prompt_only', 'persistent'),
    ('run_usage', 'claude', 'linux', 'prompt_only', 'resume'),
    ('run_usage', 'claude', 'linux', 'user_cli', 'ephemeral'),
    ('run_usage', 'claude', 'win32', 'prompt_only', 'ephemeral'),
    ('run_usage', 'claude', 'win32', 'prompt_only', 'persistent'),
    ('run_usage', 'claude', 'win32', 'prompt_only', 'resume'),
    ('run_usage', 'claude', 'win32', 'user_cli', 'ephemeral'),
    ('run_usage', 'codex', 'darwin', 'prompt_only', 'ephemeral'),
    ('run_usage', 'codex', 'darwin', 'prompt_only', 'persistent'),
    ('run_usage', 'codex', 'linux', 'prompt_only', 'ephemeral'),
    ('run_usage', 'codex', 'linux', 'prompt_only', 'persistent'),
    ('run_usage', 'codex', 'win32', 'prompt_only', 'ephemeral'),
    ('run_usage', 'codex', 'win32', 'prompt_only', 'persistent'),
    ('live_usage', 'codex', 'darwin', 'user_cli', 'ephemeral'),
    ('live_usage', 'codex', 'linux', 'user_cli', 'ephemeral'),
    ('live_usage', 'codex', 'win32', 'user_cli', 'ephemeral'),
    ('max_turns', 'claude', 'darwin', 'workspace_read', 'ephemeral'),
})
