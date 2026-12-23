//! Generated from protocol/schema/run.schema.json and protocol/run-evidence.json.
//! Do not edit. Regenerate with `python scripts/gen_protocol_tables.py write`.

use super::{Feature, NativeToolRoute, Rule, Route};

pub(crate) const EVENT_WINDOW_FRAMES: usize = 512;
pub(crate) const EVENT_WINDOW_BYTES: usize = 34603008;
pub(crate) const RECEIPT_BYTES: usize = 2048;
pub(crate) const RECEIPT_FRAMES: usize = 16385;
pub(crate) const TITLE_PERMITS: usize = 256;
pub(crate) const AUTH_PLANS: &[&str] = &["free", "go", "plus", "pro", "max", "ultra", "prolite", "promax", "team", "self_serve_business_prolite", "self_serve_business_usage_based", "business", "ent26", "hc_consumption", "law", "finserv", "enterprise_cbp_automation", "enterprise_cbp_usage_based", "enterprise", "edu", "edu_plus", "edu_pro", "sci", "sci_plus", "unknown"];
pub(crate) const PERSISTENT_SESSION_COMMANDS: &[&str] = &["set_mode", "set_title"];
pub(crate) const APP_SERVER_RESERVED_NAMES: &[&str] = &["workspace", "claude-in-chrome", "computer-use", "widgets"];
pub(crate) const CONFIGURED_POLICY_ROUTE: &str = "Run approval policies require permissions=\"user_cli\", workspace_trusted=True, session=\"ephemeral\".";
pub(crate) const CONFIGURED_UNAVAILABLE: &str = "Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions=\"user_cli\", workspace_trusted=True, session=\"ephemeral\".";
pub(crate) const CONFIGURED_CONSENT: &str = "Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.";
pub(crate) const CONFIGURED_SHAPE: &str = "Configured runs require session=\"ephemeral\", omit resume_session_id, output_schema and reports. Request answer_deltas=True only on a worker with verified configured delta support.";
pub(crate) const CONFIGURED_TIMEOUT: &str = "Invalid approval_timeout_seconds. Expected a finite number of seconds above zero within ten years.";
pub(crate) const APP_TOOLS_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 354]), ("linux", "x64", [2, 1, 353]), ("win32", "x64", [2, 1, 353])];
pub(crate) const APP_TOOLS_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 354]), ("linux", "x64", [2, 1, 353]), ("win32", "x64", [2, 1, 353])];
pub(crate) const APP_TOOLS_MULTI_SERVER_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_MULTI_SERVER_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_SYSTEM_PROMPT_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
pub(crate) const APP_TOOLS_SYSTEM_PROMPT_SESSION_ROUTES: &[(&str, &str, [u32; 3])] = &[("darwin", "arm64", [2, 1, 357]), ("linux", "x64", [2, 1, 357]), ("win32", "x64", [2, 1, 357])];
#[cfg(target_os = "macos")]
pub(crate) const MACOS_INSTALLER_ROUTES: &[&str] = &["claude", "codex"];
pub(crate) const ADMISSION_ROUTES: &[super::AdmissionRoute] = &[
    ("image_input", "claude", "darwin", "prompt_only", "ephemeral", "", Some([2, 1, 357]), Some("claude-haiku-5-5")),
    ("image_input", "claude", "linux", "prompt_only", "ephemeral", "", Some([2, 1, 357]), Some("claude-haiku-5-5")),
    ("image_input", "claude", "win32", "prompt_only", "ephemeral", "", Some([2, 1, 357]), Some("claude-haiku-5-5")),
    ("image_input", "codex", "darwin", "prompt_only", "ephemeral", "", Some([0, 180, 0]), None),
    ("image_input", "codex", "linux", "prompt_only", "ephemeral", "", Some([0, 180, 0]), None),
    ("image_input", "codex", "win32", "prompt_only", "ephemeral", "", Some([0, 180, 0]), None),
    ("usage_headroom", "claude", "darwin", "prompt_only", "ephemeral", "session", None, None),
    ("usage_headroom", "claude", "darwin", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357]), None),
    ("usage_headroom", "claude", "linux", "prompt_only", "ephemeral", "session", Some([2, 1, 357]), None),
    ("usage_headroom", "claude", "linux", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357]), None),
    ("usage_headroom", "claude", "win32", "prompt_only", "ephemeral", "session", Some([2, 1, 357]), None),
    ("usage_headroom", "claude", "win32", "prompt_only", "ephemeral", "weekly", Some([2, 1, 357]), None),
    ("usage_headroom", "codex", "darwin", "prompt_only", "ephemeral", "session", None, None),
    ("usage_headroom", "codex", "darwin", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0]), None),
    ("usage_headroom", "codex", "linux", "prompt_only", "ephemeral", "session", None, None),
    ("usage_headroom", "codex", "linux", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0]), None),
    ("usage_headroom", "codex", "win32", "prompt_only", "ephemeral", "session", None, None),
    ("usage_headroom", "codex", "win32", "prompt_only", "ephemeral", "weekly", Some([0, 180, 0]), None),
    ("usage_headroom_with_images", "claude", "darwin", "prompt_only", "ephemeral", "", None, None),
    ("usage_headroom_with_images", "claude", "linux", "prompt_only", "ephemeral", "", None, None),
    ("usage_headroom_with_images", "claude", "win32", "prompt_only", "ephemeral", "", None, None),
];
pub(super) const NATIVE_TOOLS: &[(&str, &[&str])] = &[("web_search", &["codex", "claude"]), ("web_fetch", &["claude"]), ("image_generation", &["codex"]), ("sub_agents", &["codex", "claude"]), ("codex_browser_use", &[]), ("codex_computer_use", &[]), ("codex_memories", &[]), ("codex_view_image", &[])];
pub(super) const NATIVE_TOOL_CANDIDATES: &[NativeToolRoute] = &[("web_search", "claude", "darwin", "run", "prompt_only", "ephemeral"), ("web_search", "claude", "linux", "run", "prompt_only", "ephemeral"), ("web_search", "claude", "win32", "run", "prompt_only", "ephemeral"), ("web_search", "claude", "darwin", "run", "workspace_read", "ephemeral")];
pub(super) const NATIVE_INVALID: &str = "native_tools must contain distinct registered tool names.";
pub(super) const NATIVE_CONFIGURED: &str = "native_tools is unavailable with permissions=\"user_cli\".";
pub(super) const NATIVE_RESUME: &str = "native_tools is unavailable when resuming a native session.";
pub(super) const NATIVE_UNMAPPED: &str = "The provider has no qualified mapping for this native tool.";
pub(super) const NATIVE_DEFERRED: &str = "This native tool is deferred pending reach and usage qualification.";
pub(super) const NATIVE_CODEX_SEARCH_UNAVAILABLE: &str = "Restricted Codex web search requires a way to verify that the local exec tool is absent.";
pub(super) const NATIVE_UNVERIFIED: &str = "This native tool or its requested combination is unavailable on this route.";
pub(super) const NATIVE_REMEDY: &str = "Omit native_tools or use a worker with verified support for the requested tool and route.";
pub(super) const NATIVE_CONFIGURED_REMEDY: &str = "Omit native_tools for a configured run or interactive user_cli session.";
pub(super) const NATIVE_RESUME_REMEDY: &str = "Omit native_tools or start a fresh run.";
pub(super) const NATIVE_ARTIFACT_DIR: &str = "Provide a nonempty artifact_dir only when native_tools includes image_generation.";
pub(super) const NATIVE_INVALID_REMEDY: &str = "Pass a list of distinct registered tool names.";
pub(super) const NATIVE_ARTIFACT_REMEDY: &str = "Supply a destination with image_generation or omit artifact_dir.";
pub(crate) const POLICY_INVALID: &str = "Invalid approval_policy. Expected auto_approve or auto_deny.";
pub(crate) const POLICY_ELEVATED: &str = "Approval policies require ask, accept_edits or plan. Omit approval_policy to use elevated modes.";
pub(crate) const POLICY_UNAVAILABLE: &str = "Approval policies are unverified for this operation, provider, OS, mode and retention. Omit approval_policy and handle approvals with events() and reply().";
pub(crate) const POLICY_VALUES: &[&str] = &["auto_approve", "auto_deny"];
pub(crate) const POLICY_MODES: &[&str] = &["ask", "accept_edits", "plan"];
pub(crate) const POLICY_EVIDENCE: &[(&str, &str, &str, &str, &str, &str)] = &[("interactive", "claude", "darwin", "ask", "ephemeral", "auto_deny"), ("interactive", "claude", "linux", "ask", "ephemeral", "auto_deny"), ("interactive", "claude", "win32", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "darwin", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "linux", "ask", "ephemeral", "auto_deny"), ("interactive", "codex", "win32", "ask", "ephemeral", "auto_deny"), ("run", "claude", "darwin", "ask", "ephemeral", "auto_approve"), ("run", "claude", "darwin", "ask", "ephemeral", "auto_deny"), ("run", "claude", "linux", "ask", "ephemeral", "auto_approve"), ("run", "claude", "linux", "ask", "ephemeral", "auto_deny"), ("run", "claude", "win32", "ask", "ephemeral", "auto_approve"), ("run", "claude", "win32", "ask", "ephemeral", "auto_deny"), ("run", "codex", "darwin", "ask", "ephemeral", "auto_deny"), ("run", "codex", "linux", "ask", "ephemeral", "auto_deny"), ("run", "codex", "win32", "ask", "ephemeral", "auto_deny")];
pub(crate) const POLICY_DISABLED: &[(&str, &str, &str, &str, &str, &str, &str)] = &[("run", "codex", "darwin", "ask", "ephemeral", "auto_approve", "auto_approve is unavailable for configured Codex runs on macOS: file-change scope qualification incomplete. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy=\"auto_deny\" on a qualified worker."), ("run", "codex", "linux", "ask", "ephemeral", "auto_approve", "auto_approve is unavailable for configured Codex runs on Linux: file-change scope qualification incomplete. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy=\"auto_deny\" on a qualified worker."), ("run", "codex", "win32", "ask", "ephemeral", "auto_approve", "auto_approve is unavailable for configured Codex runs on Windows: file-change scope qualification incomplete. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy=\"auto_deny\" on a qualified worker.")];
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
        permissions: &["prompt_only", "workspace_read"],
        retention: &[],
        features: &["answer_deltas"],
        min_features: 0,
        fallback: false,
        code: "unsupported_setting",
        reason: "Codex live answer deltas (answer_deltas=True) are unavailable with permissions=\"{permissions}\". Isolated exec sends snapshots. Codex CLI 0.177.4 App Server lacks the isolation switches.",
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
pub(super) const RUN_USAGE_FEATURES: &[&str] = &["run_usage", "live_usage"];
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
    ("answer_deltas", "codex", "darwin", "user_cli", "ephemeral"),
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
