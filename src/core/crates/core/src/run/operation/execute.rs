//! One run, from the checked frame to the provider's verdict: check the
//! request, prepare its launch, admit the CLI and account, settle the usage
//! guard, and only then send the prompt.

use crate::system::process::StartGate;
use crate::base::failure::{Error, Failure, Result};
use crate::providers::{
    EventKind, FileOperand, Launch, Provider, RunLaunch, Session, claude_launch, claude_session, codex_app_server,
    config_path, run_launch,
};
use crate::rules::evidence::RunOptIn;
use crate::system::policy::LocalOnly;
use crate::providers::claude_session::guarded::Hold;
use crate::providers::restrict_launch;
use crate::run::image_input::{self, validator};
use crate::system::platform::TemporaryDirectory;
use crate::system::process::{
    Exit, InputGate, Invocation, PromptWrite, RecordMode, Reply, Stop, check_deadline,
};
use std::sync::Arc;
use tokio::time::Instant;
use crate::wire::protocol::{RunEvent, RunFrame};
use std::path::Path;

use super::admission::{Cleared, ImageRoute, Settled, Usage, admit, reads_own_usage, usage_guard};
use super::held::{admit_prompt, send_generation, send_held, send_images, send_local_text};
use crate::account::auth::guard::probe_failed;
use crate::rules::local_only::{refused, without_the_mode};
use crate::system::process::restricted_environment;
use super::record::{RunState, SchemaRun};
use super::request::{self, Checked, OptIn};
use super::outcome::{FailureOrder, settle_provider, usable_run_answer};
use super::{Run, probe_directory};
#[cfg(test)]
use super::TEST_RUN_DELAY;

/// The launch of a run and everything it carries to the prompt.
pub(super) struct Prepared<'a> {
    pub(super) session: Session<'a>,
    pub(super) image_route: Option<ImageRoute>,
    media: Option<Vec<validator::Media>>,
    /// Template images go to Codex without their ancillary chunks.
    templates: Option<Vec<image_input::Image>>,
    /// The private folder the probes and Codex image turns run in.
    pub(super) probe: TemporaryDirectory,
    pub(super) launch: Launch,
    pub(super) schema_operand: Option<FileOperand>,
    /// Where `codex exec` takes the ID of a short name.
    pub(super) model_operand: Option<FileOperand>,
}

pub(super) async fn execute(
    run: Run<'_>,
    state: &mut RunState<'_>,
    image_route: Option<ImageRoute>,
) -> Result<()> {
    let Run { request, stop, deadline, local_only, .. } = run;
    // A late frame times out before anything else is checked, so it never
    // reports a settings or path error.
    check_deadline(deadline)?;
    #[cfg(test)]
    if let Ok(delay) = TEST_RUN_DELAY.try_with(|delay| *delay) {
        // Exercise the real run deadline without depending on a child process clock.
        return crate::system::process::before_stop(tokio::time::sleep(delay), stop, deadline)
            .await
            .map_err(Into::into);
    }
    let mut checked = request::check(request)?;
    if let Some(config) = &request.app_tools {
        // Keep the control-stream driver off the legacy run futures' stack.
        return Box::pin(claude_session::app_tools::run(
            request, config, checked.cwd(),
            (&mut state.decoder, &mut state.auth_source, &mut state.private_file),
            state.writer, (local_only, stop), deadline,
        )).await;
    }
    let mut prepared = prepare(run, &mut checked, image_route, state).await?;
    let admitted = admit(run, &checked, &prepared, state).await?;
    let cleared = admitted.clear(run, &checked, &mut prepared, state).await?;
    Box::pin(exchange(run, &checked, &prepared, cleared, state)).await
}

/// Select the launch, validate the images and set up the opt-in of the run.
async fn prepare<'a>(
    run: Run<'a>,
    checked: &mut Checked<'a>,
    image_route: Option<ImageRoute>,
    state: &mut RunState<'_>,
) -> Result<Prepared<'a>> {
    let Run { request, stop, deadline, cleanup, local_only, .. } = run;
    let selection = match checked.selection() {
        Some(selection) => selection,
        None => match RunLaunch::select(request, false)? {
            RunLaunch::Restricted(permission, session) => (permission, session),
            RunLaunch::Configured => return Err(Failure::invalid_frame().into()),
        },
    };
    let (_, session) = selection;
    // A route without a usage check is refused before any image or launch work.
    usage_guard(request)?;
    let generation = checked.generation().is_some();
    let media = if image_route.is_some() {
        Some(validator::validate(&request.images, generation, checked.cwd(), run.local_only, stop, deadline, cleanup).await?)
    } else {
        None
    };
    let templates = (generation && media.is_some()).then(|| validator::without_ancillary(&request.images));
    let probe = probe_directory(request.provider)?;
    let settings = checked.settings();
    if isolated_codex(run) {
        let _ = run.private.set(probe.path().to_owned());
    }
    let mut launch = if isolated_codex(run) {
        codex_app_server::local_only::launch(config_path(probe.path())?)
    } else if generation {
        codex_app_server::image_generation::launch(config_path(probe.path())?, image_route.is_some())
    } else if image_route.is_some() {
        image_launch(request.provider, settings.model, settings.effort, probe.path())?
    } else if reads_own_usage(request) || holds_for_proof(run) {
        // Only the stream-json input holds the prompt until Claude answered.
        claude_launch(selection.0, settings.model, settings.effort, "stream-json", selection.1)
    } else {
        run_launch(settings, checked.cwd(), selection)?
    };
    if request.compact {
        crate::providers::allow_compact_command(&mut launch);
    }
    if request.provider == Provider::Claude {
        restrict_launch(&mut launch, local_only);
        // A compaction rewrites a stored chat: nothing unexpected may pass.
        if local_only != LocalOnly::Off || request.compact {
            state.decoder.require_closed();
        }
    }
    if let Some(max_turns) = request.max_turns {
        crate::rules::turn_limit::add_to_launch(&mut launch, max_turns);
    }
    if request.native_web_search {
        launch.enable_claude_web_search(selection.0);
        state.decoder.require_web_search();
    }
    let schema_operand = set_up_opt_in(run, checked, &mut launch, state);
    // Held Codex turns resolve the name from the catalog they read themselves.
    let holds_catalog = generation || image_route.is_some() || isolated_codex(run);
    let model_operand = (request.model_family.is_some() && !holds_catalog)
        .then(|| launch.add_model_operand());
    Ok(Prepared { session, image_route, media, templates, probe, launch, schema_operand, model_operand })
}

