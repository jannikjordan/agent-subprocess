//! The result of a run and what is cleaned up around it.

use crate::account::auth::{AuthSource, Window};
use crate::base::failure::Failure;
use crate::providers::{Decoder, Provider, codex_app_server};
use crate::run::artifacts::{Artifact, Staging};
use crate::run::image_input;
use crate::system::claims::Claim;
use crate::system::platform::schema_file::{PrivateFile, profile_directory::ProfileDirectory};
use crate::system::process::{Stop, StopReason, check_deadline};
use crate::wire::protocol::{RunResult, Writer};
use serde_json::value::RawValue;
use tokio::time::Instant;

pub(crate) struct RunCleanup<'a> {
    pub(super) writer: &'a crate::wire::protocol::Writer,
    pub(super) run_id: &'a str,
    pub(super) provider: crate::providers::Provider,
    pub(super) stop: &'a crate::system::process::Stop,
    pub(super) reported: std::sync::atomic::AtomicBool,
}

impl<'a> RunCleanup<'a> {
    pub(crate) fn new(
        writer: &'a crate::wire::protocol::Writer,
        run_id: &'a str,
        provider: crate::providers::Provider,
        stop: &'a crate::system::process::Stop,
    ) -> Self {
        Self {
            writer,
            run_id,
            provider,
            stop,
            reported: false.into(),
        }
    }

    pub(crate) fn reported(&self) -> bool {
        self.reported.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn image_unsettled(&self, primary: Option<&Failure>) {
        self.publish(primary.cloned().unwrap_or_else(image_input::cleanup_failed), true);
    }

    pub(crate) fn probe_unsettled(&self, failure: Failure) {
        self.publish(failure, false);
    }

    pub(super) fn publish(&self, failure: Failure, image: bool) {
        if self
            .reported
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let failure = if self.stop.reason() == Some(crate::system::process::StopReason::Invalid) {
            Failure::invalid_frame()
        } else {
            failure
        };
        let mut result = crate::wire::protocol::failed_result(self.run_id, self.provider, &failure);
        result.status = match failure.code {
            "cancelled" => "cancelled",
            "timeout" => "timed_out",
            _ => "failed",
        };
        result.image_cleanup_error = image.then_some("process_unsettled");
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

impl RunOutcome {
    pub(crate) async fn settle(&mut self, writer: &Writer, stop: &Stop, deadline: Instant) -> Option<Failure> {
        if !self.image_run {
            return crate::system::process::settle_orphans(deadline).await.err();
        }
        while crate::system::process::settle_orphans(deadline.min(Instant::now())).await.is_err() {
            if !self.early_reported {
                let report = RunCleanup::new(writer, &self.run_id, self.provider, stop);
                report.image_unsettled(self.error.as_ref());
                self.early_reported = true;
            }
        }
        None
    }

    /// Publish the `finished` result after cleanup settles or reaches its bound.
    /// An invalid frame received during cleanup still wins.
    pub fn finish(
        self,
        writer: &Writer,
        stop: &Stop,
        cleanup: Option<Failure>,
        deadline: Instant,
    ) {
        drop(self.private_file);
        let profile_cleanup = self
            .claude_profile_directory
            .and_then(|directory| directory.cleanup().err());
        let release_error = Claim::release(self.claim).err();
        if self.early_reported {
            return;
        }
        let image_cleanup_error = if self.image_run && profile_cleanup.is_some() {
            Some("private_residue")
        } else {
            None
        };
        let mut error = self.error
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
            auth_source: self.auth_source,
        });
    }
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
