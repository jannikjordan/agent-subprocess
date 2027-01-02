//! The probes behind one inventory entry: help and version checks of the
//! installation, the account, and the route facts of an operation.

use crate::account::auth::{account_launch, check_account, usage_launches};
use crate::base::failure::{Failure, Result};
use crate::install::compat::{HelpCache, Installation};
use crate::providers::{
    Launch, Permission, Provider, Session, claude_launch, claude_session, close_sources,
    codex_app_server, codex_run_launch, config_path, restrict_launch,
};
use crate::rules::evidence::{self, RunOptIn, RunRoute};
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::providers::context;
use crate::run::image_input;
use crate::system::platform::{self, Platform};
use crate::system::policy::LocalOnly;
use crate::system::process::{Stop, check_deadline};
use serde_json::{Map, Value, json};
use std::path::Path;
use tokio::time::Instant;

use super::execute::image_launch;
use super::inventory::{ProviderInfo, operation_facts};
use super::{check_executable, check_platform, probe_directory, select_installation};

/// What the probes of one provider share.
#[derive(Clone, Copy)]
struct Probe<'a> {
    provider: Provider,
    platform: Platform,
    executable: Option<&'a [String]>,
    help: &'a HelpCache,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
    local_only: LocalOnly,
}

impl<'a> Probe<'a> {
    async fn select(&self, launches: &[&Launch]) -> Result<Installation<'a>> {
        select_installation(
            false,
            self.provider,
            self.platform,
            self.executable,
            (launches, self.help.clone()),
            self.local_only,
            self.cwd,
            self.stop,
            self.deadline,
        )
        .await
    }

    /// Why the mode does not offer this launch, which then is not probed.
    fn refusal(&self, operation: Operation) -> Option<Failure> {
        check(self.local_only, self.provider, operation).err()
    }

    /// [`Self::refusal`] of a run on `route` with this probe's executable.
    fn run_refusal(&self, route: Route) -> Option<Failure> {
        let extra_arguments = self.extra_arguments();
        self.refusal(Operation::Run(Route { extra_arguments, ..route }))
    }

    fn extra_arguments(&self) -> bool {
        self.executable.is_some_and(|words| words.len() > 1)
    }

    fn run_target(&self) -> (Provider, LocalOnly, &Path) {
        (self.provider, self.local_only, self.cwd)
    }

    fn base_run(&self, permission: Permission, session: Session<'_>) -> Result<Launch> {
        base_run(self.provider, self.local_only, self.cwd, permission, session)
    }
}

fn base_run(
    provider: Provider,
    local_only: LocalOnly,
    cwd: &Path,
    permission: Permission,
    session: Session<'_>,
) -> Result<Launch> {
    Ok(match provider {
        Provider::Codex => codex_run_launch(permission, None, None, config_path(cwd)?, session),
        // In "local calls only" the probed launch is the one a run gets.
        Provider::Claude if local_only != LocalOnly::Off => {
            let mut launch = claude_launch(permission, None, None, "stream-json", session);
            restrict_launch(&mut launch, local_only);
            launch
        }
        Provider::Claude => claude_launch(permission, None, None, "text", session),
    })
}

/// The launch a run that asks for `opt_in` takes, so that the probe asks for
/// what that launch needs.
fn opt_in_launch(
    (provider, local_only, cwd): (Provider, LocalOnly, &Path),
    permission: Permission,
    session: Session<'_>,
    opt_in: RunOptIn,
) -> Result<Launch> {
    // Live text of a restricted Codex run streams on the isolated thread.
    if provider == Provider::Codex && opt_in == RunOptIn::AnswerDeltas && permission == Permission::PromptOnly {
        return Ok(codex_app_server::local_only::launch(config_path(cwd)?));
    }
    let mut launch = base_run(provider, local_only, cwd, permission, session)?;
    if !(provider == Provider::Codex && opt_in == RunOptIn::Reports) {
        launch.add_opt_in_option(provider, opt_in);
    }
    Ok(launch)
}

/// The launches every usable installation declares: the account status and a
/// prompt_only run.
pub(crate) fn base_launches(
    provider: Provider,
    cwd: &Path,
    local_only: LocalOnly,
) -> Result<(Launch, Launch)> {
    let run = base_run(provider, local_only, cwd, Permission::PromptOnly, Session::Ephemeral)?;
    let mut account = account_launch(provider, cwd, local_only)?;
    if provider == Provider::Claude {
        restrict_launch(&mut account, local_only);
        close_sources(&mut account, local_only);
    }
    Ok((account, run))
}

