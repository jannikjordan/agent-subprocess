//! The record handler of a run and what it collects.

use crate::account::auth::{AuthSource, Window};
use crate::base::exact_json::Payload;
use crate::base::failure::Failure;
use crate::base::schema_subset::{Schema, ValidationBudget, ValidationError};
use crate::providers::{Decoder, EventKind, Provider, codex_app_server};
use crate::run::artifacts::Staging;
use crate::run::reports::Output as ReportOutput;
use crate::system::claims::{Claim, StartedChat};
use crate::system::platform::schema_file::PrivateFile;
use crate::system::process::{Reply, Stop, check_deadline};
use crate::wire::protocol::{RunEvent, Writer};
use serde_json::value::RawValue;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::outcome::{FailureOrder, missing_terminal, settle_provider};
use super::{MAX_ANSWER_BYTES, check_answer_bytes};
#[cfg(test)]
use super::{
    BEFORE_OUTPUT_VALIDATION, OBSERVE_SCHEMA_EXIT, OBSERVE_VALIDATION, ValidationHook,
    ValidationObservation,
};

/// State shared by a run's record handler.
pub(super) struct RunState<'a> {
    pub(super) decoder: Decoder,
    pub(super) answer_bytes: usize,
    pub(super) partial_text: Option<String>,
    pub(super) inventory_events: bool,
    pub(super) writer: &'a Writer,
    pub(super) claim: Option<Claim>,
    /// The persistent chat of a run in "local calls only".
    pub(super) chat: Option<StartedChat>,
    pub(super) schema: Option<SchemaRun>,
    pub(super) private_file: Option<PrivateFile>,
    pub(super) structured_output: Option<Box<RawValue>>,
    pub(super) usage_readings: Vec<Window>,
    pub(super) auth_source: Option<AuthSource>,
    /// Checked images that the outcome may publish.
    pub(super) staging: Option<Staging>,
    /// The ID a Codex short name stood for.
    pub(super) resolved_model: Option<String>,
}

pub(super) struct SchemaRun {
    pub(super) schema: Arc<Schema>,
    saw_record: bool,
    malformed: Option<Failure>,
    terminal_at: Option<Instant>,
    validation: Option<JoinHandle<std::result::Result<Box<RawValue>, Failure>>>,
}

impl SchemaRun {
    pub(super) fn new(schema: Schema) -> Self {
        Self {
            schema: Arc::new(schema),
            saw_record: false,
            malformed: None,
            terminal_at: None,
            validation: None,
        }
    }

    /// The answer of a turn that reports its result, not records.
    fn answered(&mut self, payload: Option<String>, stop: &Stop, deadline: Instant) {
        self.saw_record = true;
        if self.terminal_at.is_none() {
            self.terminal(payload, stop, deadline);
        }
    }

    fn terminal(&mut self, payload: Option<String>, stop: &Stop, deadline: Instant) {
        self.terminal_at = Some(Instant::now());
        if let Some(payload) = payload {
            let schema = Arc::clone(&self.schema);
            let stop = stop.clone();
            #[cfg(test)]
            let gate = BEFORE_OUTPUT_VALIDATION
                .try_with(|gate| gate.borrow_mut().take())
                .ok()
                .flatten();
            #[cfg(test)]
            let observation = OBSERVE_VALIDATION.try_with(Arc::clone).ok();
            // Stdin dispatch and CLI exit observation share this runtime.
            self.validation = Some(tokio::task::spawn_blocking(move || {
                let result = validate_output(
                    &payload,
                    &schema,
                    &stop,
                    deadline,
                    #[cfg(test)]
                    gate,
                    #[cfg(test)]
                    observation.as_deref(),
                );
                if stop.is_set() {
                    return Err(Failure::cancelled());
                }
                check_deadline(deadline)?;
                #[cfg(test)]
                if let Some(observation) = observation {
                    observation.finished.notify_one();
                }
                result
            }));
        }
    }

    async fn validation(
        &mut self,
        stop: &Stop,
        deadline: Instant,
    ) -> std::result::Result<Box<RawValue>, Failure> {
        let Some(pending) = self.validation.take() else {
            return Err(crate::providers::output_invalid());
        };
        // A ready worker already checked the clock at completion. Cleanup or
        // a late poll of its result does not debit the budget a second time.
        crate::system::process::before_stop(pending, stop, deadline)
            .await?
            .map_err(|_| {
                Failure::new(
                    "core_error",
                    "Structured output validation did not complete.",
                )
            })?
    }

