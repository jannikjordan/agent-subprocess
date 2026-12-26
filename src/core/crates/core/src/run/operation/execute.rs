//! One run, from the checked frame to the provider's verdict.

use super::*;

pub(super) async fn execute(
    request: &RunFrame,
    state: &mut RunState<'_>,
    stop: &Stop,
    deadline: Instant,
    image_route: Option<ImageRoute>,
    cleanup: &RunCleanup<'_>,
) -> Result<()> {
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
    if let Some(failure) = &request.selector_failure
        && (request.max_turns.is_none() || failure.code != "unsupported_setting")
    {
        return Err(failure.as_ref().clone().into());
    }
    if request.model_family.is_some() {
        return Err(Failure::new(
            crate::rules::model_catalog::UNAVAILABLE,
            "Codex family selectors require a configured ephemeral run. Use a literal model ID for restricted runs.",
        ).into());
    }
    let platform = check_platform()?;
    if request.max_turns.is_some() {
        crate::rules::turn_limit::check(request, platform)?;
        if let Some(failure) = &request.selector_failure {
            return Err(crate::rules::turn_limit::unsupported(failure.message.clone()).into());
        }
    }
    let settings = Settings {
        provider: request.provider,
        model: request.selection.model.as_deref(),
        effort: request.selection.effort.as_deref(),
        permissions: &request.permissions,
        persistent: request.persistent,
        resume_session_id: request.resume_session_id.as_deref(),
    };
    let features: Vec<&str> = [
        (request.output_schema.is_some(), "output_schema"),
        (request.reports.is_some(), "reports"),
        (request.answer_deltas, "answer_deltas"),
    ]
    .into_iter()
    .filter_map(|(present, name)| present.then_some(name))
    .collect();
    let opt_in = if features.is_empty() || request.app_tools.is_some() {
        None
    } else {
        let selection = select_run(&settings, true)?;
        if let Some(failure) = run_mode_refusal(
            &features,
            request.provider,
            platform,
            selection,
            request.executable.as_deref(),
        ) {
            return Err(failure.into());
        }
        let compiled = OptIn::compile(request)?;
        crate::providers::validate_model_effort(settings.provider, settings.model, settings.effort)?;
        Some((selection, compiled))
    };
    let cwd = platform::resolve(Path::new(&request.cwd))
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| Failure::new("invalid_request", "Choose an existing working directory."))?;
    let prompt = &request.prompt;
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(Failure::new("invalid_request", "The prompt exceeds the 1 MiB limit.").into());
    }
    if prompt.chars().all(is_python_space) || prompt.contains('\0') {
        return Err(Failure::new(
            "invalid_request",
            "Supply a nonempty prompt without NUL characters.",
        )
        .into());
    }
    check_executable(request.executable.as_deref())?;
    // A selector failure returned above, so a destination means the tool is allowed.
    let generation = request.artifact_dir.as_deref().map(|path| {
        crate::run::artifacts::destination(Path::new(path)).ok_or_else(|| {
            Failure::new("invalid_request", "Choose an existing artifact_dir with an absolute path.")
                .with_native_tool("image_generation", "invalid", "Create the directory first.")
        })
    }).transpose()?;
    if let Some(config) = &request.app_tools {
        // Keep the control-stream driver off the legacy run futures' stack.
        return Box::pin(claude_session::app_tools::run(
            request, config, &cwd,
            (&mut state.decoder, &mut state.auth_source, &mut state.private_file),
            state.writer, stop, deadline,
        )).await;
    }
    let selection = match &opt_in {
        Some((selection, _)) => *selection,
        None => match crate::providers::RunLaunch::select(request, false)? {
            crate::providers::RunLaunch::Restricted(permission, session) => (permission, session),
            crate::providers::RunLaunch::Configured => return Err(Failure::invalid_frame().into()),
        },
    };
    let (_, session) = selection;
    let guard = match &request.usage_guard {
        Some(guard) => Some((guard, GuardRoute::select(request.provider).ok_or_else(usage_headroom::unsupported)?)),
        None => None,
    };
    let media = if image_route.is_some() {
        Some(validator::validate(&request.images, generation.is_some(), &cwd, stop, deadline, cleanup).await?)
    } else {
        None
    };
    // Template images go to Codex without their ancillary chunks.
    let templates = generation.as_ref().and(media.as_ref())
        .map(|_| validator::without_ancillary(&request.images));
    let probe = probe_directory(request.provider)?;
    let mut run = if generation.is_some() {
        codex_app_server::image_generation::launch(config_path(probe.path())?, image_route.is_some())
    } else if image_route.is_some() {
        image_launch(request.provider, settings.model, settings.effort, probe.path())?
    } else if reads_own_usage(request) {
        claude_launch(selection.0, settings.model, settings.effort, "stream-json", selection.1)
    } else {
        run_launch(&settings, &cwd, selection)?
    };
    if let Some(max_turns) = request.max_turns {
        crate::rules::turn_limit::add_to_launch(&mut run, max_turns);
    }
    if request.native_web_search {
        run.enable_claude_web_search(selection.0);
        state.decoder.require_web_search();
    }
    let schema_operand = match opt_in {
        Some((_, OptIn::Schema(schema))) => {
            state.schema = Some(SchemaRun::new(schema));
            state.decoder.enable_output_schema();
            Some(run.add_output_schema(request.provider))
        }
        Some((_, OptIn::Reports(spec))) => {
            run.add_reports(request.provider, &spec);
            state.decoder.enable_reports(spec);
            None
        }
        Some((_, OptIn::AnswerDeltas)) => {
            run.add_opt_in_option(request.provider, RunOptIn::AnswerDeltas);
            None
        }
        None => None,
    };
    let mut plan = None;
    let argv = {
        let account = account_launch(request.provider, probe.path())?;
        let usage = if request.usage_guard.is_some() { usage_launches(request.provider) } else { Vec::new() };
        let launches: Vec<_> = [&account, &run].into_iter().chain(&usage).collect();
        let installation = find_installation(
            request.provider,
            platform,
            request.executable.as_deref(),
            &launches,
            probe.path(),
            stop,
            deadline,
        )
        .await
        .map_err(|error| {
            if request.max_turns.is_some()
                && matches!(error.code(), Some("unsupported_setting" | "protocol_error"))
            {
                return crate::rules::turn_limit::unsupported(error.into_failure().message).into();
            }
            error
        })?;
        if let Some(problem) = &installation.problem {
            if request.max_turns.is_some() {
                return Err(crate::rules::turn_limit::unsupported(problem.clone()).into());
            }
            let failure = Failure::new("unsupported_setting", problem);
            return Err(if request.native_web_search {
                failure.with_native_tool(
                    "web_search",
                    "capability_missing",
                    "Select a Claude CLI with --tools and --allowedTools.",
                )
            } else if generation.is_some() {
                generation_unavailable(failure)
            } else {
                failure
            }
            .into());
        }
        if generation.is_some()
            && let Some(minimum) = crate::rules::run_rules::native_tool_minimum(
                codex_app_server::image_generation::TOOL, request.provider.name(), platform.name())
        {
            installation.require_version(minimum, "Image generation").await
                .map_err(|error| generation_unavailable(error.into_failure()))?;
        }
        if let Some(route) = image_route {
            installation.require_image_version(route.minimum).await?;
        } else if let Some((_, route)) = &guard {
            installation.require_version(route.minimum, usage_headroom::FEATURE).await?;
        }
        if request.usage_guard.is_none() {
            let subscription = check_subscription(
                request.provider,
                &installation.argv,
                probe.path(),
                stop,
                deadline,
                false,
            )
            .await?;
            plan = Some(subscription.plan);
            state.auth_source = Some(AuthSource::Subscription);
        }
        installation.argv
    };
    if let Session::Resume(id) = session {
        let provider = request.provider;
        // run_child uses the same cached restricted launch environment.
        let store = Store::new(provider, provider.store(&restricted_environment(), &cwd));
        state.claim = Some(store.claim(id, true, stop, deadline).await?);
    }
    let run_command = command(&argv, run.argv());
    let run_command = {
        let mut command = run_command;
        if let (Some(schema), Some(operand)) = (&state.schema, schema_operand) {
            let value = match request.provider {
                Provider::Claude => std::ffi::OsStr::new(schema.schema.compact()),
                Provider::Codex => state
                    .private_file
                    .insert(PrivateFile::new(&SCHEMA_FILE, &cwd, schema.schema.compact().as_bytes())?)
                    .path_for_launch()?
                    .as_os_str(),
            };
            operand.bind(&mut command[argv.len()..], value);
        }
        command
    };
    if let Some((guard, route)) = &guard
        && reads_own_usage(request)
    {
        let policy = claude_session::guarded::Policy {
            guard: (*guard).clone(),
            route: route.clone(),
            state: crate::account::auth::guard::claude_state(&argv, &cwd, stop, deadline, cleanup).await?,
            readings: Arc::default(),
            stop: stop.clone(),
            deadline,
        };
        return Box::pin(run_guarded_claude(policy, &run_command, &cwd, prompt, state, cleanup)).await;
    }
    let guard = if let Some((guard, route)) = guard {
        let admission = crate::account::auth::guard::preflight(
            request.provider, &argv, probe.path(), &cwd, guard, &route, stop, deadline, cleanup,
        ).await?;
        state.auth_source = Some(AuthSource::Subscription);
        admission.admit(guard, &mut state.usage_readings)?;
        Some((guard.clone(), Arc::new(admission)))
    } else {
        None
    };
    let admitted_readings = Arc::new(std::sync::Mutex::new(std::mem::take(&mut state.usage_readings)));
    let writer = state.writer;
    let mut started = || writer.event(RunEvent::Plain(EventKind::Started, None));
    let held = match (generation, media.as_deref()) {
        (Some(destination), media) => Some(HeldTurn::CodexGeneration(Box::new(
            codex_app_server::image_generation::held_turn(
                plan.ok_or_else(image_input::unsupported)?,
                (settings.model, settings.effort), prompt, config_path(probe.path())?, &destination,
                templates.as_deref().zip(media),
            ),
        ))),
        (None, Some(media)) => Some(HeldTurn::new(plan, &settings, prompt, &request.images, media)?),
        (None, None) => None,
    };
    let invocation = Invocation {
        argv: &run_command,
        // Codex learns no workspace path for images, only the private folder.
        cwd: if matches!(held, Some(HeldTurn::Codex(_) | HeldTurn::CodexGeneration(_))) {
            probe.path()
        } else {
            &cwd
        },
        input: held.as_ref().map_or_else(|| prompt.as_bytes().to_vec(), HeldTurn::start),
        interactive: held.is_some(),
        records: match &held {
            Some(held) => crate::system::process::RecordMode::LongJson(held.record_limit()),
            None if request.native_web_search => crate::system::process::RecordMode::StrictJson,
            None => crate::system::process::RecordMode::Json,
        },
        label: hook_label!("run"),
    };
    if let Some(held) = held {
        let turn = std::sync::Mutex::new((held, &mut *state));
        let mut on_record = |record: &[u8]| {
            let mut turn = turn.lock().unwrap();
            let (held, state) = &mut *turn;
            let guard = guard.clone();
            let readings = Arc::clone(&admitted_readings);
            let stop_at_delivery = stop.clone();
            held.record(record, stop, deadline, move || {
                if stop_at_delivery.is_set() {
                    return Err(Failure::cancelled());
                }
                check_deadline(deadline)?;
                if let Some((guard, admission)) = &guard {
                    admission.admit(guard, &mut readings.lock().unwrap())?;
                }
                Ok(())
            }, state)
        };
        let limited = |held: &HeldTurn, decoder: &Decoder, code: &str| {
            let failed = code == "cancelled" && held.failed() && !stop.is_set();
            held.expiry_behind(code)
                .or_else(|| failed.then(|| decoder.error.clone().or_else(|| decoder.hint.clone()))?)
        };
        // The cleanup report belongs to image input; a generation run settles
        // like any other run and then publishes nothing on a failure.
        let settle = |primary: Option<&Failure>, exit: Option<&crate::system::process::Exit>| {
            let turn = turn.lock().unwrap();
            if matches!(turn.0, HeldTurn::CodexGeneration(_)) {
                return;
            }
            let expired = primary.and_then(|failure| limited(&turn.0, &turn.1.decoder, failure.code));
            let classified = exit.and_then(|exit| image_run_result(&turn.1.decoder, turn.0.released(), exit).err());
            cleanup.image_unsettled(expired.as_ref().or(primary).or(classified.as_ref()));
        };
        let (hold, held_stop) = crate::system::process::stop_channel();
        let child = Box::pin(crate::system::process::run_child_with_settlement(
            invocation, &mut on_record, &held_stop, deadline, Some(&mut started), &settle,
        ));
        let exit = image_input::within_acceptance(
            child, || turn.lock().unwrap().0.expire(), hold, stop,
        ).await;
        let (mut held, state) = turn.into_inner().unwrap();
        state.usage_readings = std::mem::take(&mut *admitted_readings.lock().unwrap());
        // Whatever fails from here on also removes the staged images.
        let staging = match &mut held {
            HeldTurn::CodexGeneration(held) => held.route.take_staging(),
            _ => None,
        };
        let exit = exit.map_err(|error| {
            error.code().and_then(|code| limited(&held, &state.decoder, code)).map_or(error, Into::into)
        });
        let mut held = match held {
            HeldTurn::CodexGeneration(held) => held,
            held => return image_run_result(&state.decoder, held.released(), &exit?).map_err(Into::into),
        };
        let checked = async {
            generation_run_result(&state.decoder, held.released(), &exit?)?;
            held.route.outcome(staging.is_some())?;
            let paths = staging.as_ref().map(Staging::paths).unwrap_or_default();
            validator::validate_outputs(&paths, probe.path(), stop, deadline)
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
        return checked;
    }
    let mut on_record = |record: &[u8]| {
        if state.schema.is_some() {
            state.record_schema(record, stop, deadline)
        } else {
            state.record(record)
        }
    };
    let gate = guard.map(|(guard, admission)| -> crate::system::process::InputGate {
        // The readings must still hold when the process starts.
        let readings = Arc::clone(&admitted_readings);
        Box::new(move || admission.admit(&guard, &mut readings.lock().unwrap()))
    });
    let exit = crate::system::process::run_child_gated(
        invocation, &mut on_record, stop, deadline, Some(&mut started), gate,
    ).await;
    state.usage_readings = std::mem::take(&mut *admitted_readings.lock().unwrap());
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

/// Claude reports its usage in the process that answers the prompt.
pub(super) fn reads_own_usage(request: &RunFrame) -> bool {
    request.provider == Provider::Claude && request.usage_guard.is_some() && request.images.is_empty()
}

/// Run a Claude prompt that its own process holds until the usage guard passes.
/// The started event follows the delivery of the prompt, not the process start.
pub(super) async fn run_guarded_claude(
    policy: claude_session::guarded::Policy,
    argv: &[std::ffi::OsString],
    cwd: &Path,
    prompt: &str,
    state: &mut RunState<'_>,
    cleanup: &RunCleanup<'_>,
) -> Result<()> {
    use claude_session::guarded::GuardedTurn;
    let (stop, deadline, readings) = (policy.stop.clone(), policy.deadline, Arc::clone(&policy.readings));
    let writer = state.writer.clone();
    let invocation = Invocation {
        argv,
        cwd,
        input: GuardedTurn::start(),
        interactive: true,
        records: crate::system::process::RecordMode::StrictJson,
        label: hook_label!("run"),
    };
    let turn = std::sync::Mutex::new((GuardedTurn::new(policy, prompt), &mut *state));
    let mut on_record = |record: &[u8]| {
        let mut turn = turn.lock().unwrap();
        let (held, state) = &mut *turn;
        let writer = writer.clone();
        held.record(
            record,
            move || writer.event(RunEvent::Plain(EventKind::Started, None)),
            |record| state.record(record),
        )
    };
    let settle = |primary: Option<&Failure>, _: Option<&crate::system::process::Exit>| {
        if !turn.lock().unwrap().0.released() {
            cleanup.probe_unsettled(primary.cloned().unwrap_or_else(crate::account::auth::guard::probe_failed));
        }
    };
    let (hold, held_stop) = crate::system::process::stop_channel();
    let env = claude_session::guarded::environment(restricted_environment());
    let child = crate::system::process::CHILD_ENVIRONMENT.scope(env, Box::pin(
        crate::system::process::run_child_with_settlement(
            invocation, &mut on_record, &held_stop, deadline, None, &settle,
        ),
    ));
    let exit = image_input::within_acceptance(
        child, || turn.lock().unwrap().0.expire(), hold, &stop,
    ).await;
    let (held, state) = turn.into_inner().unwrap();
    state.usage_readings = std::mem::take(&mut *readings.lock().unwrap());
    if held.verified() {
        state.auth_source = Some(AuthSource::Subscription);
    }
    if held.expired() {
        return Err(crate::account::auth::guard::probe_failed().into());
    }
    let exit = exit?;
    if !held.released() {
        return Err(crate::account::auth::guard::probe_failed().into());
    }
    if let Some(failure) = exit.incomplete() {
        return Err(failure.into());
    }
    settle_provider(&state.decoder, &exit, None, usable_run_answer(&state.decoder), FailureOrder::Plain)
        .map_err(Into::into)
}