/// Set up what the run asks for beyond text, and return the place of a schema
/// that the launch takes as an argument.
fn set_up_opt_in(
    run: Run<'_>,
    checked: &mut Checked<'_>,
    launch: &mut Launch,
    state: &mut RunState<'_>,
) -> Option<FileOperand> {
    let provider = run.request.provider;
    match checked.take_opt_in()? {
        OptIn::Schema(schema) => {
            state.schema = Some(SchemaRun::new(schema));
            state.decoder.enable_output_schema();
            // The held App Server turn takes the schema with the prompt.
            (!isolated_codex(run)).then(|| launch.add_output_schema(provider))
        }
        OptIn::Reports(spec) => {
            launch.add_reports(provider, &spec);
            state.decoder.enable_reports(spec);
            None
        }
        // The isolated Codex thread streams without an option.
        OptIn::AnswerDeltas if isolated_codex(run) => None,
        OptIn::AnswerDeltas => {
            launch.add_opt_in_option(provider, RunOptIn::AnswerDeltas);
            None
        }
    }
}

/// Whether a Claude process has to prove its setup before it gets the prompt.
fn holds_for_proof(run: Run<'_>) -> bool {
    run.request.provider == Provider::Claude
        && (run.local_only != LocalOnly::Off || run.request.auth.key().is_some() || run.request.compact)
}

/// What a run asks for that Codex only offers on the isolated thread.
pub(super) fn isolated_feature(request: &RunFrame) -> Option<&'static str> {
    match (request.compact, request.answer_deltas) {
        (true, _) => Some("compact()"),
        (_, true) => Some("answer_deltas=True"),
        _ => None,
    }
}

/// Whether a Codex run takes the isolated thread: every one of "local calls
/// only", and one that asks for live text or for `compact()`.
pub(super) fn isolated_codex(run: Run<'_>) -> bool {
    run.request.provider == Provider::Codex
        && (run.local_only != LocalOnly::Off || isolated_feature(run.request).is_some())
}