pub(super) async fn probe_provider(
    info: &mut ProviderInfo,
    (executable, help): (Option<&[String]>, &HelpCache),
    (include_usage, include_models, local_only): (bool, bool, LocalOnly),
    operation: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    check_deadline(deadline)?;
    let platform = check_platform()?;
    check_executable(executable)?;
    let check = probe_directory(info.provider)?;
    let provider = info.provider;
    let cwd = check.path();
    let probe = Probe { provider, platform, executable, help, cwd, stop, deadline, local_only };
    // Compatible means that these two can launch.
    let (account, run) = base_launches(provider, cwd, local_only)?;
    let mut opt_in_runs = Vec::new();
    for opt_in in RunOptIn::ALL {
        let route = RunRoute::new(
            probe.provider,
            probe.platform,
            Permission::PromptOnly,
            Session::Ephemeral,
        );
        // Inventory cannot prove that Codex accepts its report instruction key
        // without inference, so Codex never lists reports.
        let probeable = match opt_in {
            RunOptIn::OutputSchema => true,
            RunOptIn::Reports | RunOptIn::AnswerDeltas => probe.provider == Provider::Claude,
        };
        if probeable && evidence::supports_route(opt_in, route, probe.executable) {
            let mut launch = probe.base_run(Permission::PromptOnly, Session::Ephemeral)?;
            launch.add_opt_in_option(probe.provider, opt_in);
            opt_in_runs.push((opt_in.name(), launch));
        }
    }
    let (outcome, interactive) = tokio::join!(
        probe_base(info, probe, (&account, &run), &opt_in_runs, include_usage, include_models, operation),
        interactive_candidate(probe),
    );
    if operation == Some("interactive")
        && let Some(failure) = probe.refusal(Operation::Chat)
    {
        refused_interactive_facts(info, &failure);
    }
    if let Some(mut candidate) = interactive {
        info.interactive = candidate.compatible();
        if operation == Some("interactive") {
            add_interactive_facts(info, &mut candidate).await;
        }
    }
    outcome
}

