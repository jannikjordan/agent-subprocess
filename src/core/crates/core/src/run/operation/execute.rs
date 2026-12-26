//! One run, from the checked frame to the provider's verdict: check the
//! request, prepare its launch, admit the CLI and account, settle the usage
//! guard, and only then send the prompt.

use crate::base::failure::{Failure, Result};
use crate::providers::{
    EventKind, FileOperand, Launch, Provider, RunLaunch, Session, claude_launch, claude_session, codex_app_server,
    config_path, run_launch,
};
use crate::rules::evidence::RunOptIn;
use crate::rules::usage_headroom::{self, Guard, Route as GuardRoute};
use crate::run::image_input::{self, validator};
use crate::system::claims::Store;
use crate::system::platform::TemporaryDirectory;
use crate::system::platform::schema_file::{PrivateFile, SCHEMA_FILE};
use crate::system::process::{Invocation, check_deadline, command, restricted_environment};
use crate::wire::protocol::{RunEvent};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use super::admission::{Admitted, Cleared, Gate, ImageRoute, Readings, Usage, admit, reads_own_usage};
use super::held::{send_generation, send_images, send_own_usage};
use super::record::{RunState, SchemaRun};
use super::request::{self, Checked, OptIn};
use super::outcome::{FailureOrder, settle_provider, usable_run_answer};
use super::{Run, probe_directory};
#[cfg(test)]
use super::TEST_RUN_DELAY;

/// The launch of a run and everything it carries to the prompt.
struct Prepared<'a> {
    session: Session<'a>,
    guard: Option<(&'a Guard, GuardRoute)>,
    media: Option<Vec<validator::Media>>,
    /// Template images go to Codex without their ancillary chunks.
    templates: Option<Vec<image_input::Image>>,
    /// The private folder the probes and Codex image turns run in.
    probe: TemporaryDirectory,
    launch: Launch,
    schema_operand: Option<FileOperand>,
}

pub(super) async fn execute(
    run: Run<'_>,
    state: &mut RunState<'_>,
    image_route: Option<ImageRoute>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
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
            request, config, &checked.cwd,
            (&mut state.decoder, &mut state.auth_source, &mut state.private_file),
            state.writer, stop, deadline,
        )).await;
    }
    let mut prepared = prepare(run, &mut checked, image_route, state).await?;
    let admitted = admit(
        run,
        &checked,
        &prepared.launch,
        prepared.probe.path(),
        prepared.guard.as_ref().map(|(_, route)| route),
        image_route,
        state,
    )
    .await?;
    let command = command_line(run, &checked, &mut prepared, &admitted, state).await?;
    let cleared = admitted.clear(run, &checked, prepared.guard.clone(), prepared.probe.path(), state).await?;
    Box::pin(exchange(run, &checked, &prepared, cleared, &command, state)).await
}

/// Select the launch, validate the images and set up the opt-in of the run.
async fn prepare<'a>(
    run: Run<'a>,
    checked: &mut Checked<'a>,
    image_route: Option<ImageRoute>,
    state: &mut RunState<'_>,
) -> Result<Prepared<'a>> {
    let Run { request, stop, deadline, cleanup } = run;
    let selection = match &checked.opt_in {
        Some((selection, _)) => *selection,
        None => match RunLaunch::select(request, false)? {
            RunLaunch::Restricted(permission, session) => (permission, session),
            RunLaunch::Configured => return Err(Failure::invalid_frame().into()),
        },
    };
    let (_, session) = selection;
    let guard = match &request.usage_guard {
        Some(guard) => Some((guard, GuardRoute::select(request.provider).ok_or_else(usage_headroom::unsupported)?)),
        None => None,
    };
    let generation = checked.generation.is_some();
    let media = if image_route.is_some() {
        Some(validator::validate(&request.images, generation, &checked.cwd, stop, deadline, cleanup).await?)
    } else {
        None
    };
    let templates = (generation && media.is_some()).then(|| validator::without_ancillary(&request.images));
    let probe = probe_directory(request.provider)?;
    let settings = &checked.settings;
    let mut launch = if generation {
        codex_app_server::image_generation::launch(config_path(probe.path())?, image_route.is_some())
    } else if image_route.is_some() {
        image_launch(request.provider, settings.model, settings.effort, probe.path())?
    } else if reads_own_usage(request) {
        claude_launch(selection.0, settings.model, settings.effort, "stream-json", selection.1)
    } else {
        run_launch(settings, &checked.cwd, selection)?
    };
    if let Some(max_turns) = request.max_turns {
        crate::rules::turn_limit::add_to_launch(&mut launch, max_turns);
    }
    if request.native_web_search {
        launch.enable_claude_web_search(selection.0);
        state.decoder.require_web_search();
    }
    let schema_operand = match checked.opt_in.take() {
        Some((_, OptIn::Schema(schema))) => {
            state.schema = Some(SchemaRun::new(schema));
            state.decoder.enable_output_schema();
            Some(launch.add_output_schema(request.provider))
        }
        Some((_, OptIn::Reports(spec))) => {
            launch.add_reports(request.provider, &spec);
            state.decoder.enable_reports(spec);
            None
        }
        Some((_, OptIn::AnswerDeltas)) => {
            launch.add_opt_in_option(request.provider, RunOptIn::AnswerDeltas);
            None
        }
        None => None,
    };
    Ok(Prepared { session, guard, media, templates, probe, launch, schema_operand })
}