/// The held turn of one run on the isolated thread.
fn isolated_turn(
    run: Run<'_>,
    checked: &Checked<'_>,
    probe: &Path,
    plan: Option<String>,
    (session, schema): (Session<'_>, Option<&SchemaRun>),
) -> Result<codex_app_server::held::HeldTurn<codex_app_server::local_only::LocalText>> {
    let chat = match session {
        Session::Ephemeral => codex_app_server::local_only::Chat::Ephemeral,
        Session::Persistent => codex_app_server::local_only::Chat::Persistent,
        Session::Resume(id) => codex_app_server::local_only::Chat::Resume(id.to_owned()),
    };
    let environment = restricted_environment();
    let account_folder = Provider::Codex
        .store(&environment, checked.cwd())
        .ok_or_else(|| refused("This run", "the account folder cannot be determined"))?;
    let settings = checked.settings();
    let output_schema = schema
        .map(|schema| serde_json::from_str(schema.schema.compact()).map_err(|_| Failure::invalid_frame()))
        .transpose()?;
    let private = config_path(probe)?;
    let (live_text, compact) = (run.request.answer_deltas, run.request.compact);
    let thread = codex_app_server::local_only::Run {
        chat, private, account_folder, environment, output_schema, live_text, compact,
    };
    Ok(codex_app_server::local_only::held_turn(
        plan.ok_or_else(probe_failed)?,
        (settings.model, settings.effort),
        &run.request.prompt,
        thread,
    )
    .naming(run.request.model_family.as_deref()))
}

/// Send the prompt the way the run holds it, and judge how the CLI ended.
async fn exchange(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    cleared: Cleared,
    state: &mut RunState<'_>,
) -> Result<()> {
    let (plan, usage) = cleared.into_parts();
    let settled = match usage {
        Usage::Claude(own) => {
            let (command, policy) = own.into_parts();
            let readings = Arc::clone(&policy.readings);
            let hold = Hold::Usage(Box::new(policy));
            let held = (command, hold, readings);
            return Box::pin(send_held(run, held, checked.cwd(), state)).await;
        }
        Usage::Open(settled) => settled,
    };
    if holds_for_proof(run) {
        let (command, mut admit, readings) = admit_prompt(run, settled);
        let gate: InputGate = Box::new(move || admit());
        let held = (command, Hold::Gate(gate), readings);
        return Box::pin(send_held(run, held, checked.cwd(), state)).await;
    }
    let probe = prepared.probe.path();
    if isolated_codex(run) {
        let turn = (prepared.session, state.schema.as_ref());
        let held = isolated_turn(run, checked, probe, plan, turn)
            .map_err(|error| outside_the_mode(run, error))?;
        let sent = Box::pin(send_local_text(run, held, probe, settled, state)).await;
        return sent.map_err(|error| outside_the_mode(run, error));
    }
    match (checked.generation(), prepared.media.as_deref()) {
        (Some(destination), media) => {
            let held = codex_app_server::image_generation::held_turn(
                plan.ok_or_else(image_input::unsupported)?,
                (checked.settings().model, checked.settings().effort), &run.request.prompt, config_path(probe)?,
                destination, prepared.templates.as_deref().zip(media),
            ).naming(run.request.model_family.as_deref());
            Box::pin(send_generation(run, held, probe, settled, state)).await
        }
        (None, Some(media)) => {
            let turn = (plan, checked.settings(), media);
            Box::pin(send_images(run, turn, (checked.cwd(), probe), settled, state)).await
        }
        (None, None) => send_plain(run, checked.cwd(), settled, state).await,
    }
}

/// Without the mode, a refusal of the isolated thread names what asked for it.
fn outside_the_mode(run: Run<'_>, error: Error) -> Error {
    match error {
        Error::Fail(failure) if run.local_only == LocalOnly::Off => {
            without_the_mode(failure, isolated_feature(run.request).unwrap_or("This run")).into()
        }
        error => error,
    }
}

/// The prompt is the CLI's whole input.
async fn send_plain(
    run: Run<'_>,
    cwd: &Path,
    settled: Settled,
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let writer = state.writer;
    let mut started = || writer.event(RunEvent::Plain(EventKind::Started, None));
    let (command, gate, readings) = settled.into_parts();
    // The readings must still hold when the process starts.
    // A Claude run of the mode is held and never comes here.
    let start = StartGate::never_in_local_only(run.local_only, "This run");
    let gate = match gate {
        Some(gate) => start.and(Box::new(gate)),
        None => start,
    };
    let invocation = Invocation {
        argv: &command,
        cwd,
        input: request.prompt.as_bytes().to_vec(),
        interactive: false,
        records: if request.native_web_search { RecordMode::StrictJson } else { RecordMode::Json },
        label: hook_label!("run"),
    };
    let mut on_record = |record: &[u8]| run_record(state, record, stop, deadline);
    let prompt = PromptWrite { sent: Arc::clone(run.sent), whole_input: true };
    let exit = crate::system::process::run_child(
        (invocation, gate.counting(prompt)), &mut on_record, stop, deadline, Some(&mut started),
    ).await;
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    settle_plain(run, state, exit?).await
}

/// One output record of a run whose prompt is the whole input.
pub(super) fn run_record(
    state: &mut RunState<'_>,
    record: &[u8],
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<Reply, Failure> {
    if state.schema.is_some() {
        state.record_schema(record, stop, deadline)
    } else {
        state.record(record)
    }
}

/// Judge how a CLI that got such a prompt ended.
pub(super) async fn settle_plain(run: Run<'_>, state: &mut RunState<'_>, exit: Exit) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let decoder = &state.decoder;
    if let Some(schema) = &mut state.schema {
        state.structured_output = Some(
            schema
                .settle(request.provider, decoder, exit, stop, deadline)
                .await?,
        );
        return Ok(());
    }
    // A terminal result decoded within the budget stands, however the
    // drain ended on legacy routes. A monitored run needs complete output
    // because a later record can still report a forbidden tool.
    if let Some(failure) = exit.incomplete()
        && (request.native_web_search || request.max_turns.is_some() || !decoder.terminal)
    {
        return Err(failure.into());
    }
    if decoder.turn_cutoff {
        return Err(if exit.code == 1 {
            Failure::new("limit_turns", "Claude reached the requested turn limit.")
        } else {
            Failure::protocol("Claude reported a turn cutoff with an unexpected exit status.")
        }.into());
    }
    settle_provider(
        decoder,
        &exit,
        None,
        usable_run_answer(decoder),
        FailureOrder::Plain,
    )?;
    Ok(())
}

pub(super) fn image_launch(
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
    private: &Path,
) -> std::result::Result<Launch, Failure> {
    Ok(match provider {
        Provider::Claude => claude_session::images::launch(model, effort),
        Provider::Codex => codex_app_server::images::launch(config_path(private)?),
    })
}
