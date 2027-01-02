//! Generated from src/protocol/schema/run.schema.json and src/protocol/run-evidence.json.
//! Do not edit. Regenerate with `python scripts/checks/gen_protocol_tables.py write`.

use super::{Feature, NativeToolRoute, Rule, Route};

pub(crate) const EVENT_WINDOW_FRAMES: usize = 512;
pub(crate) const EVENT_WINDOW_BYTES: usize = 34603008;
pub(crate) const RECEIPT_BYTES: usize = 2048;
pub(crate) const RECEIPT_FRAMES: usize = 16385;
pub(crate) const TITLE_PERMITS: usize = 256;
pub(crate) const COMPACTION_MESSAGE_BYTES: usize = 4096;
pub(crate) const COMPACTION_PLACES: usize = 32;
pub(crate) const IMAGE_CLEANUP_MESSAGE: &str = "Image processing could not be fully cleaned up.";
pub(crate) const CONFIGURED_POLICY_ROUTE: &str = "Run approval policies require permissions=\"user_cli\", workspace_trusted=True, session=\"ephemeral\".";
pub(crate) const CONFIGURED_UNAVAILABLE: &str = "Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions=\"user_cli\", workspace_trusted=True, session=\"ephemeral\".";
pub(crate) const CONFIGURED_CONSENT: &str = "Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.";
pub(crate) const CONFIGURED_SHAPE: &str = "Configured runs require session=\"ephemeral\", omit resume_session_id, output_schema and reports. Request answer_deltas=True only on a worker with verified configured delta support.";
pub(crate) const CONFIGURED_TIMEOUT: &str = "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero within ten years.";
pub(crate) const CHECK_AUTH: &str = "Set auth to \"subscription\" or ApiKeyAuth(key).";
pub(crate) const CHECK_GUARD_THRESHOLD: &str = "Set each session or weekly usage threshold once, from 0 to 100.";
pub(crate) const CHECK_ON_UNAVAILABLE: &str = "Choose refuse or allow for on_unavailable.";
pub(crate) const CHECK_GUARD_ROUTE: &str = "The usage guard is unavailable for this run.";
pub(crate) const CHECK_GUARD_REMEDY: &str = "Use a fresh restricted prompt_only run without other opt-ins, or omit max_used_percent.";
pub(crate) const CHECK_TAGS: &str = "Run tags must be a mapping of up to 16 UTF-8 string pairs within the size limits.";
pub(crate) const CHECK_IMAGE_PROMPT: &str = "Supply nonempty UTF-8 prompt text within 1 MiB.";
pub(crate) const CHECK_PROMPT_SIZE: &str = "The prompt exceeds the 1 MiB limit.";
pub(crate) const CHECK_APP_TOOLS_OUTSIDE: &str = "App tools settings require permissions=\"app_tools\".";
pub(crate) const CHECK_SYSTEM_PROMPT_OUTSIDE: &str = "system_prompt requires permissions=\"app_tools\".";
pub(crate) const CHECK_APP_TOOLS_PROVIDER: &str = "The app_tools permission profile is available only with Claude.";
pub(crate) const CHECK_APP_TOOLS_SHAPE: &str = "Claude app_tools requires a fresh ephemeral run and its own tool allowlists.";
pub(crate) const CHECK_APP_CONFIG: &str = "Supply a valid app_tools config with an absolute command and distinct app tool names.";
pub(crate) const CHECK_APP_SERVERS: &str = "Supply 1 to 8 distinct named app servers with native tools set only on the wrapper.";
pub(crate) const CHECK_APP_NATIVE_TOOLS: &str = "Claude app_tools native tools must be distinct names from Read, Grep and Glob.";
pub(crate) const CHECK_SYSTEM_PROMPT: &str = "Supply a nonempty system_prompt of at most 16 KiB of UTF-8 text without NUL characters.";
pub(crate) const CHECK_MAX_TURNS: &str = "max_turns must be an integer from 1 to 2147483647.";
pub(crate) const CHECK_TURN_UNVERIFIED: &str = "Native turn limits (max_turns) are unverified for this run.";
pub(crate) const CHECK_TURN_REMEDY: &str = "Omit max_turns or use a worker and Claude CLI with verified native turn limits for fresh ephemeral workspace_read runs on macOS.";
pub(crate) const CHECK_TURN_APP_TOOLS: &str = "Claude app_tools cannot be combined with max_turns.";
pub(crate) const CHECK_WORKSPACE_TRUSTED: &str = "Invalid workspace_trusted. Expected a boolean.";
pub(crate) const CHECK_APPROVAL_TIMEOUT: &str = "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero.";
pub(crate) const CHECK_APPROVAL_BOUNDS: &str = "Run approval bounds require a configured manual route. Omit approval_timeout_seconds.";
pub(crate) const CHECK_PROVIDER: &str = "The provider must be codex or claude.";
pub(crate) const CHECK_PROVIDER_LAUNCH: &str = "Choose the codex or claude provider.";
pub(crate) const CHECK_WORKING_DIRECTORY: &str = "The working directory must be a path.";
pub(crate) const CHECK_PROMPT: &str = "Supply a Prompt with text for the provider.";
pub(crate) const CHECK_PERMISSION_PROFILE: &str = "Unknown permission profile.";
pub(crate) const CHECK_SESSION: &str = "Choose an ephemeral or persistent session.";
pub(crate) const CHECK_SESSION_ID: &str = "The session ID must be text.";
pub(crate) const CHECK_MODEL_TEXT: &str = "The model must be text.";
pub(crate) const CHECK_EFFORT_TEXT: &str = "The effort must be text.";
pub(crate) const CHECK_MODEL_LITERAL: &str = "model_literal must be a boolean.";
pub(crate) const CHECK_UNENCODABLE: &str = "The request cannot be encoded as UTF-8 JSON.";
pub(crate) const CHECK_SCHEMA_PAYLOAD: &str = "The request payload must be a strict JSON object within its limits.";
pub(crate) const CHECK_REPORT_SPEC: &str = "Describe reports with a ReportSpec of named ReportType entries.";
pub(crate) const CHAT_PERMISSIONS: &str = "An interactive session requires user_cli or app_tools permissions.";
pub(crate) const CHAT_WORKSPACE_TRUST: &str = "Workspace trust settings must be true or false.";
pub(crate) const CHAT_MODE_IDENTIFIER: &str = "The approval mode must be an identifier.";
pub(crate) const CHAT_NATIVE_ID: &str = "The native session ID must be a lowercase canonical UUID.";
pub(crate) const CHAT_TITLE: &str = "The session title must be nonempty text.";
pub(crate) const CHAT_CONTEXT_WINDOW: &str = "The context window must be a positive whole number of tokens.";
pub(crate) const CHAT_CONTEXT_WINDOW_SMALL: &str = "Claude needs a context window of at least 100,000 tokens.";
pub(crate) const CHAT_CONTEXT_WINDOW_REFUSED: &str = "Codex refused the context window. Choose another value or leave context_window unset.";
pub(crate) const CHAT_RETENTION: &str = "Select persistent or ephemeral session retention.";
pub(crate) const CHAT_RESUME_RETENTION: &str = "Resume and titles require a persistent interactive session.";
pub(crate) const CHAT_CONSENT: &str = "Set workspace_trusted=True to acknowledge the workspace for a user_cli session.";
pub(crate) const CHAT_ENV_NAMES: &str = "Supply up to 64 distinct environment variable names.";
pub(crate) const CHAT_ACKNOWLEDGEMENT: &str = "The full-access acknowledgement must be true or false.";
pub(crate) const CHAT_APP_SHAPE: &str = "A Claude app_tools session has to be fresh and ephemeral, without trust, approval, environment or native tool settings.";
pub(crate) const CHAT_APP_NATIVE_TOOLS: &str = "A Claude app_tools session offers only app tools. Omit native_tools.";
pub(crate) const CHAT_MODE_UNOFFERED: &str = "The provider does not offer the requested approval mode.";
pub(crate) const CHAT_ACKNOWLEDGEMENT_REQUIRED: &str = "Full access requires an explicit acknowledgement on this request.";
pub(crate) const STATUS_API_KEY_UPGRADE: &str = "Upgrade the SDK and bundled core together for API key support.";
pub(crate) const STATUS_APP_PROVIDER: &str = "The app_tools profile requires a Claude {route}.";
pub(crate) const STATUS_APP_SHAPE: &str = "Choose a fresh ephemeral Claude app_tools {route} with its own tool allowlists.";
pub(crate) const STATUS_APP_WORKER: &str = "Upgrade the SDK and bundled core together for {bit} support.";
pub(crate) const STATUS_APP_INVENTORY: &str = "Request a provider inventory with operation=\"{operation}\".";
pub(crate) const STATUS_APP_MULTI_SERVER: &str = "Named app servers require permissions=\"app_tools\".";
pub(crate) const STATUS_APP_SYSTEM_PROMPT: &str = "A system prompt requires permissions=\"app_tools\".";
pub(crate) const STATUS_TURN_UPGRADE: &str = "Upgrade the SDK and bundled core together or omit max_turns.";
pub(crate) const STATUS_ALIAS_ROUTE: &str = "Codex family selectors require a compatible Codex run or chat.";
pub(crate) const STATUS_USAGE_COMBINATION: &str = "Run usage evidence covers default options for the selected profile and retention.";
pub(crate) const STATUS_WORKSPACE_READ_OS: &str = "workspace_read requires a verified macOS worker. Use permissions=\"prompt_only\".";
pub(crate) const STATUS_CHAT_FEATURE: &str = "This feature is unavailable for run. Use operation=\"interactive\" for chat features.";
pub(crate) const STATUS_TURN_USAGE_UPGRADE: &str = "Upgrade the SDK and bundled core together for turn usage.";
pub(crate) const STATUS_TURN_USAGE_UNVERIFIED: &str = "Turn usage has no live evidence for this route.";
pub(crate) const STATUS_POLICY_UPGRADE: &str = "The core does not support approval_policy. Upgrade the SDK and bundled core together.";
pub(crate) const STATUS_WORKER_BIT: &str = "{label} {feature} needs a worker advertising {bit}. Upgrade the SDK and bundled core together.";
pub(crate) const STATUS_NOT_PROBED: &str = "{label} {operation} surface was not probed. Call list_providers(operation=\"{operation}\") and query the returned inventory.";
pub(crate) const STATUS_MISSING_EVIDENCE: &str = "Use a worker with verified {features} for {label} {profile} and {keep}.";
pub(crate) const STATUS_SESSION_UNVERIFIED: &str = "Use a worker with verified session support.";
pub(crate) const STATUS_CLI_MISSING: &str = "Install {label} CLI or select it with Client(executables=...).";
pub(crate) const STATUS_NATIVE_MAX_TURNS: &str = "Native tools have no verified max_turns route.";
pub(crate) const STATUS_NATIVE_ROUTE_MISSING: &str = "The worker did not report this native tool route.";
pub(crate) const STATUS_NATIVE_MINIMUM: &str = "This native tool requires {label} CLI {version} or newer.";
pub(crate) const STATUS_NATIVE_PENDING: &str = "Requestable. Live verification is pending.";
pub(crate) const STATUS_MODEL_UPGRADE: &str = "Upgrade the SDK and bundled core together.";
pub(crate) const STATUS_MODEL_INCLUDE: &str = "Request run inventory with include_models=True.";
pub(crate) const STATUS_ALIAS_SHAPE: &str = "Codex family selectors are for Codex, and a configured run has to be ephemeral.";
pub(crate) const STATUS_ALIAS_INVENTORY: &str = "Request run inventory for a compatible configured Codex CLI.";
pub(crate) const STATUS_IMAGE_WINDOWS: &str = "Windows trigger delivery has no verified quota deadline bound.";
pub(crate) const STATUS_IMAGE_UPGRADE: &str = "Upgrade the SDK and bundled core together for {name}.";
pub(crate) const STATUS_IMAGE_INVENTORY: &str = "Request provider inventory with operation=\"run\".";
pub(crate) const STATUS_GUARD_MINIMUM: &str = "The usage guard requires {label} CLI {version} or newer.";
pub(crate) const STATUS_GUARD_UNVERIFIED: &str = "The usage guard has no live verification for this provider and system.";
pub(crate) const STATUS_IMAGE_MINIMUM: &str = "Image input requires {label} CLI {version} or newer.";
pub(crate) const STATUS_ISOLATED_MINIMUM: &str = "Live text of a restricted {label} run requires {label} CLI {version} or newer.";
pub(crate) const STATUS_GUARD_PARTIAL: &str = "Only the {window} window is live-verified.";
pub(crate) const STATUS_TEMPLATE_MINIMUM: &str = "Template images require {label} CLI {version} or newer.";
pub(crate) const STATUS_TEMPLATE_PENDING: &str = "Requestable. Templates with image generation have no live test.";
pub(crate) const STATUS_ADMISSION_COMBINATION: &str = "This combination has no verified admission route.";
pub(crate) const STATUS_REPORTS_CODEX: &str = "Codex task reports (reports) are requestable. Codex checks developer_instructions at launch.";
pub(crate) const STATUS_CHAT_PROFILE: &str = "Interactive sessions require permissions=\"user_cli\" and workspace_trusted=True.";
pub(crate) const STATUS_CHAT_PERSISTENT_CONTROL: &str = "This control requires session=\"persistent\". Use session=\"persistent\" to change the mode or title.";
pub(crate) const STATUS_CHAT_RUN_ONLY: &str = "Run-only features are unavailable for interactive sessions. Use operation=\"run\".";
pub(crate) const STATUS_CHAT_MODE_UNVERIFIED: &str = "Use a worker with verified interactive mode support.";
pub(crate) const STATUS_CHAT_INCOMPATIBLE: &str = "Select a compatible {label} CLI with Client(executables=...).";
pub(crate) const AUTH_STATUS_REQUEST: &str = "Request an auth inventory for this candidate.";
pub(crate) const AUTH_STATUS_CLI_TOO_OLD: &str = "Upgrade the CLI or select a compatible executable.";
pub(crate) const AUTH_STATUS_CHECK_FAILED: &str = "Verify the CLI installation and its authentication status.";
pub(crate) const AUTH_STATUS_UNSUPPORTED: &str = "Select an installation that supports the requested auth operation.";
pub(crate) const AUTH_STATUS_GUI_UNAVAILABLE: &str = "GUI sign-in is unavailable.";
pub(crate) const AUTH_STATUS_TERMINAL_REMEDY: &str = "Run `claude auth login` once in a terminal on this host, then try again.";
pub(crate) const AUTH_MESSAGE_AUTH_BUSY: &str = "Another operation is changing this provider's credentials.";
pub(crate) const AUTH_MESSAGE_AUTH_CHECK_FAILED: &str = "Verify Claude Code's authentication status and try again.";
pub(crate) const AUTH_MESSAGE_AUTH_CLEANUP_UNSAFE: &str = "A Claude Code descendant may still be running. Verification is unsafe and the account state is unknown.";
pub(crate) const AUTH_MESSAGE_AUTH_DEVICE_DISABLED: &str = "Enable device code authorization for Codex in ChatGPT Settings > Security.";
pub(crate) const AUTH_MESSAGE_AUTH_FLOW_FAILED: &str = "The authentication operation could not be verified. Check the CLI and try again.";
pub(crate) const AUTH_MESSAGE_AUTH_PORT_CONFLICT: &str = "Codex's browser callback port is in use.";
pub(crate) const AUTH_MESSAGE_AUTH_SUPERSEDED: &str = "The Codex account changed before sign-in completed.";
pub(crate) const AUTH_MESSAGE_AUTH_CODE_REJECTED: &str = "Claude Code did not accept the code. Start the sign-in again for a new link.";
pub(crate) const AUTH_MESSAGE_BAD_FRAME: &str = "The core sent an invalid authentication frame.";
pub(crate) const AUTH_MESSAGE_BROWSER_SIGN_IN: &str = "Codex's loopback callback on ports 1455 and 1457 can cancel another login on the same host.";
pub(crate) const AUTH_MESSAGE_CANCELLED: &str = "The authentication operation was cancelled.";
pub(crate) const AUTH_MESSAGE_CLAUDE_BROWSER_SIGN_IN: &str = "Claude Code has no browser sign-in. Use the code, gui or terminal method.";
pub(crate) const AUTH_MESSAGE_CLI_TOO_OLD: &str = "Upgrade Claude Code or select a compatible executable.";
pub(crate) const AUTH_MESSAGE_CODE_FORMAT: &str = "The code does not have the format of a sign-in code.";
pub(crate) const AUTH_MESSAGE_CODE_NOT_AWAITED: &str = "No sign-in code is awaited now.";
pub(crate) const AUTH_MESSAGE_CORE_ERROR: &str = "The core could not complete authentication.";
pub(crate) const AUTH_MESSAGE_INVALID_REQUEST: &str = "The authentication request is invalid.";
pub(crate) const AUTH_MESSAGE_SUBSCRIPTION_REQUIRED: &str = "Sign in with an eligible Claude subscription.";
pub(crate) const AUTH_MESSAGE_TERMINAL_RESTORE: &str = "The caller's terminal settings could not be restored.";
pub(crate) const AUTH_MESSAGE_TIMEOUT: &str = "The authentication operation exceeded its deadline.";
pub(crate) const AUTH_MESSAGE_UNSUPPORTED_SETTING: &str = "This authentication route, CLI or credential store is unsupported.";
pub(crate) const AUTH_LOGOUT_EXTERNAL_OWNER: &str = "Codex logout failed because the App Server host owns the configured authentication.";
pub(crate) const AUTH_LOGOUT_REJECTED: &str = "The Codex App Server rejected the logout request (JSON-RPC error -32600).";
pub(crate) const AUTH_LOGOUT_KEYRING_DELETE: &str = "Codex logout failed to delete auth from the keyring.";
pub(crate) const AUTH_LOGOUT_ENCRYPTED_DELETE: &str = "Codex logout failed to delete auth from encrypted storage.";
pub(crate) const AUTH_LOGOUT_KEYRING_LOAD: &str = "Codex logout failed to load auth from the keyring.";
pub(crate) const AUTH_LOGOUT_ENCRYPTED_LOAD: &str = "Codex logout failed to load auth from encrypted storage.";
pub(crate) const AUTH_LOGOUT_PARSE: &str = "Codex logout failed to parse stored authentication.";
pub(crate) const AUTH_LOGOUT_DENIED: &str = "Codex logout was denied access to the authentication store.";
pub(crate) const AUTH_LOGOUT_FAILED: &str = "The Codex App Server could not complete logout (JSON-RPC error -32603).";
pub(crate) const TRUST_MESSAGE_MALFORMED_TOKEN: &str = "Invalid workspace trust preview token.";
pub(crate) const MODEL_OPERATION: &str = "run";
pub(crate) const MAX_IMAGE_BYTES: usize = 1048576;
pub(crate) const MAX_IMAGE_COUNT: usize = 4;
pub(crate) const MAX_IMAGE_BASE64_BYTES: usize = 1572864;
pub(crate) const MAX_PROMPT_BYTES: usize = 1048576;
pub(crate) const AUTH_PLANS: &[&str] = &["free", "go", "plus", "pro", "max", "ultra", "prolite", "promax", "team", "self_serve_business_prolite", "self_serve_business_usage_based", "business", "ent26", "hc_consumption", "law", "finserv", "enterprise_cbp_automation", "enterprise_cbp_usage_based", "enterprise", "edu", "edu_plus", "edu_pro", "sci", "sci_plus", "unknown"];
pub(crate) const PERSISTENT_SESSION_COMMANDS: &[&str] = &["set_mode", "set_title"];
pub(crate) const APP_SERVER_RESERVED_NAMES: &[&str] = &["workspace", "claude-in-chrome", "computer-use", "widgets"];
pub(crate) const DISCOVERY_FEATURES: &[&str] = &["text", "workspace_read", "user_cli", "output_schema", "reports", "answer_deltas", "persistent", "resume", "approval_forwarding", "timeout", "auto_approve", "auto_deny", "interactive", "ask", "accept_edits", "plan", "auto_review", "full_access", "interrupt", "set_mode", "set_title", "usage", "run_usage", "live_usage", "turn_usage", "context_usage", "compact", "context_window", "max_turns", "usage_headroom", "image_input", "model_catalog", "codex_model_aliases", "app_tools_multi_server", "app_tools_system_prompt", "sub_agents", "api_key_auth"];
pub(crate) const AUTH_FEATURES: &[&str] = &["auth_status", "browser_sign_in", "device_sign_in", "terminal_sign_in", "code_sign_in", "sign_out"];
pub(crate) const AUTH_LOGOUT_MESSAGES: &[&str] = &["Codex logout failed because the App Server host owns the configured authentication.", "The Codex App Server rejected the logout request (JSON-RPC error -32600).", "Codex logout failed to delete auth from the keyring.", "Codex logout failed to delete auth from encrypted storage.", "Codex logout failed to load auth from the keyring.", "Codex logout failed to load auth from encrypted storage.", "Codex logout failed to parse stored authentication.", "Codex logout was denied access to the authentication store.", "The Codex App Server could not complete logout (JSON-RPC error -32603)."];
pub(crate) const ERROR_CODES: &[&str] = &["cli_missing", "invalid_request", "unsupported_setting", "permission_denied", "auth_required", "subscription_required", "auth_check_failed", "quota_exceeded", "provider_error", "protocol_error", "timeout", "cancelled", "core_error", "session_not_found", "session_busy", "agent_limit", "local_only_required", "local_only_refused", "policy_invalid", "auth_mismatch", "credentials_refused", "credit_exhausted"];
pub(crate) const RUN_ERROR_CODES: &[&str] = &["cli_missing", "invalid_request", "unsupported_setting", "permission_denied", "auth_required", "subscription_required", "auth_check_failed", "quota_exceeded", "provider_error", "protocol_error", "timeout", "cancelled", "core_error", "session_not_found", "session_busy", "agent_limit", "local_only_required", "local_only_refused", "policy_invalid", "auth_mismatch", "credentials_refused", "credit_exhausted", "output_invalid", "limit_turns", "usage_headroom", "usage_unavailable", "usage_probe_failed", "unsupported_input", "image_validation_failed", "image_cleanup_failed", "image_generation_failed", "limit_unsupported", "model_catalog_unavailable", "unknown_model_family", "model_family_unverifiable", "model_effort_unsupported", "model_selection_mismatch"];
pub(crate) const APPROVAL_MODES: &[&str] = &["ask", "accept_edits", "plan", "auto_review", "full_access"];
pub(crate) const AUTH_SOURCES: &[&str] = &["subscription", "api_key"];
pub(crate) const AUTH_STATUSES: &[&str] = &["signed_in", "signed_out", "subscription_required", "unknown"];
pub(crate) const USAGE_STATUSES: &[&str] = &["not_requested", "available", "unavailable"];
pub(crate) const APP_TOOLS_NATIVE: &[&str] = &["Read", "Grep", "Glob"];
pub(crate) const DISCOVERY_SCOPES: &[(&str, &str)] = &[("turn_usage", "chat"), ("context_usage", "chat"), ("compact", "chat"), ("context_window", "chat"), ("usage_headroom", "run"), ("image_input", "run"), ("model_catalog", "run"), ("app_tools_multi_server", "selected"), ("app_tools_system_prompt", "selected"), ("sub_agents", "selected"), ("api_key_auth", "run")];
pub(crate) const APP_TOOLS_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 354]), ("linux", "x64", [2, 1, 353]), ("win32", "x64", [2, 1, 353])];
pub(crate) const APP_TOOLS_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 354]), ("linux", "x64", [2, 1, 353]), ("win32", "x64", [2, 1, 353])];
pub(crate) const APP_TOOLS_MULTI_SERVER_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_MULTI_SERVER_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_SYSTEM_PROMPT_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_SYSTEM_PROMPT_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const MAX_ENV_NAMES: usize = 64;
pub(crate) const CHAT_REQUIRED: &[&str] = &["permissions"];
pub(crate) const CHAT_USER_REQUIRED: &[&str] = &["workspace_trusted", "approval_mode"];
pub(crate) const CLAUDE_CONTEXT_WINDOW_MINIMUM: i64 = 100000;
#[cfg(target_os = "macos")]
pub(crate) const MACOS_INSTALLER_ROUTES: &[&str] = &["claude", "codex"];
pub(crate) const CHECK_SETTINGS: &[(&str, &str)] = &[("provider", "null"), ("cwd", "null"), ("prompt", "{\"$present\": true}"), ("model", "null"), ("effort", "null"), ("permissions", "\"prompt_only\""), ("deadline_seconds", "120"), ("session", "\"ephemeral\""), ("resume_session_id", "null"), ("output_schema", "null"), ("reports", "null"), ("answer_deltas", "false"), ("approval_policy", "null"), ("approval_timeout_seconds", "null"), ("workspace_trusted", "false"), ("native_tools", "{\"$tuple\": []}"), ("artifact_dir", "null"), ("tags", "null"), ("max_turns", "null"), ("app_tools", "null"), ("system_prompt", "null"), ("max_used_percent", "null"), ("on_unavailable", "\"refuse\""), ("model_literal", "false"), ("auth", "\"subscription\"")];
pub(crate) const CHAT_SETTINGS: &[(&str, &str)] = &[("provider", "null"), ("cwd", "null"), ("model", "null"), ("effort", "null"), ("permissions", "\"user_cli\""), ("session", "\"persistent\""), ("resume_session_id", "null"), ("workspace_trusted", "false"), ("approval_mode", "\"ask\""), ("acknowledge_unrestricted", "false"), ("title", "null"), ("startup_timeout_seconds", "null"), ("turn_deadline_seconds", "null"), ("approval_timeout_seconds", "null"), ("idle_close_seconds", "null"), ("env_passthrough", "null"), ("trust_workspace", "null"), ("approval_policy", "null"), ("native_tools", "{\"$tuple\": []}"), ("app_tools", "null"), ("system_prompt", "null"), ("model_literal", "false"), ("sub_agents", "null"), ("context_window", "null")];
pub(crate) const ADMISSION_ROUTES: &[super::AdmissionRoute] = &[
    ("image_generation_with_images", "codex", "darwin", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("image_generation_with_images", "codex", "linux", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("image_generation_with_images", "codex", "win32", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("image_input", "claude", "darwin", "prompt_only", "ephemeral", "", Some([2, 1, 357])),
    ("image_input", "claude", "linux", "prompt_only", "ephemeral", "", Some([2, 1, 357])),
    ("image_input", "claude", "win32", "prompt_only", "ephemeral", "", Some([2, 1, 357])),
    ("image_input", "codex", "darwin", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("image_input", "codex", "linux", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("image_input", "codex", "win32", "prompt_only", "ephemeral", "", Some([0, 180, 0])),
    ("usage_headroom", "claude", "darwin", "prompt_only", "ephemeral", "session", None),
    ("usage_headroom", "claude", "darwin", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357])),
    ("usage_headroom", "claude", "linux", "prompt_only", "ephemeral", "session", Some([2, 1, 357])),
    ("usage_headroom", "claude", "linux", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357])),
    ("usage_headroom", "claude", "win32", "prompt_only", "ephemeral", "session", Some([2, 1, 357])),
    ("usage_headroom", "claude", "win32", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357])),
    ("usage_headroom", "codex", "darwin", "prompt_only", "ephemeral", "session", None),
    ("usage_headroom", "codex", "darwin", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0])),
    ("usage_headroom", "codex", "linux", "prompt_only", "ephemeral", "session", None),
    ("usage_headroom", "codex", "linux", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0])),
    ("usage_headroom", "codex", "win32", "prompt_only", "ephemeral", "session", None),
    ("usage_headroom", "codex", "win32", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0])),
    ("usage_headroom_with_images", "claude", "darwin", "prompt_only", "ephemeral", "", None),
    ("usage_headroom_with_images", "claude", "linux", "prompt_only", "ephemeral", "", None),
    ("usage_headroom_with_images", "claude", "win32", "prompt_only", "ephemeral", "", None),
];
pub(crate) const NATIVE_TOOLS: &[(&str, &[&str])] = &[("web_search", &["codex", "claude"]), ("web_fetch", &["claude"]), ("image_generation", &["codex"]), ("sub_agents", &["codex", "claude"]), ("codex_browser_use", &[]), ("codex_computer_use", &[]), ("codex_memories", &[]), ("codex_view_image", &[])];
pub(super) const NATIVE_TOOL_CANDIDATES: &[NativeToolRoute] = &[("web_search", "claude", "darwin", "run", "prompt_only", "ephemeral", None, false), ("web_search", "claude", "linux", "run", "prompt_only", "ephemeral", None, false), ("web_search", "claude", "win32", "run", "prompt_only", "ephemeral", None, false), ("web_search", "claude", "darwin", "run", "workspace_read", "ephemeral", None, false), ("image_generation", "codex", "darwin", "run", "prompt_only", "ephemeral", Some([0, 180, 0]), true), ("image_generation", "codex", "linux", "run", "prompt_only", "ephemeral", Some([0, 180, 0]), true), ("image_generation", "codex", "win32", "run", "prompt_only", "ephemeral", Some([0, 180, 0]), true)];
pub(super) const NATIVE_INVALID: &str = "native_tools must contain distinct registered tool names.";
pub(super) const NATIVE_CONFIGURED: &str = "native_tools is unavailable with permissions=\"user_cli\".";
pub(super) const NATIVE_RESUME: &str = "native_tools is unavailable when resuming a native session.";
pub(super) const NATIVE_UNMAPPED: &str = "The provider has no qualified mapping for this native tool.";
pub(super) const NATIVE_DEFERRED: &str = "This native tool is deferred pending reach and usage qualification.";
pub(super) const NATIVE_CODEX_SEARCH_UNAVAILABLE: &str = "Restricted Codex runs offer no web search: Codex's web tool also opens and clicks pages, a domain limit holds only for the search, its events are incomplete and Codex does not report which tools it offers.";
pub(super) const NATIVE_UNVERIFIED: &str = "This native tool or its requested combination is unavailable on this route.";
pub(crate) const NATIVE_REMEDY: &str = "Omit native_tools or use a worker with verified support for the requested tool and route.";
pub(super) const NATIVE_CONFIGURED_REMEDY: &str = "Omit native_tools for a configured run or interactive user_cli session.";
pub(super) const NATIVE_RESUME_REMEDY: &str = "Omit native_tools or start a fresh run.";
pub(super) const NATIVE_ARTIFACT_DIR: &str = "Provide a nonempty artifact_dir only when native_tools includes image_generation.";
pub(super) const NATIVE_INVALID_REMEDY: &str = "Pass a list of distinct registered tool names.";
pub(super) const NATIVE_ARTIFACT_REMEDY: &str = "Supply a destination with image_generation or omit artifact_dir.";
pub(crate) const NATIVE_WORKER: &str = "The core does not support native_tools. Upgrade the SDK and bundled core together.";
pub(crate) const AUTH_TIMEOUT_HINTS: &[(&str, &str, &str, bool)] = &[("codex", "device", "If the verification page reported an error, check that device code authorization is enabled in ChatGPT Settings > Security.", false), ("claude", "gui", "Run `claude auth login` once in a terminal on this host, then try again.", true)];
pub(crate) const AUTH_TIMEOUT_CODES: &[&str] = &["timeout"];
#[cfg(test)]
pub(crate) const AUTH_ERROR_CODES: &[&str] = &["auth_busy", "auth_check_failed", "auth_cleanup_unsafe", "auth_code_rejected", "auth_device_disabled", "auth_flow_failed", "auth_port_conflict", "auth_superseded", "auth_terminal_required", "cancelled", "cli_missing", "cli_too_old", "core_error", "invalid_request", "local_only_refused", "local_only_required", "permission_denied", "policy_invalid", "protocol_error", "provider_error", "subscription_required", "timeout", "unqualified_platform", "unsupported_setting"];
#[cfg(test)]
pub(crate) const INSTALL_ERROR_CODES: &[&str] = &["invalid_request", "cancelled", "timeout", "core_error", "installer_unavailable", "installer_busy", "installer_download_failed", "installer_execution_failed", "installer_verification_failed", "installer_no_change", "installer_selection_mismatch", "local_only_required", "local_only_refused", "policy_invalid"];
#[cfg(test)]
pub(crate) const INSTALL_REASONS: &[&str] = &["custom_executable", "unqualified_platform", "elevated_context", "missing_prerequisite", "unsafe_home", "prerequisite_check_failed", "package_managed_installation", "local_only"];
#[cfg(test)]
pub(crate) const UPDATE_ERROR_CODES: &[&str] = &["update_check_failed", "invalid_request", "cancelled", "timeout", "core_error", "cli_missing", "permission_denied", "provider_error", "installer_verification_failed", "installer_selection_mismatch", "installer_busy", "auth_busy", "installer_execution_failed", "installer_unavailable", "local_only_required", "local_only_refused", "policy_invalid"];
pub(crate) const AUTH_BROWSER_REDIRECTS: &[&str] = &["http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback", "http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback"];
pub(crate) const AUTH_BROWSER_PREFIX: &str = "https://auth.openai.com/oauth/authorize?";
pub(crate) const AUTH_BROWSER_KEY_PUNCTUATION: &str = "_";
pub(crate) const AUTH_BROWSER_VALUE_PUNCTUATION: &str = "-._~+";
pub(crate) const AUTH_BROWSER_REFUSED: &str = "#\\";
pub(crate) const AUTH_BROWSER_REFUSED_ESCAPED: &str = "%#\\";
pub(crate) const AUTH_BROWSER_MAX_LENGTH: usize = 4096;
pub(crate) const AUTH_DEVICE_URL: &str = "https://auth.openai.com/codex/device";
pub(crate) const AUTH_DEVICE_CODE_LENGTH: (usize, usize) = (4, 32);
pub(crate) const AUTH_DEVICE_CODE_PUNCTUATION: &str = "-";
pub(crate) const AUTH_CODE_PREFIXES: &[&str] = &["https://claude.ai/oauth/authorize?", "https://claude.com/cai/oauth/authorize?"];
pub(crate) const AUTH_CODE_REDIRECT_URIS: &[&str] = &["https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback"];
pub(crate) const AUTH_CODE_SHORT_QUERY: &str = "z-";
pub(crate) const AUTH_CODE_URL_MAX_LENGTH: usize = 4096;
pub(crate) const AUTH_CODE_LENGTH: (usize, usize) = (8, 2048);
pub(crate) const AUTH_CODE_PUNCTUATION: &str = "-._~#+/=";
pub(crate) const AUTH_CODE_PROMPT: &str = "Paste code here if prompted > ";
pub(crate) const AUTH_CODE_REJECTED_OUTPUT: &str = "That code wasn't accepted";
pub(crate) const INSTALL_CLAUDE_SETUP: &str = "https://code.claude.com/docs/en/setup";
pub(crate) const INSTALL_CLAUDE_UNIX: &str = "https://claude.ai/install.sh";
pub(crate) const INSTALL_CLAUDE_WINDOWS: &str = "https://claude.ai/install.cmd";
pub(crate) const INSTALL_CODEX_SETUP: &str = "https://developers.openai.com/codex/cli/";
pub(crate) const INSTALL_CODEX_UNIX: &str = "https://chatgpt.com/codex/install.sh";
pub(crate) const INSTALL_CODEX_WINDOWS: &str = "https://chatgpt.com/codex/install.ps1";
pub(crate) const POLICY_INVALID: &str = "Invalid approval_policy. Expected auto_approve or auto_deny.";
pub(crate) const POLICY_ELEVATED: &str = "Approval policies require ask, accept_edits or plan. Omit approval_policy to use elevated modes.";
pub(crate) const POLICY_UNAVAILABLE: &str = "Approval policies are unverified for this operation, provider, OS, mode and retention. Omit approval_policy and handle approvals with events() and reply().";
pub(crate) const POLICY_VALUES: &[&str] = &["auto_approve", "auto_deny"];
pub(crate) const POLICY_MODES: &[&str] = &["ask", "accept_edits", "plan"];
pub(crate) const POLICY_EVIDENCE: &[(&str, &str, &str, &str, &str, &str)] = &[("interactive", "claude", "darwin", "ask", "ephemeral", "auto_deny"), ("interactive", "claude", "linux", "ask", "ephemeral", "auto_deny"), ("interactive", "claude", "win32", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "darwin", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "linux", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "win32", "ask", "ephemeral", "auto_deny"), ("run", "claude", "darwin", "ask", "ephemeral", "auto_approve"), ("run", "claude", "darwin", "ask", "ephemeral", "auto_deny"), ("run", "claude", "linux", "ask", "ephemeral", "auto_approve"), ("run", "claude", "linux", "ask", "ephemeral", "auto_deny"), ("run", "claude", "win32", "ask", "ephemeral", "auto_approve"), ("run", "claude", "win32", "ask", "ephemeral", "auto_deny"), ("run", "codex", "darwin", "ask", "ephemeral", "auto_approve"), ("run", "codex", "darwin", "ask", "ephemeral", "auto_deny"), ("run", "codex", "linux", "ask", "ephemeral", "auto_approve"), ("run", "codex", "linux", "ask", "ephemeral", "auto_deny"), ("run", "codex", "win32", "ask", "ephemeral", "auto_approve"), ("run", "codex", "win32", "ask", "ephemeral", "auto_deny")];
pub(crate) const POLICY_DISABLED: &[(&str, &str, &str, &str, &str, &str, &str)] = &[];
pub(super) const PROVIDER_LABELS: &[(&str, &str)] = &[("claude", "Claude"), ("codex", "Codex")];
pub(super) const OS_LABELS: &[(&str, &str)] = &[("darwin", "macOS"), ("linux", "Linux"), ("win32", "Windows")];
pub(super) const PERMISSIONS_LABELS: &[(&str, &str)] = &[("prompt_only", "prompt_only"), ("workspace_read", "workspace_read"), ("user_cli", "user_cli")];
pub(super) const RETENTION_LABELS: &[(&str, &str)] = &[("ephemeral", "fresh ephemeral"), ("persistent", "fresh persistent"), ("resume", "persistent resume")];
pub(super) const FEATURES: &[Feature] = &[
    Feature {
        name: "output_schema",
        label: "structured output (output_schema)",
        subject: "structured output (output_schema)",
        keep: "keep output_schema",
        omit: "omit output_schema",
        future: &[],
    },
    Feature {
        name: "reports",
        label: "task reports (reports)",
        subject: "task reporting (reports)",
        keep: "keep reports",
        omit: "omit reports",
        future: &[],
    },
    Feature {
        name: "answer_deltas",
        label: "live answer deltas (answer_deltas=True)",
        subject: "live answer streaming (answer_deltas=True)",
        keep: "answer_deltas=True",
        omit: "answer_deltas=False",
        future: &[("codex", "Requires a Codex build and worker advertising run_user_cli_answer_deltas for user_cli and fresh ephemeral. Only after approving the workspace and CLI setup, use permissions=\"user_cli\", workspace_trusted=True, session=\"ephemeral\", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, omit approval_policy, omit approval_timeout_seconds for live answer deltas (answer_deltas=True).")],
    },
];
pub(super) const RULES: &[Rule] = &[
    // configured_features
    Rule {
        provider: &[],
        os: &[],
        permissions: &["user_cli"],
        retention: &[],
        features: &["output_schema", "reports"],
        min_features: 0,
        fallback: false,
        code: "unsupported_setting",
        reason: "{provider} {features} require clean permissions in this build. Configured runs support ordinary text and separately verified native answer deltas.",
    },
    // combined
    Rule {
        provider: &[],
        os: &[],
        permissions: &[],
        retention: &[],
        features: &[],
        min_features: 2,
        fallback: false,
        code: "unsupported_setting",
        reason: "{provider} cannot combine {features} in one run.",
    },
    // codex_answer_deltas
    Rule {
        provider: &["codex"],
        os: &[],
        permissions: &["workspace_read"],
        retention: &[],
        features: &["answer_deltas"],
        min_features: 0,
        fallback: false,
        code: "unsupported_setting",
        reason: "Codex live answer deltas (answer_deltas=True) are unavailable with permissions=\"{permissions}\". A restricted Codex run streams on a thread without a shell tool, which Codex needs to read the workspace.",
    },
    // codex_reports_retention
    Rule {
        provider: &["codex"],
        os: &[],
        permissions: &[],
        retention: &["persistent", "resume"],
        features: &["reports"],
        min_features: 0,
        fallback: false,
        code: "unsupported_setting",
        reason: "Codex task reports (reports) require fresh ephemeral exec instructions.",
    },
    // workspace_read_os
    Rule {
        provider: &[],
        os: &["linux", "win32"],
        permissions: &["workspace_read"],
        retention: &[],
        features: &[],
        min_features: 0,
        fallback: false,
        code: "unsupported_setting",
        reason: "{provider} {features} cannot use permissions=\"workspace_read\" on {os}. Workspace reads require macOS.",
    },
    // unverified
    Rule {
        provider: &[],
        os: &[],
        permissions: &[],
        retention: &[],
        features: &[],
        min_features: 0,
        fallback: true,
        code: "unsupported_setting",
        reason: "{provider} {subject} is unverified for permissions=\"{permissions}\" with {retention} on {os} in this build.",
    },
];
pub(super) const SELECTOR_DOMAINS: &[(&str, &str)] = &[("permissions", "prompt_only, workspace_read or user_cli"), ("session", "ephemeral or persistent"), ("resume_session_id", "a lowercase UUID"), ("answer_deltas", "a boolean")];
pub(super) const VALIDATION_MESSAGES: &[(&str, &str)] = &[("deadline", "The deadline must be a finite number of seconds above zero."), ("selector", "Invalid {parameter}. Expected {domain}."), ("retention_pair", "resume_session_id requires session=\"persistent\". Remove resume_session_id to start fresh.")];
pub(super) const FALLBACK_PERMISSIONS: &str = "prompt_only";
pub(super) const RETENTION: &str = "ephemeral";
pub(super) const SETTINGS: &[&str] = &["permissions=\"{permissions}\"", "workspace_trusted=False", "session=\"ephemeral\"", "omit resume_session_id"];
pub(super) const ALTERNATIVE: &str = "For {feature}, use {settings}, omit approval_policy, omit approval_timeout_seconds.";
pub(super) const MISSING_BUILD: &str = "Requires a {provider} build and worker advertising {capability} for {permissions} and {retention}.";
pub(crate) const RUN_USAGE_FEATURES: &[&str] = &["run_usage", "live_usage"];
pub(crate) const EVIDENCE: &[Route] = &[
    ("output_schema", "claude", "darwin", "prompt_only", "ephemeral"),
    ("output_schema", "claude", "darwin", "prompt_only", "persistent"),
    ("output_schema", "claude", "darwin", "prompt_only", "resume"),
    ("output_schema", "claude", "linux", "prompt_only", "ephemeral"),
    ("output_schema", "claude", "linux", "prompt_only", "persistent"),
    ("output_schema", "claude", "linux", "prompt_only", "resume"),
    ("output_schema", "claude", "win32", "prompt_only", "ephemeral"),
    ("output_schema", "claude", "win32", "prompt_only", "persistent"),
    ("output_schema", "claude", "win32", "prompt_only", "resume"),
    ("output_schema", "codex", "darwin", "prompt_only", "ephemeral"),
    ("output_schema", "codex", "darwin", "prompt_only", "persistent"),
    ("output_schema", "codex", "darwin", "prompt_only", "resume"),
    ("output_schema", "codex", "linux", "prompt_only", "ephemeral"),
    ("output_schema", "codex", "linux", "prompt_only", "persistent"),
    ("output_schema", "codex", "linux", "prompt_only", "resume"),
    ("output_schema", "codex", "win32", "prompt_only", "ephemeral"),
    ("output_schema", "codex", "win32", "prompt_only", "persistent"),
    ("output_schema", "codex", "win32", "prompt_only", "resume"),
    ("reports", "claude", "darwin", "prompt_only", "ephemeral"),
    ("reports", "claude", "darwin", "prompt_only", "persistent"),
    ("reports", "claude", "darwin", "prompt_only", "resume"),
    ("reports", "codex", "darwin", "prompt_only", "ephemeral"),
    ("reports", "codex", "linux", "prompt_only", "ephemeral"),
    ("reports", "codex", "win32", "prompt_only", "ephemeral"),
    ("answer_deltas", "claude", "darwin", "prompt_only", "ephemeral"),
    ("answer_deltas", "claude", "darwin", "prompt_only", "persistent"),
    ("answer_deltas", "claude", "darwin", "prompt_only", "resume"),
    ("answer_deltas", "claude", "darwin", "workspace_read", "ephemeral"),
    ("answer_deltas", "claude", "darwin", "workspace_read", "persistent"),
    ("answer_deltas", "claude", "darwin", "workspace_read", "resume"),
    ("answer_deltas", "claude", "darwin", "user_cli", "ephemeral"),
    ("answer_deltas", "claude", "linux", "prompt_only", "ephemeral"),
    ("answer_deltas", "claude", "linux", "prompt_only", "persistent"),
    ("answer_deltas", "claude", "linux", "prompt_only", "resume"),
    ("answer_deltas", "claude", "linux", "user_cli", "ephemeral"),
    ("answer_deltas", "claude", "win32", "prompt_only", "ephemeral"),
    ("answer_deltas", "claude", "win32", "prompt_only", "persistent"),
    ("answer_deltas", "claude", "win32", "prompt_only", "resume"),
    ("answer_deltas", "claude", "win32", "user_cli", "ephemeral"),
    ("answer_deltas", "codex", "darwin", "prompt_only", "ephemeral"),
    ("answer_deltas", "codex", "darwin", "prompt_only", "persistent"),
    ("answer_deltas", "codex", "darwin", "prompt_only", "resume"),
    ("answer_deltas", "codex", "darwin", "user_cli", "ephemeral"),
    ("answer_deltas", "codex", "linux", "prompt_only", "ephemeral"),
    ("answer_deltas", "codex", "linux", "prompt_only", "persistent"),
    ("answer_deltas", "codex", "linux", "prompt_only", "resume"),
    ("answer_deltas", "codex", "linux", "user_cli", "ephemeral"),
    ("answer_deltas", "codex", "win32", "user_cli", "ephemeral"),
    ("run_user_cli", "claude", "darwin", "user_cli", "ephemeral"),
    ("run_user_cli", "claude", "linux", "user_cli", "ephemeral"),
    ("run_user_cli", "claude", "win32", "user_cli", "ephemeral"),
    ("run_user_cli", "codex", "darwin", "user_cli", "ephemeral"),
    ("run_user_cli", "codex", "linux", "user_cli", "ephemeral"),
    ("run_user_cli", "codex", "win32", "user_cli", "ephemeral"),
    ("run_usage", "claude", "darwin", "prompt_only", "ephemeral"),
    ("run_usage", "claude", "darwin", "prompt_only", "persistent"),
    ("run_usage", "claude", "darwin", "prompt_only", "resume"),
    ("run_usage", "claude", "darwin", "workspace_read", "ephemeral"),
    ("run_usage", "claude", "darwin", "user_cli", "ephemeral"),
    ("run_usage", "claude", "linux", "prompt_only", "ephemeral"),
    ("run_usage", "claude", "linux", "prompt_only", "persistent"),
    ("run_usage", "claude", "linux", "prompt_only", "resume"),
    ("run_usage", "claude", "linux", "user_cli", "ephemeral"),
    ("run_usage", "claude", "win32", "prompt_only", "ephemeral"),
    ("run_usage", "claude", "win32", "prompt_only", "persistent"),
    ("run_usage", "claude", "win32", "prompt_only", "resume"),
    ("run_usage", "claude", "win32", "user_cli", "ephemeral"),
    ("run_usage", "codex", "darwin", "prompt_only", "ephemeral"),
    ("run_usage", "codex", "darwin", "prompt_only", "persistent"),
    ("run_usage", "codex", "linux", "prompt_only", "ephemeral"),
    ("run_usage", "codex", "linux", "prompt_only", "persistent"),
    ("run_usage", "codex", "win32", "prompt_only", "ephemeral"),
    ("run_usage", "codex", "win32", "prompt_only", "persistent"),
    ("live_usage", "codex", "darwin", "user_cli", "ephemeral"),
    ("live_usage", "codex", "linux", "user_cli", "ephemeral"),
    ("live_usage", "codex", "win32", "user_cli", "ephemeral"),
    ("max_turns", "claude", "darwin", "workspace_read", "ephemeral"),
];
