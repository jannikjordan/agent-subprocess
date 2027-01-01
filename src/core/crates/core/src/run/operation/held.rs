//! Turns whose prompt waits until the CLI is ready for it: it has kept every
//! image, or its usage passes the guard. Each takes the settled checks.

use crate::system::process::StartGate;
use crate::account::auth::AuthSource;
use crate::account::local_only::{admit_start, codex_start};
use crate::rules::local_only::refused;
use crate::providers::claude_session::guarded::Hold;
use crate::providers::claude_session::proof::Proof;
use crate::system::policy::LocalOnly;
use crate::account::auth::guard::probe_failed;
use crate::base::failure::{Error, Failure, Result};
use crate::providers::{
    Decoder, EventKind, Provider, Settings, claude_session, close_codex_environment, codex_app_server,
};
use crate::run::artifacts::Staging;
use crate::run::image_input::{self, validator};
use crate::system::process::{
    CHILD_ENVIRONMENT, Exit, Invocation, PromptWrite, RecordMode, Reply, Stop, check_deadline,
    restricted_environment,
};
use crate::wire::protocol::RunEvent;
use std::sync::{Arc, atomic::AtomicBool};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Mutex;

use super::{Run, compact};
use super::admission::{Readings, Settled};
use super::execute::{run_record, settle_plain};
use super::record::RunState;
use super::outcome::{FailureOrder, generation_run_result, image_run_result, settle_provider, usable_run_answer};

/// What the run loop needs from a held turn.
trait HeldPrompt: Send {
    /// The input that opens the CLI, without the prompt.
    fn start(&self) -> Vec<u8>;
    /// Set once the opening input is written completely. A proof asks for it.
    fn opening(&self) -> Option<Arc<AtomicBool>> {
        None
    }
    fn records(&self) -> RecordMode;
    /// Whether the prompt was sent.
    fn released(&self) -> bool;
    /// Give up on a turn that is still held. Returns whether the CLI has to stop.
    fn expire(&mut self) -> bool;

    /// The failure that explains why a child stopped with `code`.
    fn limited(&self, _code: &str, _decoder: &Decoder, _stop: &Stop) -> Option<Failure> {
        None
    }

    /// Whether an unsettled child of this turn is told as image cleanup.
    fn image_cleanup(&self) -> bool {
        true
    }

    fn unsettled(
        &self, run: Run<'_>, decoder: &Decoder, primary: Option<&Failure>, exit: Option<&Exit>,
        readings: &Readings,
    ) {
        if self.image_cleanup() {
            let expired = primary.and_then(|failure| self.limited(failure.code, decoder, run.stop));
            let classified = exit.and_then(|exit| image_run_result(decoder, self.released(), exit).err());
            let readings = readings.lock().unwrap().clone();
            run.cleanup.image_unsettled(expired.as_ref().or(primary).or(classified.as_ref()), readings);
        }
    }
}

impl HeldPrompt for claude_session::images::HeldTurn {
    fn start(&self) -> Vec<u8> {
        Self::start()
    }

    fn records(&self) -> RecordMode {
        RecordMode::LongJson(self.record_limit())
    }

    fn released(&self) -> bool {
        self.released()
    }

    fn expire(&mut self) -> bool {
        self.expire()
    }

    /// The run decoder has the failure that kept the prompt back.
    fn limited(&self, code: &str, decoder: &Decoder, stop: &Stop) -> Option<Failure> {
        let failed = code == "cancelled" && self.failed() && !stop.is_set();
        self.expiry_behind(code)
            .or_else(|| failed.then(|| decoder.error.clone().or_else(|| decoder.hint.clone()))?)
    }
}

/// Codex failures during the hold end the run at once.
impl<R: codex_app_server::held::Route + Send> HeldPrompt for codex_app_server::held::HeldTurn<R> {
    fn start(&self) -> Vec<u8> {
        Self::start()
    }

    fn records(&self) -> RecordMode {
        RecordMode::LongJson(self.route.record_limit())
    }

    fn released(&self) -> bool {
        self.released()
    }

    fn expire(&mut self) -> bool {
        self.expire()
    }

    fn limited(&self, code: &str, _: &Decoder, _: &Stop) -> Option<Failure> {
        self.expiry_behind(code)
    }

    // The cleanup report belongs to image input; a generation run settles
    // like any other run and then publishes nothing on a failure.
    fn image_cleanup(&self) -> bool {
        R::IMAGE_INPUT
    }
}

impl HeldPrompt for claude_session::guarded::GuardedTurn {
    fn start(&self) -> Vec<u8> {
        Self::start()
    }

