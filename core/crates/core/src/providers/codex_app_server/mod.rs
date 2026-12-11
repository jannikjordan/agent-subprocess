//! Codex App Server transport and interactive session adapter.

use super::{CODEX_COMMON_CONFIG, Launch, codex_app_server_stdio, config_path};
use crate::failure::Failure;
use crate::platform;
use serde_json::{Value, json};
use std::path::Path;

mod adapter;
mod approvals;
mod events;
#[allow(
    dead_code,
    reason = "The transport retains wire fields and reply methods for approval handlers."
)]
pub(crate) mod rpc;
mod store;
pub(crate) mod trust;
pub(crate) use adapter::prepare;

const APPROVAL_POLICY: &str = "on-request";
const APPROVALS_REVIEWER: &str = "user";
const SETTINGS_UPDATED: &str = "thread/settings/updated";

/// Run the App Server over stdio with the common launch overrides.
pub(crate) fn launch() -> Launch {
    let args = CODEX_COMMON_CONFIG
        .into_iter()
        .flat_map(|setting| ["-c".to_owned(), setting.to_owned()]);
    codex_app_server_stdio(args)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Sandbox {
    WorkspaceWrite,
    ReadOnly,
}

impl Sandbox {
    fn request_name(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
        }
    }

    fn result_name(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspaceWrite",
            Self::ReadOnly => "readOnly",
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
        };
        Failure::new(code, message)
    }
}

/// The expected settings come from the same data used to open the thread.
pub(crate) struct ThreadSettings {
    cwd: String,
    sandbox: Sandbox,
    resume_id: Option<String>,
}

impl ThreadSettings {
    /// Bind the sandbox to the canonical working directory selected by the core.
    pub(crate) fn new(
        canonical_cwd: &Path,
        sandbox: Sandbox,
        resume_id: Option<&str>,
    ) -> Result<Self, Failure> {
        Ok(Self {
            cwd: config_path(canonical_cwd)?.to_owned(),
            sandbox,
            resume_id: resume_id.map(str::to_owned),
        })
    }

    /// Build a persistent thread start or resume request.
    pub(crate) fn request(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> (&'static str, Value) {
        let mut params = json!({
            "approvalPolicy": APPROVAL_POLICY,
            "approvalsReviewer": APPROVALS_REVIEWER,
            "cwd": self.cwd,
            "runtimeWorkspaceRoots": [self.cwd],
            "sandbox": self.sandbox.request_name(),
        });
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort {
            params["config"]["model_reasoning_effort"] = json!(effort);
        }
        if self.sandbox == Sandbox::WorkspaceWrite {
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
        Ok(())
    }

    fn attest_policy(
        &self,
        settings: &Value,
        sandbox_field: &str,
    ) -> Result<(), AttestationRefusal> {
        let cwd = Path::new(&self.cwd);
        if !matches_cwd(&settings["cwd"], cwd) {
            return Err(AttestationRefusal::EffectiveCwd);
        }
        if settings["approvalPolicy"].as_str() != Some(APPROVAL_POLICY) {
            return Err(AttestationRefusal::ApprovalPolicy);
        }
        if settings["approvalsReviewer"].as_str() != Some(APPROVALS_REVIEWER) {
            return Err(AttestationRefusal::ApprovalsReviewer);
        }
        if !self.sandbox.attests(&settings[sandbox_field], cwd) {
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

#[cfg(test)]
mod tests;