/// The base candidate: its features, account, models, version and run facts.
async fn probe_base(
    info: &mut ProviderInfo,
    probe: Probe<'_>,
    (account, run): (&Launch, &Launch),
    opt_in_runs: &[(&'static str, Launch)],
    include_usage: bool,
    include_models: bool,
    operation: Option<&str>,
) -> Result<()> {
    let Probe { provider, stop, deadline, cwd, .. } = probe;
    let mut installation = probe.select(&[account, run]).await?;
    info.executable = installation
        .argv
        .first()
        .map(|path| platform::display_path(path));
    info.compatible = installation.compatible();
    if info.compatible {
        for (feature, launch) in opt_in_runs {
            if installation
                .missing(&[launch])
                .await
                .is_ok_and(|problem| problem.is_none())
            {
                info.features.push(feature);
            }
        }
    }
    let extra_arguments = probe.extra_arguments();
    let usage = include_usage && probe.refusal(Operation::Usage { extra_arguments }).is_none();
    let asked = (usage, probe.local_only);
    let outcome = account_info(info, &mut installation, cwd, asked, stop, deadline).await;
    if include_models && outcome.is_ok() {
        if let Some(failure) = probe.refusal(Operation::Models { extra_arguments }) {
            info.model_catalog_error = Some(failure);
        } else {
            let argv = &installation.argv;
            let local_only = probe.local_only;
            match crate::account::auth::models_of(provider, argv, cwd, local_only, stop, deadline).await {
                Ok(models) => info.models = Some(models),
                Err(error) => info.model_catalog_error = Some(error.into_failure()),
            }
        }
    }
    let version_facts = installation.version_facts().await?;
    info.version = version_facts.version();
    if operation != Some("run") {
        return outcome;
    }
    installation.limit_discovery_budget();
    let mut routes = RouteChecks { installation: &mut installation, checks: Map::new() };
    let optional = async {
        routes.restricted(&probe, account, run).await?;
        let configured = routes.configured(&probe, &version_facts).await?;
        if evidence::configured_deltas(provider, probe.platform) {
            routes.checks
                .insert("user_cli/ephemeral/answer_deltas".into(), json!(configured));
        }
        // Restricted runs resolve short names too, without the configured route.
        info.model_aliases =
            provider == Provider::Codex && (configured.is_none() || outcome.is_ok());
        routes.checks.insert("user_cli/ephemeral".into(), json!(configured));
        Ok(json!({"route_checks": std::mem::take(&mut routes.checks)}))
    }
    .await;
    // Observational usage receipts use the base route checks above.
    // They add no provider flags or probe subprocesses.
    let mut facts = operation_facts(
        "run", provider, info.version.as_deref(), info.compatible, installation.problem.as_deref(),
    );
    facts["deferred"] = json!(["account", "workspace", "runtime", "credentials"]);
    info.feature_checks = Some(json!({"run": optional_facts(facts, optional)}));
    outcome
}

/// What the installation lacks for each route of a run, by route key.
struct RouteChecks<'a, 'b> {
    installation: &'a mut Installation<'b>,
    checks: Map<String, Value>,
}

impl RouteChecks<'_, '_> {
    /// Probe the launches of one route, unless the mode does not offer it.
    async fn check(
        &mut self,
        probe: &Probe<'_>,
        (key, route): (String, Route),
        launches: &[&Launch],
    ) -> Result<()> {
        let problem = match probe.run_refusal(route) {
            Some(failure) => Some(failure.message),
            None => self.installation.missing(launches).await?,
        };
        self.checks.insert(key, json!(problem));
        Ok(())
    }

    /// The restricted routes: usage guard, images and every permission and retention.
    async fn restricted(&mut self, probe: &Probe<'_>, account: &Launch, run: &Launch) -> Result<()> {
        let provider = probe.provider;
        let usage = usage_launches(provider);
        let usage_check: Vec<_> = [account, run].into_iter().chain(&usage).collect();
        let plain = Route {
            profile: Profile::PromptOnly,
            ..Route::default()
        };
        let guard = "prompt_only/ephemeral/usage_headroom".to_owned();
        let extra_arguments = probe.extra_arguments();
        match probe.refusal(Operation::Usage { extra_arguments }) {
            Some(failure) => {
                self.checks.insert(guard, json!(failure.message));
            }
            None => self.check(probe, (guard, plain), &usage_check).await?,
        }
        let qualified = crate::rules::run_rules::admission_evidence(
            image_input::FEATURE, provider.name(), probe.platform.name(), "",
        ).is_some();
        let key = "prompt_only/ephemeral/image_input".to_owned();
        if qualified {
            let image = image_launch(provider, None, None, probe.cwd)?;
            let route = Route { images: true, ..plain };
            self.check(probe, (key, route), &[account, &image]).await?;
        } else {
            self.checks.insert(key, json!(image_input::unsupported().message));
        }
        for permission in [Permission::PromptOnly, Permission::WorkspaceRead] {
            for (retention, session) in [
                ("ephemeral", Session::Ephemeral),
                ("persistent", Session::Persistent),
                ("resume", Session::Resume("inventory")),
            ] {
                self.retention(probe, account, permission, (retention, session)).await?;
            }
        }
        Ok(())
    }

    /// One permission and retention, alone and with each addition.
    async fn retention(
        &mut self,
        probe: &Probe<'_>,
        account: &Launch,
        permission: Permission,
        (retention, session): (&str, Session<'_>),
    ) -> Result<()> {
        let (provider, platform) = (probe.provider, probe.platform);
        let prefix = format!("{}/{retention}", permission.name());
        let launch = probe.base_run(permission, session)?;
        let listed = Route {
            profile: Profile::parse(permission.name()),
            ..Route::default()
        };
        let tools = Route { native_tools: true, ..listed };
        self.check(probe, (prefix.clone(), listed), &[account, &launch]).await?;
        let route = RunRoute::new(provider, platform, permission, session);
        if evidence::supports_turn_limit(route, probe.executable) {
            let mut capped = probe.base_run(permission, session)?;
            crate::rules::turn_limit::add_to_launch(&mut capped, 1);
            let key = format!("{prefix}/max_turns");
            self.check(probe, (key, listed), &[account, &capped]).await?;
        }
        let candidate = |tool| {
            crate::rules::run_rules::native_tool_candidate(
                tool, provider.name(), platform.name(), permission.name(), retention,
            )
        };
        if candidate("web_search") {
            let mut launch = launch;
            launch.enable_claude_web_search(permission);
            let key = format!("{prefix}/web_search");
            self.check(probe, (key, tools), &[account, &launch]).await?;
        }
        if candidate(codex_app_server::image_generation::TOOL) {
            let launch = codex_app_server::image_generation::launch(config_path(probe.cwd)?, false);
            let key = format!("{prefix}/image_generation");
            self.check(probe, (key, tools), &[account, &launch]).await?;
        }
        for opt_in in RunOptIn::ALL {
            let launch = opt_in_launch(probe.run_target(), permission, session, opt_in)?;
            let key = format!("{prefix}/{}", opt_in.name());
            self.check(probe, (key, listed), &[account, &launch]).await?;
        }
        Ok(())
    }

    /// Why a configured run is not possible here, or None.
    async fn configured(
        &mut self,
        probe: &Probe<'_>,
        version_facts: &crate::install::compat::VersionFacts,
    ) -> Result<Option<String>> {
        let route = Route {
            profile: Profile::Configured,
            ..Route::default()
        };
        if let Some(failure) = probe.run_refusal(route) {
            return Ok(Some(failure.message));
        }
        if !evidence::configured(probe.provider, probe.platform) {
            return Ok(Some(evidence::CONFIGURED_UNAVAILABLE.to_owned()));
        }
        let launch = match probe.provider {
            Provider::Claude => claude_session::configured_requirements(),
            Provider::Codex => codex_app_server::configured_launch(),
        };
        Ok(match self.installation.missing(&[&launch]).await? {
            Some(problem) => Some(problem),
            None => version_facts
                .configured_failure()
                .map(|failure| failure.message),
        })
    }
}

async fn interactive_candidate(probe: Probe<'_>) -> Option<Installation<'_>> {
    // A chat that is refused is not looked for.
    if probe.refusal(Operation::Chat).is_some() {
        return None;
    }
    let provider = probe.provider;
    let requirements = match provider {
        Provider::Claude if claude_session::supported(provider) => claude_session::requirements(),
        Provider::Codex if evidence::supports(provider, evidence::INTERACTIVE) => {
            codex_app_server::launch()
        }
        _ => return None,
    };
    probe.select(&[&requirements]).await.ok()
}

/// The facts of a chat the mode refuses: nothing was looked for.
fn refused_interactive_facts(info: &mut ProviderInfo, failure: &Failure) {
    let version = info.version.as_deref();
    let mut facts =
        operation_facts("interactive", info.provider, version, false, Some(&failure.message));
    facts["route_checks"] = json!({});
    facts["deferred"] = json!([]);
    info.feature_checks.get_or_insert_with(|| json!({}))["interactive"] = facts;
}

async fn add_interactive_facts(info: &mut ProviderInfo, candidate: &mut Installation<'_>) {
    let provider = info.provider;
    candidate.limit_discovery_budget();
    let same = candidate
        .argv
        .first()
        .map(|path| platform::display_path(path))
        == info.executable;
    let mut facts = operation_facts(
        "interactive",
        provider,
        info.version.as_deref().filter(|_| same),
        candidate.compatible(),
        candidate.problem.as_deref(),
    );
    facts["source"] = json!(if same { "base" } else { "fallback" });
    facts["deferred"] = json!(["account", "workspace_trust", "runtime", "rpc", "credentials"]);
    let optional = async {
        let (version, ephemeral_error) = candidate.session_version_facts().await?;
        let ephemeral_error = ephemeral_error.map(|failure| failure.to_json());
        let mut route_checks = Map::new();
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
            if provider == Provider::Claude {
                let mut windowed = launch;
                claude_session::add_window(&mut windowed, Some(0));
                route_checks.insert(
                    format!("user_cli/{retention}/{}", context::WINDOW),
                    json!(candidate.missing(&[&windowed]).await?),
                );
            }
        }
        Ok(json!({"version": version, "ephemeral_error": ephemeral_error, "route_checks": route_checks}))
    }
    .await;
    info.feature_checks.get_or_insert_with(|| json!({}))["interactive"] =
        optional_facts(facts, optional);
}

/// Keep optional probe failures separate from the already collected base facts.
fn optional_facts(mut facts: Value, checked: Result<Value>) -> Value {
    match checked {
        Ok(extra) => facts
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone()),
        Err(error) => facts["probe_error"] = error.into_failure().to_json(),
    }
    facts
}

/// Add the subscription results of a compatible installation.
async fn account_info(
    info: &mut ProviderInfo,
    installation: &mut Installation<'_>,
    cwd: &Path,
    (include_usage, local_only): (bool, LocalOnly),
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if let Some(problem) = installation.problem.clone() {
        return Err(Failure::unsupported(problem).into());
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
        local_only,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A run with live text takes another launch than a plain one.
    #[test]
    fn the_probe_asks_for_the_launch_of_a_restricted_codex_stream() {
        let cwd = crate::system::platform::TemporaryDirectory::for_test();
        let target = (Provider::Codex, LocalOnly::Off, cwd.path());
        let scope = |permission, opt_in| {
            opt_in_launch(target, permission, Session::Ephemeral, opt_in).unwrap().scope
        };
        assert_eq!(scope(Permission::PromptOnly, RunOptIn::AnswerDeltas), ["app-server"]);
        assert_eq!(scope(Permission::PromptOnly, RunOptIn::OutputSchema), ["exec"]);
        assert_eq!(scope(Permission::WorkspaceRead, RunOptIn::AnswerDeltas), ["exec"]);
    }
}