    fn opening(&self) -> Option<Arc<AtomicBool>> {
        self.opening()
    }

    fn records(&self) -> RecordMode {
        RecordMode::StrictJson
    }

    fn released(&self) -> bool {
        self.released()
    }

    fn expire(&mut self) -> bool {
        Self::expire(self)
    }

    fn unsettled(&self, run: Run<'_>, _: &Decoder, primary: Option<&Failure>, _: Option<&Exit>, readings: &Readings) {
        // The cleanup report belongs to the usage guard.
        if self.guards_usage() && !self.released() {
            let readings = readings.lock().unwrap().clone();
            run.cleanup.probe_unsettled(primary.cloned().unwrap_or_else(probe_failed), readings);
        }
    }
}

/// Run a held turn until it ends, and give up on it if the CLI never gets to
/// the prompt. `record` handles one output record of the CLI.
async fn run_held<H: HeldPrompt>(
    run: Run<'_>,
    held: &mut H,
    (argv, cwd, gate): (&[OsString], &Path, StartGate),
    state: &mut RunState<'_>,
    on_started: Option<&mut dyn FnMut()>,
    readings: &Readings,
    mut record: impl FnMut(&mut H, &[u8], &mut RunState<'_>) -> std::result::Result<Reply, Failure>,
) -> Result<Exit> {
    let Run { stop, deadline, .. } = run;
    let invocation = Invocation {
        argv,
        cwd,
        input: held.start(),
        interactive: true,
        records: held.records(),
        label: hook_label!("run"),
    };
    let opened = held.opening();
    let turn = Mutex::new((held, state));
    let mut on_record = |line: &[u8]| {
        let mut turn = turn.lock().unwrap();
        let (held, state) = &mut *turn;
        let reply = record(held, line, state);
        state.retract_if_contradicted(reply.as_ref().err());
        reply
    };
    let settle = |primary: Option<&Failure>, exit: Option<&Exit>| {
        let turn = turn.lock().unwrap();
        turn.0.unsettled(run, &turn.1.decoder, primary, exit, readings);
    };
    let (hold, held_stop) = stop.own_channel();
    let prompt = PromptWrite { sent: Arc::clone(run.sent), whole_input: false };
    let child = Box::pin(crate::system::process::run_child_with_settlement(
        (invocation, gate.counting(prompt), opened), &mut on_record, &held_stop, deadline, on_started, &settle,
    ));
    image_input::within_acceptance(child, || turn.lock().unwrap().0.expire(), hold, stop).await
}

/// The last check before a held prompt is written: no stop, no timeout, and
/// readings that still pass the guard.
pub(super) fn admit_prompt(
    run: Run<'_>,
    settled: Settled,
) -> (Vec<OsString>, impl FnMut() -> std::result::Result<(), Failure> + Clone + Send + 'static, Readings) {
    let (stop, deadline) = (run.stop.clone(), run.deadline);
    let (command, mut gate, readings) = settled.into_parts();
    let admit = move || {
        if stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(deadline)?;
        gate.as_mut().map_or(Ok(()), |gate| gate())
    };
    (command, admit, readings)
}

/// Run an image turn that holds its prompt until the CLI has kept every image.
async fn run_image_turn<H: HeldPrompt>(
    run: Run<'_>,
    mut held: H,
    command: (&[OsString], &Path),
    readings: &Readings,
    state: &mut RunState<'_>,
    record: impl FnMut(&mut H, &[u8], &mut RunState<'_>) -> std::result::Result<Reply, Failure>,
) -> (H, Result<Exit>) {
    let writer = state.writer;
    let mut started = || writer.event(RunEvent::Plain(EventKind::Started, None));
    // The mode takes no images.
    let gate = StartGate::never_in_local_only(run.local_only, "This image run");
    let (argv, cwd) = command;
    let exit = run_held(run, &mut held, (argv, cwd, gate), state, Some(&mut started), readings, record).await;
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    let exit = exit.map_err(|error| {
        error.code().and_then(|code| held.limited(code, &state.decoder, run.stop)).map_or(error, Into::into)
    });
    (held, exit)
}

/// Send a prompt with images, to Claude in the task folder or to Codex in the
/// private folder, so that Codex learns no workspace path.
pub(super) async fn send_images(
    run: Run<'_>,
    (plan, settings, media): (Option<String>, &Settings<'_>, &[validator::Media]),
    (cwd, probe): (&Path, &Path),
    settled: Settled,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let (command, admit, readings) = admit_prompt(run, settled);
    let prompt = &request.prompt;
    let (released, exit) = match settings.provider {
        Provider::Claude => {
            let held = claude_session::images::HeldTurn::new(prompt, &request.images, media);
            let (held, exit) = run_image_turn(run, held, (&command, cwd), &readings, state, |held, line, state| {
                held.record(line, stop, deadline, admit.clone(), |line| state.record(line))
            }).await;
            (held.released(), exit)
        }
        Provider::Codex => {
            let held = codex_app_server::images::held_turn(
                plan.ok_or_else(image_input::unsupported)?,
                (settings.model, settings.effort), prompt, &request.images, media,
            ).naming(request.model_family.as_deref());
            let (held, exit) = run_image_turn(run, held, (&command, probe), &readings, state, |held, line, state| {
                held.record(line, stop, deadline, admit.clone(), |update| state.codex_turn(update))
            }).await;
            state.resolved_model = held.resolved_model().map(str::to_owned);
            (held.released(), exit)
        }
    };
    image_run_result(&state.decoder, released, &exit?).map_err(Into::into)
}

/// Send an image generation prompt and check the images it staged.
pub(super) async fn send_generation(
    run: Run<'_>,
    held: codex_app_server::held::HeldTurn<codex_app_server::image_generation::Generation>,
    probe: &Path,
    settled: Settled,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { stop, deadline, .. } = run;
    let (command, admit, readings) = admit_prompt(run, settled);
    let (mut held, exit) = run_image_turn(run, held, (&command, probe), &readings, state, |held, line, state| {
        held.record(line, stop, deadline, admit.clone(), |update| state.codex_turn(update))
    }).await;
    state.resolved_model = held.resolved_model().map(str::to_owned);
    // Whatever fails from here on also removes the staged images.
    let staging = held.route.take_staging();
    let checked = async {
        generation_run_result(&state.decoder, held.released(), &exit?)?;
        held.route.outcome(staging.is_some())?;
        let paths = staging.as_ref().map(Staging::paths).unwrap_or_default();
        validator::validate_outputs(&paths, probe, run.local_only, stop, deadline)
            .await
            .map_err(|failure| match failure.code {
                "cancelled" | "timeout" => failure,
                _ => codex_app_server::image_generation::invalid_image(),
            })?;
        Ok::<_, Error>(())
    }
    .await;
    // `finish` removes the staged files of a failed run after it chose
    // the error, so a note about a left over folder stays.
    state.staging = staging;
    checked
}

/// Run a Codex text turn on the isolated thread, in the private folder `probe`.
/// Its prompt waits until Codex has reported that everything is closed.
pub(super) async fn send_local_text(
    run: Run<'_>,
    held: codex_app_server::held::HeldTurn<codex_app_server::local_only::LocalText>,
    probe: &Path,
    settled: Settled,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { stop, deadline, .. } = run;
    let (command, admit, readings) = admit_prompt(run, settled);
    let gate = local_start(run.local_only, state);
    let mut held = held;
    let writer = state.writer;
    let mut started = || writer.event(RunEvent::Plain(EventKind::Started, None));
    let turn = run_held(run, &mut held, (&command, probe, gate), state, Some(&mut started), &readings,
        |held, line, state| {
            let reply = held.record(line, stop, deadline, admit.clone(), |update| state.codex_turn(update));
            state.check_answered_schema(stop, deadline);
            reply
        });
    // No thread gets a place to run in, a resumed one included. The mode has
    // this for its whole run.
    let exit = match run.local_only {
        LocalOnly::Off => {
            let mut env = restricted_environment();
            close_codex_environment(&mut env);
            CHILD_ENVIRONMENT.scope(env, turn).await
        }
        _ => turn.await,
    };
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    state.resolved_model = held.resolved_model().map(str::to_owned);
    let exit = exit.map_err(|error| {
        error.code().and_then(|code| held.limited(code, &state.decoder, stop)).map_or(error, Into::into)
    })?;
    if !held.released() {
        return Err(ended_unproven(&state.decoder, &exit).into());
    }
    // As on Claude's route: a record lost at the end can contradict the proof.
    if let Some(failure) = cut_short(&exit, true) {
        return Err(failure.into());
    }
    if run.request.compact {
        return compact::settle(run, compact::Shown::codex(held.compacted()), state, exit);
    }
    settle_plain(run, state, exit).await
}

/// A Codex that ended before it proved everything. A timeout and a sign-in
/// failure stand; a switch the CLI does not know is named.
fn ended_unproven(decoder: &Decoder, exit: &Exit) -> Failure {
    if let Some(failure) = exit.incomplete() {
        return failure;
    }
    if let Some(switch) = crate::providers::unknown_required_switch(&exit.stderr) {
        return crate::rules::local_only::unknown_switch("This run", switch);
    }
    decoder.recognize_run_stderr(&exit.stderr)
        .unwrap_or_else(|| refused("This run", "Codex ended before it proved that everything is closed"))
}

/// The start of a process of the mode, whose resumed chat is confirmed right
/// before it: on the spawner thread, so that nothing comes between.
fn local_start(local_only: LocalOnly, state: &RunState<'_>) -> StartGate {
    let start = codex_start(local_only);
    match state.chat.clone() {
        Some(chat) => start.and(Box::new(move || chat.confirm())),
        None => start,
    }
}

/// Run a Claude prompt that its own process holds until the usage guard
/// passes, until it proved "local calls only", or both. The started event
/// follows the delivery of the prompt, not the process start.
pub(super) async fn send_held(
    run: Run<'_>,
    (command, hold, readings): (Vec<OsString>, Hold, Readings),
    cwd: &Path,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { stop, deadline, local_only, .. } = run;
    let usage = matches!(hold, Hold::Usage(_));
    let key = run.request.auth.key();
    // The mode refused a key before. Its proof comes first all the same.
    let proof = match key {
        _ if run.request.compact => Some(Proof::compact(&command, local_only != LocalOnly::Off)),
        Some(_) if local_only == LocalOnly::Off => Some(Proof::api_key(&command)),
        _ => (local_only != LocalOnly::Off).then(|| Proof::local_only(&command)),
    };
    let proving = proof.is_some();
    let unproven = proof.as_ref().map(Proof::unproven);
    let admitted = admit_start(local_only, "This Claude run", cwd, stop, deadline).await?;
    // The chat of the mode is checked at the same place, right before the
    // process: on the spawner thread, so that nothing comes between.
    let gate = match state.chat.clone() {
        Some(chat) => admitted.and(Box::new(move || chat.confirm())),
        None => admitted,
    };
    let mut held = claude_session::guarded::GuardedTurn::new(hold, proof, &run.request.prompt);
    if let Some(session) = run.request.resume_session_id.as_deref().filter(|_| run.request.compact) {
        held = held.compacting(session);
    }
    let env = if usage {
        claude_session::guarded::environment(restricted_environment())
    } else {
        restricted_environment()
    };
    let writer = state.writer.clone();
    let turn = run_held(run, &mut held, (&command, cwd, gate), state, None, &readings, |held, line, state| {
        let writer = writer.clone();
        held.record(
            line,
            move || writer.event(RunEvent::Plain(EventKind::Started, None)),
            |line| run_record(state, line, stop, deadline),
        )
    });
    // A run with a key takes no usage guard, so the key's environment is whole.
    let exit = match key {
        Some(key) => key.holding(turn).await,
        None => CHILD_ENVIRONMENT.scope(env, turn).await,
    };
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    if held.verified() {
        state.auth_source = Some(if key.is_some() { AuthSource::ApiKey } else { AuthSource::Subscription });
    }
    // A refusal that contradicts the proof stands as it is: it takes a resumed
    // chat's entry away, and it names the rule.
    let contradicted = matches!(&exit, Err(crate::base::failure::Error::Fail(failure))
        if failure.contradicts_the_proof());
    if held.expired() && !contradicted {
        return Err(unproven.unwrap_or_else(probe_failed).into());
    }
    let exit = exit?;
    if !held.released() {
        return Err(unproven.unwrap_or_else(probe_failed).into());
    }
    if let Some(failure) = cut_short(&exit, usage || proving) {
        return Err(failure.into());
    }
    if run.request.compact {
        return compact::settle(run, compact::Shown::claude(held.compaction()), state, exit);
    }
    if !usage {
        return settle_plain(run, state, exit).await;
    }
    settle_provider(&state.decoder, &exit, None, usable_run_answer(&state.decoder), FailureOrder::Plain)
        .map_err(Into::into)
}

/// A monitored or proven run needs complete output: a later record can contradict.
fn cut_short(exit: &Exit, monitored: bool) -> Option<crate::base::failure::Failure> {
    exit.incomplete().filter(|_| monitored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::Output;

    #[test]
    fn a_monitored_run_takes_no_incomplete_output() {
        for (output, complete) in [(Output::Complete, true), (Output::CutOff, false), (Output::LeftOpen, false)] {
            let exit = Exit { code: 0, stderr: String::new(), output };
            assert_eq!(cut_short(&exit, true).is_none(), complete, "{output:?}");
            assert!(cut_short(&exit, false).is_none(), "{output:?}");
        }
    }
}