    pub(super) async fn settle(
        &mut self,
        provider: Provider,
        decoder: &Decoder,
        exit: crate::system::process::Exit,
        stop: &Stop,
        deadline: Instant,
    ) -> std::result::Result<Box<RawValue>, Failure> {
        #[cfg(test)]
        let _ = OBSERVE_SCHEMA_EXIT.try_with(|observed| observed.notify_one());
        #[cfg(test)]
        let _ = OBSERVE_VALIDATION.try_with(|observed| {
            observed.drain_cut_off.store(
                matches!(exit.output, crate::system::process::Output::CutOff),
                std::sync::atomic::Ordering::Relaxed,
            );
        });
        let incomplete = exit.incomplete();
        if self.terminal_at.is_some_and(|at| at >= deadline)
            || (self.terminal_at.is_none()
                && incomplete.as_ref().is_some_and(|f| f.code == "timeout"))
        {
            return Err(Failure::timeout());
        }
        let validation = self.validation(stop, deadline).await;
        if let Err(failure) = &validation
            && failure.code != "output_invalid"
        {
            return Err(failure.clone());
        }
        if !self.saw_record
            && incomplete.is_none()
            && exit.code == 1
            && provider == Provider::Claude
            && exit
                .stderr
                .starts_with("Error: --json-schema is not a valid JSON Schema")
        {
            return Err(Failure::unsupported(
                "Claude rejected output_schema. Use a schema accepted by --json-schema.",
            ));
        }
        let terminal_problem = self.malformed.take().or_else(|| {
            self.terminal_at
                .is_none()
                .then(|| incomplete.unwrap_or_else(missing_terminal))
        });
        settle_provider(
            decoder,
            &exit,
            terminal_problem,
            validation.as_ref().map(|_| ()).map_err(Clone::clone),
            FailureOrder::Schema,
        )?;
        validation
    }
}

