//! The probes behind one inventory entry.

use super::*;
use super::execute::image_launch;

/// Keep optional probe failures separate from the already collected base facts.
pub(super) fn optional_facts(mut facts: Value, checked: Result<Value>) -> Value {
    match checked {
        Ok(extra) => facts
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone()),
        Err(error) => facts["probe_error"] = error.into_failure().to_json(),
    }
    facts
}

pub(super) async fn probe_provider(
    info: &mut ProviderInfo,
    (executable, help): (Option<&[String]>, &HelpCache),
    include_usage: bool,
    include_models: bool,
    operation: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    check_deadline(deadline)?;
    let platform = check_platform()?;
    check_executable(executable)?;
    let check = probe_directory(info.provider)?;
    // Compatible means: account status and a prompt_only run can launch.
    let provider = info.provider;
    let base_run = |permission, session| -> Result<Launch> {
        Ok(match provider {
            Provider::Codex => {
                codex_run_launch(permission, None, None, config_path(check.path())?, session)
            }
            Provider::Claude => claude_launch(permission, None, None, "text", session),
        })
    };
    let run = base_run(Permission::PromptOnly, Session::Ephemeral)?;
    let mut opt_in_runs = Vec::new();
    for opt_in in RunOptIn::ALL {
        let route = RunRoute::new(
            info.provider,
            platform,
            Permission::PromptOnly,
            Session::Ephemeral,
        );
        // Inventory cannot prove that Codex accepts its report instruction key
        // without inference, so Codex never lists reports.
        let probeable = match opt_in {
            RunOptIn::OutputSchema => true,
            RunOptIn::Reports | RunOptIn::AnswerDeltas => info.provider == Provider::Claude,
        };
        if probeable && evidence::supports_route(opt_in, route, executable) {
            let mut launch = base_run(Permission::PromptOnly, Session::Ephemeral)?;
            launch.add_opt_in_option(info.provider, opt_in);
            opt_in_runs.push((opt_in.name(), launch));
        }
    }
    let account = account_launch(info.provider, check.path())?;
    let provider = info.provider;
    let (outcome, interactive) = tokio::join!(
        async {
            let mut installation = select_installation(
                provider,
                platform,
                executable,
                (&[&account, &run], help.clone()),
                check.path(),
                stop,
                deadline,
            )
            .await?;
            info.executable = installation
                .argv
                .first()
                .map(|path| platform::display_path(path));
            info.compatible = installation.compatible();
            if info.compatible {
                for (feature, launch) in &opt_in_runs {
                    if installation
                        .missing(&[launch])
                        .await
                        .is_ok_and(|problem| problem.is_none())
                    {
                        info.features.push(feature);
                    }
                }
            }
            let outcome = account_info(
                info,
                &mut installation,
                check.path(),
                include_usage,
                stop,
                deadline,
            )
            .await;
            if include_models && outcome.is_ok() {
                match crate::account::auth::inventory_models(provider, &installation.argv, check.path(), stop, deadline).await {
                    Ok(models) => info.models = Some(models),
                    Err(error) => info.model_catalog_error = Some(error.into_failure()),
                }
            }
            let version_facts = installation.version_facts().await?;
            info.version = version_facts.version();
            if operation != Some("run") {
                return outcome;
            }
            installation.limit_discovery_budget();
            let optional = async {
                let mut route_checks = serde_json::Map::new();
                let usage = usage_launches(provider);
                let usage_check: Vec<_> = [&account, &run].into_iter().chain(&usage).collect();
                route_checks.insert("prompt_only/ephemeral/usage_headroom".to_owned(),
                    json!(installation.missing(&usage_check).await?));
                let qualified = crate::rules::run_rules::admission_evidence(
                    image_input::FEATURE, provider.name(), platform.name(), "",
                ).is_some();
                let problem = if qualified {
                    let image = image_launch(provider, None, None, check.path())?;
                    installation.missing(&[&account, &image]).await?
                } else {
                    Some(image_input::unsupported().message)
                };
                route_checks.insert("prompt_only/ephemeral/image_input".to_owned(), json!(problem));

                for permission in [Permission::PromptOnly, Permission::WorkspaceRead] {
                    for (retention, session) in [
                        ("ephemeral", Session::Ephemeral),
                        ("persistent", Session::Persistent),
                        ("resume", Session::Resume("inventory")),
                    ] {
                        let launch = base_run(permission, session)?;
                        route_checks.insert(
                            format!("{}/{retention}", permission.name()),
                            json!(installation.missing(&[&account, &launch]).await?),
                        );
                        let route = RunRoute::new(provider, platform, permission, session);
                        if evidence::supports_turn_limit(route, executable) {
                            let mut capped = base_run(permission, session)?;
                            crate::rules::turn_limit::add_to_launch(&mut capped, 1);
                            route_checks.insert(
                                format!("{}/{retention}/max_turns", permission.name()),
                                json!(installation.missing(&[&account, &capped]).await?),
                            );
                        }
                        if crate::rules::run_rules::native_tool_candidate(
                            "web_search",
                            provider.name(),
                            platform.name(),
                            permission.name(),
                            retention,
                        ) {
                            let mut launch = launch;
                            launch.enable_claude_web_search(permission);
                            route_checks.insert(
                                format!("{}/{retention}/web_search", permission.name()),
                                json!(installation.missing(&[&account, &launch]).await?),
                            );
                        }
                        if crate::rules::run_rules::native_tool_candidate(
                            codex_app_server::image_generation::TOOL,
                            provider.name(),
                            platform.name(),
                            permission.name(),
                            retention,
                        ) {
                            let launch = codex_app_server::image_generation::launch(config_path(check.path())?, false);
                            route_checks.insert(
                                format!("{}/{retention}/image_generation", permission.name()),
                                json!(installation.missing(&[&account, &launch]).await?),
                            );
                        }
                        for opt_in in RunOptIn::ALL {
                            let mut launch = base_run(permission, session)?;
                            if !(provider == Provider::Codex && opt_in == RunOptIn::Reports) {
                                launch.add_opt_in_option(provider, opt_in);
                            }
                            route_checks.insert(
                                format!("{}/{retention}/{}", permission.name(), opt_in.name()),
                                json!(installation.missing(&[&account, &launch]).await?),
                            );
                        }
                    }
                }
                let configured = if evidence::configured(provider, platform) {
                    let launch = match provider {
                        Provider::Claude => claude_session::configured_requirements(),
                        Provider::Codex => codex_app_server::configured_launch(),
                    };
                    match installation.missing(&[&launch]).await? {
                        Some(problem) => Some(problem),
                        None => version_facts
                            .configured_failure()
                            .map(|failure| failure.message),
                    }
                } else {
                    Some(evidence::CONFIGURED_UNAVAILABLE.to_owned())
                };
                if evidence::configured_deltas(provider, platform) {
                    route_checks
                        .insert("user_cli/ephemeral/answer_deltas".into(), json!(configured));
                }
                info.model_aliases = provider == Provider::Codex && configured.is_none();
                route_checks.insert("user_cli/ephemeral".into(), json!(configured));
                Ok(json!({"route_checks": route_checks}))
            }
            .await;
            // Observational usage receipts use the base route checks above.
            // They add no provider flags or probe subprocesses.
            let evidence = evidence::inventory_routes(provider);
            info.feature_checks = Some(json!({"run": optional_facts(json!({
                "source": "base", "version": info.version, "compatible": info.compatible,
                "problem": installation.problem, "capabilities": {},
                "evidence": evidence,
                "session": evidence::supports(provider, evidence::SESSION),
                "deferred": ["account", "workspace", "runtime", "credentials"],
            }), optional)}));
            outcome
        },
        async {
            let requirements = match provider {
                Provider::Claude if claude_session::supported(provider) => {
                    claude_session::requirements()
                }
                Provider::Codex
                    if crate::rules::evidence::supports(provider, crate::rules::evidence::INTERACTIVE) =>
                {
                    codex_app_server::launch()
                }
                _ => return None,
            };
            let candidate = select_installation(
                provider,
                platform,
                executable,
                (&[&requirements], help.clone()),
                check.path(),
                stop,
                deadline,
            )
            .await
            .ok()?;
            Some(candidate)
        },
    );
    if let Some(mut candidate) = interactive {
        info.interactive = candidate.compatible();
        if operation == Some("interactive") {
            candidate.limit_discovery_budget();
            let same = candidate
                .argv
                .first()
                .map(|path| platform::display_path(path))
                == info.executable;
            let facts = json!({
                "source": if same { "base" } else { "fallback" },
                "version": if same { info.version.clone() } else { None }, "compatible": candidate.compatible(),
                "problem": candidate.problem.clone(),
                "minimum_version": crate::install::compat::ephemeral_minimum(provider),
                "ephemeral_error": null,
                "evidence": evidence::inventory_interactive(provider),
                "deferred": ["account", "workspace_trust", "runtime", "rpc", "credentials"],
            });
            let optional = async {
            let (version, ephemeral_error) = candidate.session_version_facts().await?;
            let ephemeral_error = ephemeral_error.map(|failure| failure.to_json());
            let mut route_checks = serde_json::Map::new();
            for retention in ["ephemeral", "persistent", "resume"] {
                let launch = match provider {
                    Provider::Claude => {
                        claude_session::requirements_for(retention == "ephemeral", false)
                    }
                    Provider::Codex => codex_app_server::launch(),
                };
                route_checks.insert(
                    format!("user_cli/{retention}"),
                    json!(candidate.missing(&[&launch]).await?),
                );
            }
                Ok(json!({"version": version, "ephemeral_error": ephemeral_error, "route_checks": route_checks}))
            }.await;
            info.feature_checks.get_or_insert_with(|| json!({}))["interactive"] =
                optional_facts(facts, optional);
        }
    }
    outcome
}

/// Add the subscription results of a compatible installation.
pub(super) async fn account_info(
    info: &mut ProviderInfo,
    installation: &mut Installation<'_>,
    cwd: &Path,
    include_usage: bool,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if let Some(problem) = installation.problem.clone() {
        return Err(Failure::new("unsupported_setting", problem).into());
    }
    let usage = include_usage
        && installation
            .missing(&usage_launches(info.provider).iter().collect::<Vec<_>>())
            .await?
            .is_none();
    let account = check_account(
        info.provider,
        &installation.argv,
        cwd,
        stop,
        deadline,
        usage,
        &mut info.auth_source,
    )
    .await?;
    info.auth_status = "signed_in";
    info.plan = Some(account.plan);
    if !account.limits.is_empty() {
        info.usage_status = "available";
    }
    info.limits = account.limits;
    Ok(())
}
