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

impl Claude {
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
                command = controls.recv() => return closed_before_spawn(command, events).await,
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
                    command = controls.recv() => return closed_before_spawn(command, events).await,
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

            let mut launch = launch(
                &settings.mode,
                &selection,
                settings.resume.as_deref(),
                settings
                    .title
                    .as_deref()
                    .filter(|_| settings.generation == 1),
                settings.ephemeral,
            );
            if settings.configured.is_some() {
                launch = configured_overlay(launch);
            }
            let mut argv = process::command(&self.executable, launch.argv());
            // S1 C2 established stdio routing for this hidden option.
            argv.extend(["--permission-prompt-tool", "stdio"].map(OsString::from));
            let (env, pinned) = self.launch_environment(&settings.environment);
            let spec = Spec {
                argv,
                env,
                cwd: PathBuf::from(&settings.cwd),
                label: hook_label!("session"),
            };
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
                    if initialized.load(Ordering::Relaxed)
                        || !matches!(error.code(), None | Some("provider_error"))
                    {
                        return error;
                    }
                    settings
                        .resume
                        .as_deref()
                        .and_then(|id| missing_session_failure(Provider::Claude, diagnostic, id))
                        .or_else(|| recognized_error(diagnostic))
                        .map_or(error, Error::from)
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

pub(super) async fn closed_before_spawn(command: Option<Control>, events: &ProviderEvents) -> Result<()> {
    if !matches!(command, Some(Control::Close) | None) {
        return Err(codec::invalid().into());
    }
    events.close_input(|| {}).await?;
    Ok(())
}
