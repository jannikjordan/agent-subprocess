//! Wire protocol v1: frame reading and validation, and the bounded writer.
//!
//! The stdin reader and the stdout writer run on their own threads, so
//! cancellation, deadlines and cleanup never wait on a stalled pipe.
//!
//! The parts live beside this module. It holds the protocol's constants and
//! the names the rest of the core imports.

use crate::run::run_usage::RUN_USAGE;

pub(crate) use super::events::{RunEvent, RunResult};
pub use super::events::failed_result;
pub(crate) use super::fields::{
    ModelSelection, deadline, executable, is_wire_id, string_if_present,
};
pub(crate) use super::frames::{REMOVED_ATTESTATION, local_status_answer, model_choice};
pub use super::frames::{Inbound, InventoryFrame, RunFrame, RunIdentity, SignInCode};
#[cfg(test)]
pub(crate) use super::frames::StatusFrame;
pub use super::frames::parse_frame;
pub(crate) use super::queue::{SessionCapacity, droppable_kind};
pub use super::reader::spawn_reader;
#[cfg(test)]
pub(crate) use super::reader::read_frames;
#[cfg(test)]
pub use super::reader::read_line;
pub use super::writer::Writer;
pub(crate) use super::writer::validate_event_window;

pub const PROTOCOL: u32 = 1;
/// The opt-in request features this core implements on the wire, sent in
/// `hello`. An SDK sends an opt-in field only when its feature is listed.
pub const FEATURES: &[&str] = &[
    "auth",
    "claude_gui_auth",
    "claude_code_sign_in",
    "account_identity",
    "operation_facts_v1",
    "install_cli",
    "cli_update",
    "cli_version_check",
    "windows_install",
    "run_user_cli",
    RUN_USAGE,
    crate::run::run_usage::TURN_USAGE,
    crate::rules::turn_limit::FEATURE,
    crate::rules::usage_headroom::FEATURE,
    crate::run::image_input::FEATURE,
    "session",
    "interactive",
    "interactive_event_credit",
    "interactive_permission_modes",
    "interactive_ephemeral",
    "interactive_app_tools",
    "agent_approvals",
    "provider_turns",
    crate::rules::sub_agents::FEATURE,
    crate::providers::context::FEATURE,
    crate::providers::compaction::FEATURE,
    crate::providers::claude_session::app_tools::MULTI_SERVER,
    crate::providers::claude_session::app_tools::SYSTEM_PROMPT,
    crate::rules::evidence::OUTPUT_SCHEMA,
    crate::rules::evidence::REPORTS,
    crate::rules::evidence::ANSWER_DELTAS,
    "workspace_trust",
    "approval_policy",
    "native_tools",
    "image_generation",
    "tool_inventory",
    "app_tools",
    crate::account::auth::AUTH_SOURCE,
    crate::rules::model_catalog::FEATURE,
    crate::rules::model_catalog::ALIASES,
    crate::rules::model_catalog::NAMES,
    crate::rules::model_catalog::CHAT_NAMES,
    crate::rules::check::FEATURE,
    crate::session::approval::POLICY_DECISION,
    crate::rules::status::FEATURE,
    #[cfg(debug_assertions)]
    "x_test_interactive",
    #[cfg(debug_assertions)]
    "x_test_interactive_control",
    // Optional: no SDK requires them, only a client or run that sets their options.
    "local_only",
    crate::rules::api_key::FEATURE,
    crate::rules::compact::FEATURE,
    crate::run::self_test::FEATURE_NAME,
    crate::chats::FEATURE,
];
/// Largest SDK frame, newline included.
pub const MAX_SDK_FRAME: usize = 8 * 1024 * 1024;
/// Largest core frame, newline included.
pub const MAX_CORE_FRAME: usize = 32 * 1024 * 1024;
/// Live frames the writer holds before it starts dropping.
pub const WRITER_QUEUE: usize = 256;

#[cfg(test)]
mod tests;
