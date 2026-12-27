//! The options of a run that decide which narrow routes it can take.

use crate::providers::{Permission, Provider};
use crate::rules::evidence::{self, Retention, RunRoute};
use crate::system::platform::Platform;
use crate::wire::protocol::RunFrame;

/// What a run asks for beyond its provider, as far as a route depends on it.
#[derive(Default)]
pub(crate) struct Shape<'a> {
    pub(crate) provider: Option<Provider>,
    pub(crate) permissions: &'a str,
    pub(crate) persistent: bool,
    pub(crate) resume: bool,
    pub(crate) workspace_trusted: bool,
    pub(crate) app_tools: bool,
    pub(crate) max_turns: bool,
    pub(crate) output_schema: bool,
    pub(crate) reports: bool,
    pub(crate) answer_deltas: bool,
    pub(crate) approval_policy: bool,
    pub(crate) approval_timeout: bool,
    pub(crate) native_tools: bool,
    pub(crate) executable: Option<&'a [String]>,
}

impl<'a> From<&'a RunFrame> for Shape<'a> {
    fn from(run: &'a RunFrame) -> Self {
        Self {
            provider: Some(run.provider),
            permissions: &run.permissions,
            persistent: run.persistent,
            resume: run.resume_session_id.is_some(),
            workspace_trusted: run.workspace_trusted,
            app_tools: run.app_tools.is_some(),
            max_turns: run.max_turns.is_some(),
            output_schema: run.output_schema.is_some(),
            reports: run.reports.is_some(),
            answer_deltas: run.answer_deltas,
            approval_policy: run.approval_policy.is_some(),
            approval_timeout: run.approval_timeout_seconds.is_some(),
            native_tools: run.uses_native_tools(),
            executable: run.executable.as_deref(),
        }
    }
}

impl Shape<'_> {
    /// A fresh ephemeral `prompt_only` run without other opt-ins, apart from
    /// native tools.
    pub(crate) fn fresh_restricted(&self) -> bool {
        self.permissions == "prompt_only"
            && !self.persistent
            && !self.resume
            && !self.app_tools
            && !self.max_turns
            && !self.output_schema
            && !self.reports
            && !self.answer_deltas
    }

    /// Whether images can take this route at all, before any evidence: a fresh
    /// restricted run, and no native tools unless Codex takes the images as
    /// templates for a generation.
    pub(crate) fn takes_images(
        &self,
        platform: Option<Platform>,
        guarded: bool,
        (web_search, artifact_dir): (bool, bool),
    ) -> bool {
        let (selectable, templates) = match self.provider {
            Some(Provider::Claude) => (!(platform == Some(Platform::Win32) && guarded), false),
            Some(Provider::Codex) => (!guarded, artifact_dir && !web_search),
            None => (false, false),
        };
        selectable && self.fresh_restricted() && (templates || !(web_search || artifact_dir))
    }

    /// Whether the packaged evidence allows a native turn limit for this run.
    pub(crate) fn turn_limit_open(&self, platform: Platform) -> bool {
        let route = RunRoute {
            provider: Provider::Claude,
            platform,
            permission: Permission::WorkspaceRead,
            retention: Retention::Ephemeral,
        };
        self.provider == Some(Provider::Claude)
            && platform == Platform::Darwin
            && self.permissions == "workspace_read"
            && !(self.persistent || self.resume || self.workspace_trusted)
            && !(self.output_schema || self.reports || self.answer_deltas)
            && !(self.approval_policy || self.approval_timeout || self.native_tools)
            && evidence::supports_turn_limit(route, self.executable)
    }
}
