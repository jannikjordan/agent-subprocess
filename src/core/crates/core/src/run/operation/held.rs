//! Turns whose prompt waits until the CLI is ready for it.

use super::*;

/// A turn whose prompt waits until the CLI has kept every image.
pub(super) enum HeldTurn {
    Claude(claude_session::images::HeldTurn),
    Codex(Box<codex_app_server::held::HeldTurn<codex_app_server::images::Images>>),
    CodexGeneration(Box<codex_app_server::held::HeldTurn<codex_app_server::image_generation::Generation>>),
}

impl HeldTurn {
    pub(super) fn new(
        plan: Option<String>,
        settings: &Settings<'_>,
        prompt: &str,
        images: &[image_input::Image],
        media: &[validator::Media],
    ) -> std::result::Result<Self, Failure> {
        Ok(match settings.provider {
            Provider::Claude => Self::Claude(claude_session::images::HeldTurn::new(
                prompt, images, media,
            )),
            Provider::Codex => Self::Codex(Box::new(codex_app_server::images::held_turn(
                plan.ok_or_else(image_input::unsupported)?,
                (settings.model, settings.effort), prompt, images, media,
            ))),
        })
    }

    pub(super) fn start(&self) -> Vec<u8> {
        match self {
            Self::Claude(_) => claude_session::images::HeldTurn::start(),
            Self::Codex(_) => codex_app_server::held::HeldTurn::<codex_app_server::images::Images>::start(),
            Self::CodexGeneration(_) => codex_app_server::held::HeldTurn::<
                codex_app_server::image_generation::Generation,
            >::start(),
        }
    }

    pub(super) fn record_limit(&self) -> usize {
        match self {
            Self::Claude(held) => held.record_limit(),
            Self::Codex(_) => codex_app_server::images::RECORD_LIMIT,
            Self::CodexGeneration(held) => held.route.record_limit(),
        }
    }

    pub(super) fn released(&self) -> bool {
        match self {
            Self::Claude(held) => held.released(),
            Self::Codex(held) => held.released(),
            Self::CodexGeneration(held) => held.released(),
        }
    }

    pub(super) fn expire(&mut self) -> bool {
        match self {
            Self::Claude(held) => held.expire(),
            Self::Codex(held) => held.expire(),
            Self::CodexGeneration(held) => held.expire(),
        }
    }

    pub(super) fn expiry_behind(&self, code: &str) -> Option<Failure> {
        match self {
            Self::Claude(held) => held.expiry_behind(code),
            Self::Codex(held) => held.expiry_behind(code),
            Self::CodexGeneration(held) => held.expiry_behind(code),
        }
    }

    /// The run decoder has the failure that kept the prompt back. Codex
    /// failures during the hold end the run at once instead.
    pub(super) fn failed(&self) -> bool {
        matches!(self, Self::Claude(held) if held.failed())
    }

    pub(super) fn record(
        &mut self,
        record: &[u8],
        stop: &Stop,
        deadline: Instant,
        admit: impl FnMut() -> std::result::Result<(), Failure> + Send + 'static,
        state: &mut RunState<'_>,
    ) -> std::result::Result<Reply, Failure> {
        match self {
            Self::Claude(held) => held.record(record, stop, deadline, admit, |record| state.record(record)),
            Self::Codex(held) => held.record(record, stop, deadline, admit, |update| state.codex_turn(update)),
            Self::CodexGeneration(held) => {
                held.record(record, stop, deadline, admit, |update| state.codex_turn(update))
            }
        }
    }
}
