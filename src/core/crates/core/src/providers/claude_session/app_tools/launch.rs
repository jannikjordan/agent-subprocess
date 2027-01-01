//! The command line of an app_tools launch and the version it needs.

use super::*;
use crate::system::policy::LocalOnly;

/// Build the launch and the operand for the system prompt file, if one is needed.
pub(super) fn launch(
    config: &Config,
    model: Option<&str>,
    effort: Option<&str>,
) -> (Launch, Option<FileOperand>) {
    let base = crate::providers::claude_launch(
        Permission::PromptOnly,
        model,
        effort,
        "stream-json",
        Session::Ephemeral,
    );
    let mut args = Vec::new();
    let mut remaining = base.args.into_iter();
    while let Some(arg) = remaining.next() {
        match arg.as_str() {
            "--safe-mode" => {}
            "--disable-slash-commands" => {
                args.push(arg);
                args.extend(["--setting-sources".to_owned(), String::new()]);
            }
            "--mcp-config" | "--settings" | "--tools" => {
                let value = match arg.as_str() {
                    "--mcp-config" => {
                        let servers: Map<String, Value> = config.servers.iter()
                            .map(|(name, _)| (name.clone(), json!({"type":"sdk", "name":name})))
                            .collect();
                        json!({"mcpServers":servers}).to_string()
                    }
                    "--tools" => config.native_tools.join(","),
                    _ => r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false,"autoMemoryEnabled":false}"#.to_owned(),
                };
                remaining.next();
                let tools = arg == "--tools";
                args.extend([arg, value]);
                if tools {
                    args.extend([
                        "--allowedTools".into(),
                        config.qualified().collect::<Vec<_>>().join(","),
                    ]);
                }
            }
            _ => args.push(arg),
        }
    }
    let mut launch = Launch::new(&[], args);
    let prompt = config
        .system_prompt
        .is_some()
        .then(|| launch.add_system_prompt_file());
    (launch, prompt)
}

/// A run and a session qualify with their own live evidence.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Run,
    Session,
}

/// What a request uses of the profile. Every part needs its own live evidence.
#[derive(Clone, Copy)]
pub(crate) struct Needs {
    pub(crate) route: Route,
    pub(crate) named: bool,
    pub(crate) system_prompt: bool,
}

pub(crate) fn minimum(
    provider: Provider,
    platform: platform::Platform,
    machine: &str,
    needs: Needs,
) -> std::result::Result<[u32; 3], Failure> {
    use crate::rules::run_rules::table;
    require_claude(Some(provider))?;
    let (base, named, system_prompt) = match needs.route {
        Route::Run => (
            table::APP_TOOLS_ROUTES,
            table::APP_TOOLS_MULTI_SERVER_ROUTES,
            table::APP_TOOLS_SYSTEM_PROMPT_ROUTES,
        ),
        Route::Session => (
            table::APP_TOOLS_SESSION_ROUTES,
            table::APP_TOOLS_MULTI_SERVER_SESSION_ROUTES,
            table::APP_TOOLS_SYSTEM_PROMPT_SESSION_ROUTES,
        ),
    };
    let mut minimum = [0; 3];
    for (needed, registry, pending) in [
        (needs.named, named, "Claude app_tools_multi_server is pending live qualification on this worker platform."),
        (needs.system_prompt, system_prompt, "Claude app_tools_system_prompt is pending live qualification on this worker platform."),
        (true, base, match needs.route {
            Route::Run => "Claude app_tools is pending live qualification on this worker platform.",
            Route::Session => "Claude app_tools sessions are pending live qualification on this worker platform.",
        }),
    ] {
        if needed {
            let version = crate::rules::evidence::app_tools_minimum(platform, machine, registry)
                .ok_or_else(|| Failure::unsupported(pending))?;
            minimum = minimum.max(version);
        }
    }
    Ok(minimum)
}

fn requirements(needs: Needs) -> Launch {
    let mut example = Config::single(ServerConfig {
        command: String::new(),
        args: Vec::new(),
        allowed_tools: vec!["ping".into()],
        native_tools: Vec::new(),
    });
    example.system_prompt = needs.system_prompt.then(|| SystemPrompt(String::new()));
    launch(&example, Some("model"), Some("low")).0
}

/// Select a CLI that supports the whole launch and meets the minimum version.
#[allow(clippy::too_many_arguments)]
pub(super) async fn installation<'a>(
    provider: Provider,
    needs: Needs,
    platform: platform::Platform,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    (run, inventory_help): (&Launch, Option<HelpCache>),
    probe: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let minimum = minimum(provider, platform, platform::machine(), needs)?;
    let account = crate::account::auth::account_launch(provider, probe, local_only)?;
    let inventory = inventory_help.is_some();
    let installation = crate::run::operation::select_installation(
        false, provider,
        platform,
        executable,
        (&[&account, run], inventory_help.unwrap_or_default()),
        local_only,
        probe,
        stop,
        deadline,
    )
    .await?;
    if let Some(problem) = installation.problem {
        return Err(Failure::unsupported(problem).into());
    }
    if inventory {
        installation
            .inventory_version_floor(minimum, "app_tools")
            .await?;
    } else {
        installation.require_version(minimum, "app_tools").await?;
    }
    Ok(installation)
}

#[cfg(test)]
pub(crate) async fn discovery(
    provider: Provider,
    needs: Needs,
    platform: platform::Platform,
    executable: Option<&[String]>,
    help: HelpCache,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let given = (executable, LocalOnly::Off);
    discovery_in(provider, needs, platform, given, help, stop, deadline).await
}

/// What inventory reports about the app tools profile.
pub(crate) async fn discovery_in(
    provider: Provider,
    needs: Needs,
    platform: platform::Platform,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    help: HelpCache,
    stop: &Stop,
    deadline: Instant,
) -> Value {
    let minimum = minimum(provider, platform, platform::machine(), needs);
    let probe = async {
        minimum.clone()?;
        let profiles = crate::system::platform::schema_file::profile_directory::ProfileDirectory::new()?;
        let result = process::CHILD_ENVIRONMENT
            .scope(
                crate::run::operation::isolated_claude_environment(&profiles),
                async {
                    let probe = crate::run::operation::probe_directory(provider)?;
                    installation(
                        provider,
                        needs,
                        platform,
                        (executable, local_only),
                        (&requirements(needs), Some(help)),
                        probe.path(),
                        stop,
                        deadline,
                    )
                    .await
                    .map(drop)
                },
            )
            .await;
        result.and(profiles.cleanup().map_err(crate::base::failure::Error::from))
    };
    json!({
        "problem": probe.await.err().map(|error| error.into_failure().message),
        "minimum_version": minimum.ok().map(|[a, b, c]| format!("{a}.{b}.{c}")),
    })
}
