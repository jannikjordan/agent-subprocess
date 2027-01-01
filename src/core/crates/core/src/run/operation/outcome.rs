//! What a provider's end means for a run, the run's result and its cleanup.

use crate::account::auth::{AuthSource, Window};
use crate::base::failure::Failure;
use crate::providers::{Decoder, Provider, codex_app_server};
use crate::run::artifacts::{Artifact, Staging};
use crate::run::image_input;
use crate::system::claims::StartedChat;
use crate::system::claims::Claim;
use crate::system::platform::schema_file::{PrivateFile, profile_directory::ProfileDirectory};
use crate::system::process::{Exit, Stop, StopReason, check_deadline};
use crate::wire::protocol::{RunResult, Writer};
use serde_json::value::RawValue;
use tokio::time::Instant;

use super::is_python_space;

pub(crate) struct RunCleanup<'a> {
    writer: &'a Writer,
    run_id: &'a str,
    provider: Provider,
    stop: &'a Stop,
    reported: std::sync::atomic::AtomicBool,
}

impl<'a> RunCleanup<'a> {
    pub(crate) fn new(
        writer: &'a Writer,
        run_id: &'a str,
        provider: Provider,
        stop: &'a Stop,
    ) -> Self {
        Self { writer, run_id, provider, stop, reported: false.into() }
    }

    pub(crate) fn reported(&self) -> bool {
        self.reported.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `readings` are the usage readings the run already has for its result.
    pub(crate) fn image_unsettled(&self, primary: Option<&Failure>, readings: Vec<Window>) {
        self.publish(primary.cloned().unwrap_or_else(image_input::cleanup_failed), true, readings);
    }

    pub(crate) fn probe_unsettled(&self, failure: Failure, readings: Vec<Window>) {
        self.publish(failure, false, readings);
    }

    fn publish(&self, failure: Failure, image: bool, readings: Vec<Window>) {
        if self
            .reported
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let (failure, readings) = if self.stop.reason() == Some(StopReason::Invalid) {
            (Failure::invalid_frame(), Vec::new())
        } else {
            (failure, readings)
        };
        let mut result = crate::wire::protocol::failed_result(self.run_id, self.provider, &failure);
        result.status = match failure.code {
            "cancelled" => "cancelled",
            "timeout" => "timed_out",
            _ => "failed",
        };
        result.image_cleanup_error = image.then_some("process_unsettled");
        result.usage_readings = readings;
        self.writer.finish_run(result);
    }
}

/// A run's outcome before the core settles its orphans.
pub struct RunOutcome {
    pub(super) run_id: String,
    pub(super) resolved_model: Option<String>,
    pub(super) provider: Provider,
    pub(super) error: Option<Failure>,
    pub(super) decoder: Decoder,
    pub(super) claim: Option<Claim>,
    /// The persistent chat of "local calls only", kept if the run succeeds.
    pub(super) chat: Option<StartedChat>,
    pub(super) private_file: Option<PrivateFile>,
    pub(super) claude_profile_directory: Option<ProfileDirectory>,
    pub(super) app_tools: bool,
    pub(super) inventory_events: bool,
    pub(super) structured_output: Option<Box<RawValue>>,
    pub(super) partial_text: Option<String>,
    pub(super) image_run: bool,
    pub(super) early_reported: bool,
    pub(super) usage_readings: Vec<Window>,
    pub(super) auth_source: Option<AuthSource>,
    pub(super) staging: Option<Staging>,
}

#[cfg(test)]
tokio::task_local! {
    /// Set where a test looks at what a process killed before its result keeps.
    pub(crate) static TEST_KILLED_BEFORE_FINISH: ();
}

impl RunOutcome {
    pub(crate) async fn settle(&mut self, writer: &Writer, stop: &Stop, deadline: Instant) -> Option<Failure> {
        if !self.image_run {
            return crate::system::process::settle_operation(deadline).await.err();
        }
        while crate::system::process::settle_orphans(deadline.min(Instant::now())).await.is_err() {
            if !self.early_reported {
                let report = RunCleanup::new(writer, &self.run_id, self.provider, stop);
                report.image_unsettled(self.error.as_ref(), self.usage_readings.clone());
                self.early_reported = true;
            }
        }
        None
    }