fn validate_output(
    payload: &str,
    schema: &Schema,
    stop: &Stop,
    deadline: Instant,
    #[cfg(test)] gate: Option<ValidationHook>,
    #[cfg(test)] observation: Option<&ValidationObservation>,
) -> std::result::Result<Box<RawValue>, Failure> {
    #[cfg(test)]
    if let Some(observation) = observation {
        observation
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let payload =
        Payload::read_output(payload.as_bytes()).map_err(|_| crate::providers::output_invalid())?;
    #[cfg(test)]
    if let Some(gate) = gate {
        gate(stop, deadline);
    }
    schema
        .validate(&payload.value, &mut ValidationBudget::new(stop, deadline))
        .map_err(|error| match error {
            ValidationError::TimedOut => Failure::timeout(),
            ValidationError::Stopped(_) => Failure::cancelled(),
            ValidationError::Mismatch | ValidationError::StepLimit => {
                crate::providers::output_invalid()
            }
        })?;
    RawValue::from_string(payload.into_compact()).map_err(|_| crate::providers::output_invalid())
}

impl RunState<'_> {
    pub(super) fn check_answered_schema(&mut self, stop: &Stop, deadline: Instant) {
        if let Some(schema) = &mut self.schema
            && self.decoder.terminal
        {
            schema.answered(self.decoder.schema_payload.take(), stop, deadline);
        }
    }

    /// Take a resumed chat's entry away the moment its proof is contradicted,
    /// so that neither a stop nor a crash can keep it.
    pub(super) fn retract_if_contradicted(&mut self, failure: Option<&Failure>) {
        let contradicted = failure.or(self.decoder.error.as_ref()).is_some_and(Failure::contradicts_the_proof);
        if contradicted && let (Some(chat), Some(claim)) = (&mut self.chat, &self.claim) {
            // The result reports a failed removal, which finish tries again.
            let _ = chat.forget_contradicted(claim);
        }
    }

    pub(super) fn codex_turn(&mut self, update: codex_app_server::held::TurnUpdate) -> std::result::Result<(), Failure> {
        let before = self.decoder.usage_summary;
        let event = self.decoder.codex_turn(update)?;
        self.publish_usage(before);
        self.publish(event, true)
    }

    pub(super) fn record(&mut self, record: &[u8]) -> std::result::Result<Reply, Failure> {
        let before = self.decoder.usage_summary;
        let had_inventory = self.decoder.tool_inventory.is_some();
        let event = self.decoder.decode_with_report_budget(record, MAX_ANSWER_BYTES - self.answer_bytes);
        self.publish_usage(before);
        let event = event?;
        self.publish_inventory(had_inventory);
        self.publish(event, true)?;
        let record = self.decoder.take_report_record();
        // The adapter accepted the original native bytes before editing
        // its report state. Reassembled snapshots add no source bytes.
        self.answer_bytes += record.original_answer_bytes;
        self.publish_report_updates(record.events);
        Ok(Reply::Nothing)
    }

    pub(super) fn publish_report_updates(&mut self, updates: Vec<ReportOutput>) {
        for update in updates {
            let event = match update {
                ReportOutput::Delta(text) => {
                    self.remember_partial(EventKind::AnswerDelta, &text);
                    RunEvent::Plain(EventKind::AnswerDelta, Some(text))
                }
                ReportOutput::Snapshot(text) => {
                    self.remember_partial(EventKind::AnswerSnapshot, &text);
                    RunEvent::Plain(EventKind::AnswerSnapshot, Some(text))
                }
                ReportOutput::Report(report) => RunEvent::Report(report),
            };
            self.writer.event(event);
        }
    }

    pub(super) fn record_schema(
        &mut self,
        record: &[u8],
        stop: &Stop,
        deadline: Instant,
    ) -> std::result::Result<Reply, Failure> {
        let terminal = self.decoder.terminal;
        let before = self.decoder.usage_summary;
        let had_inventory = self.decoder.tool_inventory.is_some();
        let decoded = self.decoder.decode(record);
        self.publish_usage(before);
        let schema = self.schema.as_mut().expect("schema route");
        schema.saw_record = true;
        match decoded {
            Ok(event) => {
                let visible = schema.malformed.is_none();
                self.publish_inventory(had_inventory);
                self.publish(event, visible)?;
                if !terminal && self.decoder.terminal {
                    self.schema.as_mut().expect("schema route").terminal(
                        self.decoder.schema_payload.take(),
                        stop,
                        deadline,
                    );
                }
            }
            Err(error) if error.code == "protocol_error" => {
                // Drain bounded stderr so a native failure can explain a
                // malformed result. Permission failures still stop immediately.
                schema.malformed.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
        Ok(Reply::Nothing)
    }

    fn publish_inventory(&self, had_inventory: bool) {
        if self.inventory_events && !had_inventory
            && let Some(inventory) = &self.decoder.tool_inventory
        {
            self.writer.event(RunEvent::ToolInventory(inventory.clone()));
        }
    }

    fn publish_usage(&self, before: Option<crate::run::run_usage::RunUsage>) {
        if let Some(summary) = self.decoder.usage_summary
            && Some(summary) != before
        {
            self.writer.event(RunEvent::Usage(summary));
        }
    }

    pub(super) fn publish(
        &mut self,
        event: crate::providers::Decoded,
        visible: bool,
    ) -> std::result::Result<(), Failure> {
        let Some((kind, value)) = event else {
            return Ok(());
        };
        #[cfg(debug_assertions)]
        if kind == EventKind::Activity && crate::base::hooks::enabled(crate::base::hooks::PANIC_ON_ACTIVITY) {
            panic!("test hook: panic during a run");
        }
        if matches!(kind, EventKind::AnswerSnapshot | EventKind::AnswerDelta) {
            self.charge_answer(value.len())?;
            self.remember_partial(kind, &value);
        }
        if visible {
            self.writer.event(RunEvent::Plain(kind, Some(value)));
        }
        Ok(())
    }

    fn remember_partial(&mut self, kind: EventKind, value: &str) {
        if let Some(text) = &mut self.partial_text {
            if kind == EventKind::AnswerSnapshot {
                text.clear();
            }
            text.push_str(value);
        }
    }

    fn charge_answer(&mut self, bytes: usize) -> std::result::Result<(), Failure> {
        check_answer_bytes(bytes, MAX_ANSWER_BYTES - self.answer_bytes)?;
        self.answer_bytes += bytes;
        Ok(())
    }
}
