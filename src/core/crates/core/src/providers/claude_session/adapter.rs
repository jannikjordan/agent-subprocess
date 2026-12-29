//! The process of a session: launch, reopen and close.

use super::*;

impl Adapter for Claude {
    fn permission_modes(&self) -> &'static [&'static str] {
        OPT_IN_MODES
    }

    fn store(&self, _provider: Provider, _cwd: &Path) -> Store {
        self.store.clone()
    }

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        startup: Instant,
    ) -> Transport {
        let settings = Settings {
            configured: self.policy.clone(),
            child_requests: request.child_requests,
            provider_turns: request.provider_turns,
            context_events: request.context_events,
            context_window: request.context_window,
            sub_agents: request.sub_agents,
            cwd: request.cwd.clone(),
            selection: request.selection.clone(),
            environment: request.environment.clone(),
            mode: request.mode.clone(),
            resume: request.resume.clone(),
            title: request.title.clone(),
            generation: 1,
            ephemeral: request.ephemeral,
        };
        let (probe, cleanup) = settings.resume.as_ref().map_or((None, None), |id| {
            let (probe, cleanup) = handoff::prepare(
                self.executable.clone(),
                PathBuf::from(&settings.cwd),
                self.launch_environment(&settings.environment).0,
                id.clone(),
            );
            (Some(probe), Some(cleanup))
        });
        let transport = transport::worker(
            events,
            TitleControl::Prompt,
            move |controls, events, stop| {
                Box::pin(async move {
                    self.run(settings, startup, controls, events, stop, probe)
                        .await
                })
            },
        );
        if let Some(cleanup) = cleanup {
            transport.with_cleanup(cleanup)
        } else {
            transport
        }
    }
}

/// Name why a session ended before the CLI attested it.
fn startup_failure(
    error: Error,
    diagnostic: &str,
    initialized: bool,
    resume: Option<&str>,
) -> Error {
    if initialized || !matches!(error.code(), None | Some("provider_error")) {
        return error;
    }
    resume
        .and_then(|id| missing_session_failure(Provider::Claude, diagnostic, id))
        .or_else(|| recognized_error(diagnostic))
        .map_or(error, Error::from)
}

impl Claude {
    /// The process of one session generation, and whether its store is pinned.
    fn spec(&self, settings: &Settings, selection: &ModelSelection) -> (Spec, bool) {
        let mut launch = launch(
            &settings.mode,
            selection,
            settings.resume.as_deref(),
            settings
                .title
                .as_deref()
                .filter(|_| settings.generation == 1),
            settings.ephemeral,
        );
        add_window(&mut launch, settings.context_window);
        if settings.configured.is_some() {
            launch = configured_overlay(launch);
        }
        let mut argv = process::command(&self.executable, launch.argv());
        // S1 C2 established stdio routing for this hidden option.
        let (options, limits) = sub_agent_launch(settings.sub_agents);
        argv.extend(options.into_iter().map(OsString::from));
        argv.extend(["--permission-prompt-tool", "stdio"].map(OsString::from));
        let (mut env, pinned) = self.launch_environment(&settings.environment);
        for (name, value) in limits {
            env.retain(|(key, _)| !key.eq_ignore_ascii_case(OsStr::new(name)));
            env.push((name.into(), value.to_string().into()));
        }
        let spec = Spec {
            argv,
            env,
            cwd: PathBuf::from(&settings.cwd),
            label: hook_label!("session"),
        };
        (spec, pinned)
    }

    fn launch_environment(
        &self,
        configured: &[(OsString, OsString)],
    ) -> (Vec<(OsString, OsString)>, bool) {
        let mut environment = configured.to_vec();
        let config = environment
            .iter_mut()
            .rfind(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case(OsStr::new("CLAUDE_CONFIG_DIR"))
                } else {
                    key == "CLAUDE_CONFIG_DIR"
                }
            })
            .filter(|(_, path)| !path.is_empty());
        // Explicit stores can be pinned to the identity acquired by the claim.
        let pinned = config
            .zip(self.store.bound_path())
            .is_some_and(|((_, setting), path)| {
                *setting = path.as_os_str().to_owned();
                true
            });
        (environment, pinned)
    }

    async fn run(
        &self,
        mut settings: Settings,
        mut startup: Instant,
        controls: &mut mpsc::Receiver<Control>,
        events: &Arc<ProviderEvents>,
        stop: &Stop,
        mut probe: Option<handoff::Probe>,
    ) -> Result<()> {
        let mut advisory_busy = false;
        loop {
            let store = self.store.clone();
            let stage = hook_label!(if probe.is_some() {
                "claude-store-probe"
            } else if settings.generation == 1 {
                "claude-store-spawn"
            } else {
                "claude-store-reopen"
            });
            tokio::select! {
                biased;
                command = controls.recv() => return events.closed_before_spawn(command, codec::invalid()).await,
                () = stop.wait() => return Ok(()),
                checked = process::bounded_fs(stage, startup, STORE_FAILURE, move || {
                    store.verify_launch_path()?;
                    #[cfg(debug_assertions)]
                    if stage == "claude-store-reopen" {
                        crate::base::hooks::exit_gate("claude-reopen-config-checked");
                    }
                    Ok(())
                }) => checked?,
            }
            if let Some(probe) = probe.take() {
                let active = tokio::select! {
                    biased;
                    command = controls.recv() => return events.closed_before_spawn(command, codec::invalid()).await,
                    () = stop.wait() => return Ok(()),
                    active = probe.active(startup) => active,
                };
                advisory_busy = active == Some(true);
                if active.is_none() {
                    events
                        .send(ProviderEvent::SessionEvent(
                            "notice",
                            json!({"reason":"claim_check_unavailable"}),
                        ))
                        .await?;
                }
                continue;
            }
            if advisory_busy {
                return Err(Failure::new(
                    "session_busy",
                    "Claude listed an active writer for the session.",
                )
                .into());
            }
            let selection = if let Some(policy) = &settings.configured {
                policy.check().await?;
                policy.selection(&settings.selection)
            } else {
                settings.selection.clone()
            };

            let (spec, pinned) = self.spec(&settings, &selection);
            let initialized = AtomicBool::new(false);
            if settings.configured.is_some() {
                process::with_one_turn_child(spec, stop, startup, |stdin, stdout| {
                    Connection::new(&settings, events, &self.store, pinned, stdin, stdout).exchange(
                        controls,
                        startup,
                        &initialized,
                    )
                })
                .await?;
                events.close_input(|| {}).await?;
                return Ok(());
            }
            let outcome = process::with_session_child_diagnostics(
                spec,
                stop,
                startup,
                |stdin, stdout| {
                    Connection::new(&settings, events, &self.store, pinned, stdin, stdout).exchange(
                        controls,
                        startup,
                        &initialized,
                    )
                },
                |next| match next {
                    Next::Close => events.graceful_close_deadline(),
                    Next::Reopen { .. } => None,
                },
                None,
                |error, diagnostic| {
                    let initialized = initialized.load(Ordering::Relaxed);
                    startup_failure(error, diagnostic, initialized, settings.resume.as_deref())
                },
            )
            .await;
            match outcome? {
                Next::Close => {
                    events.close_input(|| {}).await?;
                    return Ok(());
                }
                Next::Reopen {
                    mode,
                    deadline,
                    id,
                    selection,
                    title,
                } => {
                    settings.mode = mode;
                    settings.resume = Some(id);
                    settings.selection = selection;
                    settings.title = title;
                    settings.generation += 1;
                    startup = deadline;
                }
            }
        }
    }
}
