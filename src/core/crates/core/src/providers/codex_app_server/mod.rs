//! Codex App Server transport and interactive session adapter.

use super::CODEX_ROUTING_CONFIG;
use super::{CODEX_COMMON_CONFIG, Launch, codex_app_server_stdio, config_path};
use crate::base::failure::Failure;
use crate::system::platform;
use serde_json::{Value, json};
use std::path::Path;

mod adapter;
mod answer;
mod approvals;
pub(crate) mod chats;
pub(crate) mod closed_check;
mod events;
mod file_scope;
pub(crate) mod held;
pub(crate) mod image_generation;
pub(crate) mod images;
pub(crate) mod local_only;
mod path_uri;
pub(crate) mod proof;
mod reviews;
#[allow(
    dead_code,
    reason = "The transport retains wire fields and reply methods for approval handlers."
)]
pub(crate) mod rpc;
mod store;
pub(crate) mod trust;
pub(crate) use adapter::prepare;
pub(crate) use adapter::prepare_configured;

const SETTINGS_UPDATED: &str = "thread/settings/updated";

/// Run the App Server over stdio with the common launch overrides.
pub(crate) fn launch() -> Launch {
    let args = CODEX_COMMON_CONFIG
        .into_iter()
        .flat_map(|setting| ["-c".to_owned(), setting.to_owned()]);
    codex_app_server_stdio(args)
}

