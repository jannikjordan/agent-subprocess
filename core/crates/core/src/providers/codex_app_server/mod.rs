//! Standalone Codex App Server transport and session opening checks.

use super::{CODEX_TELEMETRY_CONFIG, Launch, codex_app_server_stdio, config_path};
use crate::failure::Failure;
use crate::platform;
use serde_json::{Value, json};
use std::path::Path;

pub(crate) mod rpc;
pub(crate) mod trust;

const APPROVAL_POLICY: &str = "on-request";
const APPROVALS_REVIEWER: &str = "user";

/// Run the App Server over stdio with the common telemetry overrides.
pub(crate) fn launch() -> Launch {
    let args = CODEX_TELEMETRY_CONFIG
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AttestationRefusal {
    ApprovalPolicy,
    ApprovalsReviewer,
    Sandbox,
    EffectiveCwd,
    ThreadCwd,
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
                "Codex returned a different sandbox type.",
            ),
            Self::EffectiveCwd => (
                "unsupported_setting",
                "Codex returned a different effective working directory.",
            ),
            Self::ThreadCwd => (
                "permission_denied",
                "The Codex thread belongs to a different working directory.",
            ),
        };
        Failure::new(code, message)
    }
}

/// The expected settings come from the same data used to open the thread.
pub(crate) struct ThreadSettings<'a> {
    cwd: &'a str,
    sandbox: Sandbox,
}

impl<'a> ThreadSettings<'a> {
    /// Bind the sandbox to the canonical working directory selected by the core.
    pub(crate) fn new(canonical_cwd: &'a Path, sandbox: Sandbox) -> Result<Self, Failure> {
        Ok(Self {
            cwd: config_path(canonical_cwd)?,
            sandbox,
        })
    }

    /// Build a persistent thread start or resume request.
    pub(crate) fn request(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        resume_id: Option<&str>,
    ) -> (&'static str, Value) {
        let mut params = json!({
            "approvalPolicy": APPROVAL_POLICY,
            "approvalsReviewer": APPROVALS_REVIEWER,
            "cwd": self.cwd,
            "sandbox": self.sandbox.request_name(),
        });
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort {
            params["config"] = json!({ "model_reasoning_effort": effort });
        }
        if let Some(id) = resume_id {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            ("thread/resume", params)
        } else {
            ("thread/start", params)
        }
    }

    /// Attest effective settings and the thread's captured workspace before a prompt.
    pub(crate) fn attest(&self, result: &Value) -> Result<(), AttestationRefusal> {
        let matches_cwd = |value: &Value| {
            value
                .as_str()
                .is_some_and(|cwd| platform::simplify(cwd.into()) == Path::new(self.cwd))
        };
        if !matches_cwd(&result["thread"]["cwd"]) {
            return Err(AttestationRefusal::ThreadCwd);
        }
        if !matches_cwd(&result["cwd"]) {
            return Err(AttestationRefusal::EffectiveCwd);
        }
        if result["approvalPolicy"].as_str() != Some(APPROVAL_POLICY) {
            return Err(AttestationRefusal::ApprovalPolicy);
        }
        if result["approvalsReviewer"].as_str() != Some(APPROVALS_REVIEWER) {
            return Err(AttestationRefusal::ApprovalsReviewer);
        }
        if result["sandbox"]["type"].as_str() != Some(self.sandbox.result_name()) {
            return Err(AttestationRefusal::Sandbox);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