/// Claim a resumed session and complete the command of the admitted CLI.
async fn command_line(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &mut Prepared<'_>,
    admitted: &Admitted,
    state: &mut RunState<'_>,
) -> Result<Vec<OsString>> {
    let Run { request, stop, deadline, .. } = run;
    let cwd = &checked.cwd;
    if let Session::Resume(id) = prepared.session {
        let provider = request.provider;
        // run_child uses the same cached restricted launch environment.
        let store = Store::new(provider, provider.store(&restricted_environment(), cwd));
        state.claim = Some(store.claim(id, true, stop, deadline).await?);
    }
    let mut command = command(&admitted.argv, prepared.launch.argv());
    if let (Some(schema), Some(operand)) = (&state.schema, prepared.schema_operand.take()) {
        let value = match request.provider {
            Provider::Claude => std::ffi::OsStr::new(schema.schema.compact()),
            Provider::Codex => state
                .private_file
                .insert(PrivateFile::new(&SCHEMA_FILE, cwd, schema.schema.compact().as_bytes())?)
                .path_for_launch()?
                .as_os_str(),
        };
        operand.bind(&mut command[admitted.argv.len()..], value);
    }
    Ok(command)
}

/// Send the prompt the way the run holds it, and judge how the CLI ended.
async fn exchange(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    cleared: Cleared,
    command: &[OsString],
    state: &mut RunState<'_>,
) -> Result<()> {
    let Cleared { plan, usage, readings, .. } = cleared;
    let gate = match usage {
        Usage::Claude(policy) => {
            return Box::pin(send_own_usage(run, *policy, readings, command, &checked.cwd, state)).await;
        }
        Usage::Open(gate) => gate,
    };
    let probe = prepared.probe.path();
    match (&checked.generation, prepared.media.as_deref()) {
        (Some(destination), media) => {
            let held = codex_app_server::image_generation::held_turn(
                plan.ok_or_else(image_input::unsupported)?,
                (checked.settings.model, checked.settings.effort), &run.request.prompt, config_path(probe)?,
                destination, prepared.templates.as_deref().zip(media),
            );
            Box::pin(send_generation(run, held, command, probe, (gate, readings), state)).await
        }
        (None, Some(media)) => {
            let turn = (plan, &checked.settings, media);
            Box::pin(send_images(run, turn, command, (&checked.cwd, probe), (gate, readings), state)).await
        }
        (None, None) => send_plain(run, command, &checked.cwd, (gate, readings), state).await,
    }
}

/// The prompt is the CLI's whole input.
async fn send_plain(
    run: Run<'_>,
    command: &[OsString],
    cwd: &Path,
    (gate, readings): (Option<Gate>, Readings),
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let writer = state.writer;
    let mut started = || writer.event(RunEvent::Plain(EventKind::Started, None));
    let invocation = Invocation {
        argv: command,
        cwd,
        input: request.prompt.as_bytes().to_vec(),
        interactive: false,
        records: if request.native_web_search {
            crate::system::process::RecordMode::StrictJson
        } else {
            crate::system::process::RecordMode::Json
        },
        label: hook_label!("run"),
    };
    let mut on_record = |record: &[u8]| {
        if state.schema.is_some() {
            state.record_schema(record, stop, deadline)
        } else {
            state.record(record)
        }
    };
    let admitted = Arc::clone(&readings);
    let gate = gate.map(|(guard, admission)| -> crate::system::process::InputGate {
        // The readings must still hold when the process starts.
        Box::new(move || admission.admit(&guard, &mut admitted.lock().unwrap()))
    });
    let exit = crate::system::process::run_child_gated(
        invocation, &mut on_record, stop, deadline, Some(&mut started), gate,
    ).await;
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    let exit = exit?;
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