/// Configured runs load ordinary sources, so they add only the stage-A qualified
/// pins for Codex 0.178.0: `--strict-config`, routing, telemetry and capability
/// controls. `-c` is deprecated on App Server, so `compat` requires that floor.
pub(crate) fn configured_launch() -> Launch {
    let pins = CODEX_ROUTING_CONFIG
        .into_iter()
        .chain(CODEX_COMMON_CONFIG)
        .chain([
            "features.remote_control=false",
            "features.api_key_model_discovery=false",
            "features.fast_mode=false",
            "features.ultrafast_mode=false",
        ])
        .flat_map(|setting| ["-c".to_owned(), setting.to_owned()]);
    codex_app_server_stdio(std::iter::once("--strict-config".to_owned()).chain(pins))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sandbox {
    WorkspaceWrite,
    ReadOnly,
    FullAccess,
}

impl Sandbox {
    fn request_name(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
            Self::FullAccess => "danger-full-access",
        }
    }

    fn result_name(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspaceWrite",
            Self::ReadOnly => "readOnly",
            Self::FullAccess => "dangerFullAccess",
        }
    }

    fn attests(self, policy: &Value, cwd: &Path) -> bool {
        let Some(fields) = policy.as_object() else {
            return false;
        };
        if policy["type"].as_str() != Some(self.result_name())
            || (self == Self::WorkspaceWrite
                && policy["excludeTmpdirEnvVar"].as_bool() != Some(true))
        {
            return false;
        }
        if self == Self::FullAccess {
            return fields.len() == 1;
        }
        // Codex grants implicit workspace writes and may include fixed /tmp.
        // Requiring the TMPDIR exclusion keeps environment paths out of that policy.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/protocol/src/permissions.rs#L819-L839
        fields.iter().all(|(key, value)| match key.as_str() {
            "type" => true,
            "networkAccess" => value.as_bool() == Some(false),
            "writableRoots" => value.as_array().is_some_and(|roots| {
                roots
                    .iter()
                    .all(|root| self == Self::WorkspaceWrite && matches_cwd(root, cwd))
            }),
            "excludeTmpdirEnvVar" => self == Self::WorkspaceWrite,
            "excludeSlashTmp" => self == Self::WorkspaceWrite && value.is_boolean(),
            _ => false,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionMode {
    Ask,
    Plan,
    AutoReview,
    FullAccess,
}

impl PermissionMode {
    const ELEVATED: &[&str] = &["auto_review", "full_access"];

    fn parse(mode: &str) -> Result<Self, Failure> {
        match mode {
            "ask" | "accept_edits" => Ok(Self::Ask),
            "plan" => Ok(Self::Plan),
            "auto_review" => Ok(Self::AutoReview),
            "full_access" => Ok(Self::FullAccess),
            _ => Err(Failure::unsupported("Unsupported Codex approval mode.")),
        }
    }

    fn policy(self) -> (&'static str, &'static str, Sandbox) {
        match self {
            Self::Ask => ("on-request", "user", Sandbox::WorkspaceWrite),
            Self::Plan => ("on-request", "user", Sandbox::ReadOnly),
            Self::AutoReview => ("on-request", "auto_review", Sandbox::WorkspaceWrite),
            Self::FullAccess => ("never", "user", Sandbox::FullAccess),
        }
    }
}

fn matches_cwd(value: &Value, cwd: &Path) -> bool {
    value
        .as_str()
        .is_some_and(|reported| platform::simplify(reported.into()) == cwd)
}

fn matches_roots(value: &Value, cwd: &Path) -> bool {
    matches!(value.as_array().map(Vec::as_slice), Some([root]) if matches_cwd(root, cwd))
}

/// Managed profile requirements take precedence over a request's legacy sandbox.
fn attest_requirements(result: &Value) -> Result<(), AttestationRefusal> {
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/mod.rs#L5136-L5144
    match result.get("requirements") {
        Some(Value::Null) => Ok(()),
        Some(Value::Object(fields))
            if ["allowedPermissionProfiles", "defaultPermissions"]
                .iter()
                .all(|key| fields.get(*key).is_none_or(Value::is_null)) =>
        {
            Ok(())
        }
        _ => Err(AttestationRefusal::Profile),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AttestationRefusal {
    ApprovalPolicy,
    ApprovalsReviewer,
    Sandbox,
    EffectiveCwd,
    ThreadCwd,
    Roots,
    Profile,
    Locality,
    ActionApproval,
    ModelProvider,
    ServiceTier,
    InstructionSources,
}

impl AttestationRefusal {
    /// Return the public failure without echoing provider paths or settings.
    pub(crate) fn failure(self) -> Failure {
        let (code, message) = match self {
            Self::ApprovalPolicy => (
                "unsupported_setting",
                "Codex returned a different approval policy.",
            ),
            Self::ApprovalsReviewer => (
                "unsupported_setting",
                "Codex returned a different approvals reviewer.",
            ),
            Self::Sandbox => (
                "unsupported_setting",
                "Codex returned a sandbox outside the requested settings.",
            ),
            Self::EffectiveCwd => (
                "unsupported_setting",
                "Codex returned a different effective working directory.",
            ),
            Self::ThreadCwd => (
                "permission_denied",
                "The Codex thread belongs to a different working directory.",
            ),
            Self::Roots => (
                "unsupported_setting",
                "Codex returned different effective workspace roots.",
            ),
            Self::Profile => (
                "unsupported_setting",
                "Codex did not attest legacy sandbox permissions.",
            ),
            Self::Locality => (
                "unsupported_setting",
                "Codex did not attest one local workspace environment.",
            ),
            Self::ActionApproval => (
                "unsupported_setting",
                "Codex requested an action approval in full access mode.",
            ),
            Self::ModelProvider => (
                "subscription_required",
                "Codex selected a model provider other than the subscription route.",
            ),
            Self::ServiceTier => (
                "unsupported_setting",
                "Codex selected a service tier the caller did not request.",
            ),
            Self::InstructionSources => (
                "protocol_error",
                "Codex returned invalid instruction sources.",
            ),
        };
        Failure::new(code, message)
    }
}

/// The expected settings come from the same data used to open the thread.
struct ThreadSettings {
    cwd: String,
    mode: PermissionMode,
    resume_id: Option<String>,
    configured: bool,
    /// The context window the app set; none leaves it to the CLI.
    window: Option<u64>,
}

impl ThreadSettings {
    /// Bind the sandbox to the canonical working directory selected by the core.
    pub(crate) fn new(
        canonical_cwd: &Path,
        mode: PermissionMode,
        resume_id: Option<&str>,
    ) -> Result<Self, Failure> {
        Ok(Self {
            cwd: config_path(canonical_cwd)?.to_owned(),
            mode,
            resume_id: resume_id.map(str::to_owned),
            configured: false,
            window: None,
        })
    }

    /// A fresh read-only thread with user review and no plan collaboration mode.
    pub(crate) fn configured(canonical_cwd: &Path) -> Result<Self, Failure> {
        Ok(Self {
            configured: true,
            ..Self::new(canonical_cwd, PermissionMode::Plan, None)?
        })
    }

    /// Build a persistent thread start or resume request.
    pub(crate) fn request(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> (&'static str, Value) {
        let (policy, reviewer, sandbox) = self.mode.policy();
        let mut params = json!({
            "approvalPolicy": policy,
            "approvalsReviewer": reviewer,
            "cwd": self.cwd,
            "runtimeWorkspaceRoots": [self.cwd],
            "sandbox": sandbox.request_name(),
        });
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort {
            params["config"]["model_reasoning_effort"] = json!(effort);
        }
        if let Some(window) = self.window {
            params["config"]["model_context_window"] = json!(window);
        }
        if sandbox == Sandbox::WorkspaceWrite {
            // Override the single setting so Codex preserves other restrictions.
            params["config"]["sandbox_workspace_write.exclude_tmpdir_env_var"] = json!(true);
        }
        if let Some(id) = &self.resume_id {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            ("thread/resume", params)
        } else {
            ("thread/start", params)
        }
    }

    /// Attest effective settings and the thread's captured workspace before a prompt.
    pub(crate) fn attest(&self, result: &Value) -> Result<(), AttestationRefusal> {
        let cwd = Path::new(&self.cwd);
        let captured_cwd_matches = matches_cwd(&result["thread"]["cwd"], cwd);
        if self.resume_id.is_some() && !captured_cwd_matches {
            return Err(AttestationRefusal::ThreadCwd);
        }
        if !captured_cwd_matches {
            return Err(AttestationRefusal::EffectiveCwd);
        }
        self.attest_policy(result, "sandbox")?;
        if !matches_roots(&result["runtimeWorkspaceRoots"], cwd) {
            return Err(AttestationRefusal::Roots);
        }
        if self.configured {
            Self::attest_configured(result)?;
        }
        Ok(())
    }

    /// Verify the subscription provider, native tier shape and instruction sources.
    /// Preferences do not change the provider/account route. Sources stay private.
    fn attest_configured(result: &Value) -> Result<(), AttestationRefusal> {
        if !openai_route(result) {
            return Err(AttestationRefusal::ModelProvider);
        }
        if !result.get("serviceTier").is_some_and(|v| {
            v.is_null()
                || v.as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 128 && super::is_token(s))
        }) {
            return Err(AttestationRefusal::ServiceTier);
        }
        let sources = result["instructionSources"].as_array();
        if !sources.is_some_and(|sources| {
            sources.len() <= 256
                && sources
                    .iter()
                    .all(|source| source.as_str().is_some_and(|path| !path.is_empty()))
        }) {
            return Err(AttestationRefusal::InstructionSources);
        }
        Ok(())
    }

    fn attest_policy(
        &self,
        settings: &Value,
        sandbox_field: &str,
    ) -> Result<(), AttestationRefusal> {
        let cwd = Path::new(&self.cwd);
        let (policy, reviewer, sandbox) = self.mode.policy();
        if !matches_cwd(&settings["cwd"], cwd) {
            return Err(AttestationRefusal::EffectiveCwd);
        }
        if settings["approvalPolicy"].as_str() != Some(policy) {
            return Err(AttestationRefusal::ApprovalPolicy);
        }
        if settings["approvalsReviewer"].as_str() != Some(reviewer) {
            return Err(AttestationRefusal::ApprovalsReviewer);
        }
        if !sandbox.attests(&settings[sandbox_field], cwd)
            // The shared checker accepts an omitted network flag and extra read-only
            // fields for old sessions. Configured runs require exactly the type and a
            // stated network flag, whose value (false) the shared checker verifies.
            || self.configured
                && settings[sandbox_field]
                    .as_object()
                    .is_none_or(|fields| fields.len() != 2 || !fields.contains_key("networkAccess"))
        {
            return Err(AttestationRefusal::Sandbox);
        }
        if settings.get("activePermissionProfile") != Some(&Value::Null) {
            return Err(AttestationRefusal::Profile);
        }
        Ok(())
    }

    fn attest_update(&self, settings: &Value) -> Result<(), AttestationRefusal> {
        self.attest_policy(settings, "sandboxPolicy")?;
        self.attest_locality(&settings["environments"])
    }

    fn attest_locality(&self, environments: &Value) -> Result<(), AttestationRefusal> {
        let cwd = Path::new(&self.cwd);
        let Some([environment]) = environments.as_array().map(Vec::as_slice) else {
            return Err(AttestationRefusal::Locality);
        };
        if environment["environmentId"] != "local"
            || !matches_cwd(&environment["cwd"], cwd)
            || !matches_roots(&environment["runtimeWorkspaceRoots"], cwd)
        {
            return Err(AttestationRefusal::Locality);
        }
        Ok(())
    }
}

/// Whether an opened thread uses the provider that the Codex account signs in to.
fn openai_route(opened: &Value) -> bool {
    // Codex 0.178.0 always serializes both providers.
    opened["modelProvider"] == "openai" && opened["thread"]["modelProvider"] == "openai"
}

#[cfg(test)]
mod tests;