    /// Publish the `finished` result after cleanup settles or reaches its bound.
    /// An invalid frame received during cleanup still wins.
    pub fn finish(
        mut self,
        writer: &Writer,
        stop: &Stop,
        cleanup: Option<Failure>,
        deadline: Instant,
    ) {
        drop(self.private_file);
        // While the claim is held, so that nobody else has this chat.
        let mut failure = self.error;
        let retry = failure.as_ref().is_some_and(Failure::contradicts_the_proof);
        #[cfg(test)]
        let retry = retry && TEST_KILLED_BEFORE_FINISH.try_with(|_| ()).is_err();
        if retry
            && let (Some(chat), Some(claim), Some(refusal)) = (&mut self.chat, &self.claim, &mut failure)
            && let Err(kept) = chat.forget_contradicted(claim)
        {
            refusal.message = format!("{} {}", refusal.message, kept.message);
        }
        let profile_cleanup = self
            .claude_profile_directory
            .and_then(|directory| directory.cleanup().err());
        let release_error = release_claim(self.chat.as_ref(), self.claim, cleanup.is_none());
        if self.early_reported {
            return;
        }
        let image_cleanup_error = if self.image_run && profile_cleanup.is_some() {
            Some("private_residue")
        } else {
            None
        };
        let mut error = failure
            .or_else(|| image_cleanup_error.map(|_| image_input::cleanup_failed()))
            .or(cleanup).or(profile_cleanup).or(release_error);
        if self.app_tools && error.is_none() {
            // An app must not see success after its cancel or deadline.
            error = if stop.is_set() {
                Some(Failure::cancelled())
            } else {
                check_deadline(deadline).err()
            };
        }
        if stop.reason() == Some(StopReason::Invalid) {
            error = Some(Failure::invalid_frame());
        }
        // The last decision: a stop counts before it, and not after. Staged
        // files of a failed run are removed here, before the result.
        let mut artifacts = Vec::new();
        if let Some(mut staging) = self.staging {
            let outcome = match error.take() {
                None => publish(&mut staging, stop, deadline),
                Some(failure) => Err(failure),
            };
            match outcome {
                Ok(published) => artifacts = published,
                Err(failure) => error = Some(staging.discard(failure)),
            }
        }
        // Nothing can fail the run from here on, so only now is its chat kept.
        if error.is_none()
            && let Some(chat) = self.chat.as_ref().filter(|chat| !chat.suspended())
        {
            chat.keep_new(self.decoder.native_session_id.as_deref(), stop, deadline);
        }
        let status = match error.as_ref().map(|failure| failure.code) {
            None => "succeeded",
            Some("timeout") => "timed_out",
            Some("cancelled") => "cancelled",
            Some(_) => "failed",
        };
        let decoder = self.decoder;
        writer.finish_run(RunResult {
            run_id: self.run_id,
            provider: self.provider.name(),
            status,
            // A published image is an answer, with or without words.
            text: decoder.text.or_else(|| (!artifacts.is_empty()).then(String::new))
                .filter(|_| error.is_none()),
            error: error.as_ref().map(Failure::to_json),
            native_session_id: decoder.native_session_id,
            actual_model: decoder.actual_model,
            resolved_model: self.resolved_model,
            usage: decoder.usage,
            usage_summary: decoder.usage_summary.and_then(crate::run::run_usage::RunUsage::known),
            partial_text: self.partial_text.filter(|_| {
                error.as_ref().is_some_and(|failure| failure.code == "limit_turns")
            }),
            tool_inventory: decoder.tool_inventory.filter(|_| self.inventory_events),
            structured_output: self.structured_output.filter(|_| error.is_none()),
            artifacts,
            usage_readings: if stop.reason() == Some(StopReason::Invalid) {
                Vec::new()
            } else {
                self.usage_readings
            },
            image_cleanup_error,
            compact_message: decoder.compact_message,
            auth_source: self.auth_source,
        });
    }
}

/// Release the writer claim before any return and before the result, so that
/// the next call finds no writer. A compacted chat gets its entry back under it
/// first, unless a process that did not end can still rewrite it.
pub(super) fn release_claim(chat: Option<&StartedChat>, claim: Option<Claim>, ended: bool) -> Option<Failure> {
    let suspended = chat.filter(|chat| ended && chat.suspended());
    if let (Some(chat), Some(claim)) = (suspended, &claim) {
        // A failed write is logged and takes no answer away.
        let _ = chat.restore(claim);
    }
    Claim::release(claim).err()
}

/// Publish while no new stop request can arrive.
pub(super) fn publish(staging: &mut Staging, stop: &Stop, deadline: Instant) -> std::result::Result<Vec<Artifact>, Failure> {
    stop.with_reason(|reason| match reason {
        Some(StopReason::Invalid) => Err(Failure::invalid_frame()),
        Some(_) => Err(Failure::cancelled()),
        None => {
            check_deadline(deadline)?;
            // A core that dies here leaves the partial folder, and after the
            // rename a complete one.
            #[cfg(debug_assertions)]
            crate::base::hooks::exit_gate("image-publish");
            let published = staging.publish().map_err(|_| codex_app_server::image_generation::artifact_write());
            #[cfg(debug_assertions)]
            crate::base::hooks::exit_gate("image-published");
            published
        }
    })
}

pub(super) fn image_run_result(decoder: &Decoder, released: bool, exit: &Exit) -> std::result::Result<(), Failure> {
    let answer = if !released {
        Err(exit.incomplete().unwrap_or_else(|| ended_before_release(exit.code)))
    } else if let Some(failure) = exit.incomplete() {
        return Err(failure);
    } else {
        usable_run_answer(decoder)
    };
    settle_provider(decoder, exit, None, answer, FailureOrder::Plain)
}

/// A generation run succeeds with images, so its answer text may be empty.
pub(super) fn generation_run_result(
    decoder: &Decoder,
    released: bool,
    exit: &Exit,
) -> std::result::Result<(), Failure> {
    if let Some(failure) = exit.incomplete() {
        return Err(failure);
    }
    if !released {
        return Err(Failure::new("provider_error", "The CLI failed before the prompt was sent."));
    }
    // Typed failures only: neither prose nor stderr classifies this route.
    match &decoder.error {
        Some(failure) => Err(failure.clone()),
        None if exit.code != 0 => Err(unsuccessful_exit()),
        None if !decoder.terminal => Err(missing_terminal()),
        None => Ok(()),
    }
}

/// The CLI cannot run image generation, told as a setting of the tool.
pub(super) fn generation_unavailable(failure: Failure) -> Failure {
    // A cancel, a timeout or a system error carries no tool details.
    if failure.code != "unsupported_setting" {
        return failure;
    }
    failure.with_native_tool(
        codex_app_server::image_generation::TOOL,
        "capability_missing",
        "Update Codex or omit native_tools.",
    )
}

fn ended_before_release(code: i32) -> Failure {
    if code == 0 {
        return missing_terminal();
    }
    Failure::new("provider_error", "The CLI failed before it accepted the images. The prompt was not sent.")
}

pub(super) fn usable_run_answer(decoder: &Decoder) -> std::result::Result<(), Failure> {
    let answered = decoder
        .text
        .as_deref()
        .is_some_and(|text| !text.chars().all(is_python_space));
    if decoder.terminal && answered {
        Ok(())
    } else {
        Err(missing_terminal())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureOrder {
    Plain,
    Schema,
}

pub(super) fn settle_provider(
    decoder: &Decoder,
    exit: &Exit,
    terminal_problem: Option<Failure>,
    answer: std::result::Result<(), Failure>,
    order: FailureOrder,
) -> std::result::Result<(), Failure> {
    // A refusal stands only beside an accepted terminal result. Without one,
    // the run ends as it would without the refusal.
    let native = decoder.error.as_ref().filter(|_| {
        !decoder.refused() || decoder.terminal && terminal_problem.is_none()
    });
    if native.is_none() && exit.code == 0 && terminal_problem.is_none() && answer.is_ok() {
        return Ok(());
    }
    let plain = order == FailureOrder::Plain;
    if let Some(failure) = native
        && failure.code != "provider_error"
        && (plain || failure.code != "output_invalid")
    {
        return Err(failure.clone());
    }
    // A plain native failure already folded its own hints into the decoder's
    // decision. A schema defect can still compete with a separate native hint.
    let hint = if !plain || native.is_none() {
        decoder.hint.clone()
    } else {
        None
    };
    if let Some(failure) = hint.or_else(|| decoder.recognize_run_stderr(&exit.stderr)) {
        return Err(failure);
    }
    if let Some(failure) = terminal_problem.or_else(|| native.cloned()) {
        return Err(failure);
    }
    if exit.code != 0 && decoder.terminal {
        return Err(unsuccessful_exit());
    }
    answer
}

pub(super) fn missing_terminal() -> Failure {
    Failure::protocol("The CLI exited without a usable terminal answer.")
}

fn unsuccessful_exit() -> Failure {
    Failure::new(
        "provider_error",
        "The CLI exited unsuccessfully after its terminal event.",
    )
}
