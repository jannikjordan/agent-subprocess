//! The provider inventory: one entry per provider, with what its probes found.

use crate::account::auth::{AuthSource, Window};
use crate::account::host_auth::{Method, probe_routes};
use crate::base::failure::{Error, Failure, os_failure};
use crate::install::compat::HelpCache;
use crate::providers::{Provider, claude_session};
use crate::rules::evidence;
use crate::rules::local_only::{Operation, Profile, Route, check};
use crate::rules::status::facts::APP_PARTS;
use crate::system::platform;
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use crate::system::policy::LocalOnly;
use crate::system::process::{CHILD_ENVIRONMENT, Stop, StopReason};
use crate::wire::protocol::InventoryFrame;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::deadline_after;
use super::probe::probe_provider;

/// One inventory entry, built up as the probes succeed.
pub struct ProviderInfo {
    pub(crate) provider: Provider,
    pub(crate) executable: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) compatible: bool,
    /// The run opt-ins requestable on the local fresh prompt_only route.
    pub(super) features: Vec<&'static str>,
    pub(super) interactive: bool,
    pub(crate) feature_checks: Option<Value>,
    pub(crate) gui_sign_in_reason: Option<&'static str>,
    pub(crate) auth_status: &'static str,
    pub(crate) auth_source: Option<AuthSource>,
    pub(crate) plan: Option<String>,
    pub(super) limits: Vec<Window>,
    pub(super) usage_status: &'static str,
    pub(super) models: Option<Vec<crate::rules::model_catalog::Model>>,
    pub(super) model_catalog_error: Option<Failure>,
    pub(super) model_names: bool,
    pub(super) model_aliases: bool,
    pub(crate) error: Option<Failure>,
}

impl ProviderInfo {
    pub(super) fn to_json(&self) -> Value {
        let auth_known = self.auth_status != "unknown";
        let mut entry = json!({
            "provider": self.provider.name(),
            "executable": self.executable,
            "version": self.version,
            "compatible": self.compatible,
            "auth_status": self.auth_status,
            "plan": self.plan.as_deref().filter(|_| auth_known),
            "limits": self.limits.iter().map(Window::to_json).collect::<Vec<_>>(),
            "usage_status": self.usage_status,
            "error": self.error.as_ref().map(Failure::to_json),
        });
        if let Some(source) = self.auth_source.filter(|_| auth_known) {
            entry["auth_source"] = json!(source);
        }
        let mut features = self.features.clone();
        if let Some(models) = &self.models {
            entry["models"] = crate::rules::model_catalog::listing(self.provider, models, self.model_names);
            features.push(crate::rules::model_catalog::FEATURE);
        }
        if let Some(error) = &self.model_catalog_error {
            entry["model_catalog_error"] = error.to_json();
        }
        if self.model_aliases {
            features.push(crate::rules::model_catalog::ALIASES);
        }
        if self.interactive {
            features.push(evidence::INTERACTIVE);
            features.extend(
                evidence::PERMISSION_MODES
                    .iter()
                    .map(|&(_, feature)| feature)
                    .filter(|feature| evidence::supports(self.provider, feature)),
            );
        }
        if !features.is_empty() {
            entry["features"] = json!(features);
        }
        if let Some(checks) = &self.feature_checks {
            entry["feature_checks"] = checks.clone();
        }
        entry
    }
}

/// The facts every entry of `operation` starts with.
pub(super) fn operation_facts(
    operation: &str,
    provider: Provider,
    version: Option<&str>,
    compatible: bool,
    problem: Option<&str>,
) -> Value {
    let mut facts = json!({
        "source": "base", "version": version, "compatible": compatible, "problem": problem,
    });
    if operation == "run" {
        facts["capabilities"] = json!({});
        facts["session"] = json!(evidence::supports(provider, evidence::SESSION));
        facts["evidence"] = json!(evidence::inventory_routes(provider));
    } else {
        facts["minimum_version"] = json!(crate::install::compat::ephemeral_minimum(provider));
        facts["ephemeral_error"] = Value::Null;
        facts["evidence"] = json!(evidence::inventory_interactive(provider));
    }
    facts
}

#[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
pub(crate) async fn provider_info_for(
    provider: Provider,
    executable: Option<&[String]>,
    include_usage: bool,
    operation: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> ProviderInfo {
    let asked = (include_usage, false, LocalOnly::Off);
    provider_info_with_models(provider, executable, asked, operation, stop, deadline).await
}

/// An entry with nothing probed yet.
fn blank_info(provider: Provider, include_usage: bool) -> ProviderInfo {
    ProviderInfo {
        provider,
        executable: None,
        version: None,
        compatible: false,
        features: Vec::new(),
        interactive: false,
        feature_checks: None,
        gui_sign_in_reason: Some("unsupported_provider"),
        auth_status: "unknown",
        auth_source: None,
        plan: None,
        limits: Vec::new(),
        models: None,
        model_catalog_error: None,
        model_names: false,
        model_aliases: false,
        usage_status: if include_usage {
            "unavailable"
        } else {
            "not_requested"
        },
        error: None,
    }
}

async fn provider_info_with_models(
    provider: Provider,
    executable: Option<&[String]>,
    (include_usage, include_models, local_only): (bool, bool, LocalOnly),
    operation: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> ProviderInfo {
    let mut info = blank_info(provider, include_usage);
    if matches!(
        operation,
        Some("auth" | "auth_sign_in_probe" | "auth_with_gui")
    ) {
        crate::account::host_auth::inventory(
            operation == Some("auth_sign_in_probe"),
            operation == Some("auth_with_gui"),
            &mut info,
            executable,
            local_only,
            stop,
            deadline,
        )
        .await;
        return info;
    }
    let help = HelpCache::default();
    let isolated = provider == Provider::Claude && local_only != LocalOnly::Off;
    let profiles = isolated.then(ProfileDirectory::new).transpose();
    let folder = match &profiles {
        Ok(_) => crate::account::folder::environment(provider, stop, deadline).await,
        Err(failure) => Err(failure.clone().into()),
    };
    let profiles = profiles.ok().flatten();
    let (probed, folder) = match folder {
        Ok(folder) => {
            let probes = probe_provider(
                &mut info,
                (executable, &help),
                (include_usage, include_models, local_only),
                operation,
                stop,
                deadline,
            );
            let environment = probe_environment(&folder, profiles.as_ref(), provider, local_only);
            (CHILD_ENVIRONMENT.scope(environment, folder.keep(probes)).await, Some(folder))
        }
        Err(error) => (Err(error), None),
    };
    match probed {
        Ok(()) => {}
        Err(Error::Fail(failure)) => {
            info.auth_status = match failure.code {
                "auth_required" => "signed_out",
                "subscription_required" => "subscription_required",
                _ => "unknown",
            };
            info.error = Some(failure);
        }
        Err(Error::Os(error)) => {
            info.auth_status = "unknown";
            info.error = Some(os_failure(&error));
        }
    }
    if include_models && info.models.is_none() && info.model_catalog_error.is_none() {
        info.model_catalog_error = Some(crate::rules::model_catalog::unavailable());
    }
    if let Some(operation) = operation
        && info.feature_checks.is_none()
    {
        let problem = info.error.as_ref().map(|error| error.message.as_str());
        let mut facts =
            operation_facts(operation, provider, info.version.as_deref(), info.compatible, problem);
        facts["route_checks"] = json!({});
        facts["deferred"] = json!([]);
        info.feature_checks = Some(json!({operation: facts}));
    }
    if let Some(folder) = folder {
        let asked = (executable, local_only);
        let facts = app_tools_facts(&mut info, operation, asked, &help, stop, deadline);
        let environment = probe_environment(&folder, profiles.as_ref(), provider, local_only);
        CHILD_ENVIRONMENT.scope(environment, folder.keep(facts)).await;
    }
    info
}

/// The bound folder's environment, restricted in "local only".
pub(crate) fn probe_environment(
    folder: &crate::account::folder::Binding,
    profiles: Option<&ProfileDirectory>,
    provider: Provider,
    local_only: LocalOnly,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut environment = folder.environment.clone();
    crate::providers::restrict_environment(&mut environment, provider, local_only);
    // Present exactly for a Claude entry in the mode.
    if let Some(profiles) = profiles {
        super::isolate_profile(&mut environment, profiles);
    }
    environment
}

/// Facts about the app profile only extend an operation that has its own.
async fn app_tools_facts(
    info: &mut ProviderInfo,
    operation: Option<&str>,
    (executable, local_only): (Option<&[String]>, LocalOnly),
    help: &HelpCache,
    stop: &Stop,
    deadline: Instant,
) {
    let provider = info.provider;
    let extra_arguments = executable.is_some_and(|words| words.len() > 1);
    let app_run = Operation::Run(Route {
        profile: Profile::AppTools,
        extra_arguments,
        ..Route::default()
    });
    let route = match operation {
        Some("run") => Some(("run", claude_session::app_tools::Route::Run, app_run)),
        Some("interactive") => {
            Some(("interactive", claude_session::app_tools::Route::Session, Operation::Chat))
        }
        _ => None,
    };
    // What the mode refuses is not discovered.
    let route = route.filter(|(_, _, asked)| check(local_only, provider, *asked).is_ok());
    if let Some((operation, route, _)) = route
        && let Some(platform) = platform::current()
        && let Some(checks) = &mut info.feature_checks
        && checks[operation].is_object()
    {
        let discover = |named, system_prompt| {
            Box::pin(claude_session::app_tools::discovery_in(
                provider,
                claude_session::app_tools::Needs { route, named, system_prompt },
                platform,
                (executable, local_only),
                help.clone(),
                stop,
                deadline,
            ))
        };
        let (single, named, prompt) =
            tokio::join!(discover(false, false), discover(true, false), discover(false, true));
        checks[operation]["app_tools"] = single;
        checks[operation][claude_session::app_tools::MULTI_SERVER] = named;
        checks[operation][claude_session::app_tools::SYSTEM_PROMPT] = prompt;
    }
}

/// Probe both providers concurrently and return their entries.
pub(crate) async fn inventory(
    request: InventoryFrame,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) -> Vec<ProviderInfo> {
    let deadline = deadline_after(request.deadline_seconds, start);
    let claude_operation = if request.operation_facts_v1 {
        Some("auth_with_gui")
    } else {
        request.operation.as_deref()
    };
    let entry = |provider, executable, operation| {
        admitted_entry(local_only, provider, executable, &request, operation, stop, deadline)
    };
    let (codex, claude) = tokio::join!(
        entry(Provider::Codex, request.codex.as_deref(), request.operation.as_deref()),
        entry(Provider::Claude, request.claude.as_deref(), claude_operation),
    );
    let mut entries = vec![codex, claude];
    for entry in &mut entries {
        entry.model_names = request.model_names;
    }
    entries
}

/// One provider's entry. The table is asked for what the entry starts first
/// (the account status, or a plain run), and a refused one starts nothing. The
/// probes ask it again for every further launch.
async fn admitted_entry(
    local_only: LocalOnly,
    provider: Provider,
    executable: Option<&[String]>,
    request: &InventoryFrame,
    operation: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> ProviderInfo {
    let extra_arguments = executable.is_some_and(|words| words.len() > 1);
    let offered = |asked| check(local_only, provider, asked);
    // The sign-in that the facts of this operation would start.
    let sign_in = match operation {
        Some("auth_with_gui") => Some(Method::Gui),
        Some("auth_sign_in_probe") => Some(Method::by_code(provider)),
        _ => None,
    };
    let first = if sign_in.is_some() || operation == Some("auth") {
        Operation::Probe { extra_arguments }
    } else {
        Operation::Run(Route {
            profile: Profile::PromptOnly,
            extra_arguments,
            ..Route::default()
        })
    };
    let refused = offered(first).err();
    let no_sign_in = sign_in.is_some_and(|method| {
        offered(Operation::SignIn { method: Some(method), extra_arguments }).is_err()
    });
    let mut info = match refused {
        Some(failure) => {
            let mut info = blank_info(provider, request.include_usage);
            info.error = Some(failure);
            info
        }
        None => {
            let asked = (request.include_usage, request.include_models, local_only);
            let operation = if no_sign_in { Some("auth") } else { operation };
            provider_info_with_models(provider, executable, asked, operation, stop, deadline).await
        }
    };
    // Claude's sign-in facts need a reason of their own, never Codex's.
    if no_sign_in && provider == Provider::Claude && operation == Some("auth_with_gui") {
        info.gui_sign_in_reason = Some("unsupported_setting");
    }
    info
}

/// The probes ran before `failure`, so their success no longer holds. Every
/// run, chat and sign-in answer it closes repeats it, also where it reads an app part or a route
/// check instead of the probe error.
fn withdraw_checks(checks: &mut Value, provider: Provider, failure: &Failure) {
    // Sign-in facts show the entry's error only when negotiated. A route that
    // already refuses keeps its own text, so negotiated answers do not change.
    if let Some(routes) = checks.get_mut("auth").and_then(Value::as_object_mut) {
        for name in probe_routes(provider) {
            if let Some(open @ Value::Null) = routes.get_mut(*name) {
                *open = json!(failure.message);
            }
        }
    }
    for operation in ["run", "interactive"] {
        let Some(facts) = checks.get_mut(operation).and_then(Value::as_object_mut) else {
            continue;
        };
        // Also has to agree with the entry for a run's facts to be read back.
        facts.insert("compatible".to_owned(), json!(false));
        facts.insert("probe_error".to_owned(), failure.to_json());
        // The usage guard and image input read only the check of their route.
        if let Some(routes) = facts.get_mut("route_checks").and_then(Value::as_object_mut) {
            routes.values_mut().for_each(|problem| *problem = json!(failure.message));
        }
        for name in APP_PARTS {
            if let Some(part) = facts.get_mut(name).and_then(Value::as_object_mut) {
                part.insert("problem".to_owned(), json!(failure.message));
            }
        }
    }
}

/// Build inventory entries after cleanup so an invalid frame during cleanup
/// still fails every entry.
pub fn finish_inventory(
    entries: Vec<ProviderInfo>,
    stop: &Stop,
    cleanup: Option<Failure>,
    installer_facts: Option<[Value; 2]>,
) -> Vec<Value> {
    let invalid = stop.reason() == Some(StopReason::Invalid);
    entries
        .into_iter()
        .enumerate()
        .map(|(index, mut info)| {
            if let Some(failure) = if invalid {
                Some(Failure::invalid_frame())
            } else {
                cleanup.clone()
            } {
                if info.models.take().is_some() || info.model_catalog_error.is_some() {
                    info.model_catalog_error = Some(failure.clone());
                }
                info.model_aliases = false;
                if let Some(checks) = &mut info.feature_checks {
                    withdraw_checks(checks, info.provider, &failure);
                }
                info.error = Some(failure);
                info.compatible = false;
                info.auth_status = "unknown";
                if info.provider == Provider::Claude {
                    info.gui_sign_in_reason = Some("auth_check_failed");
                }
            }
            let facts = installer_facts.as_ref().map(|installers| {
                let mut facts = crate::account::host_auth::inventory_facts(&info);
                facts["install_cli"] = installers[index].clone();
                facts
            });
            if let Some(error) = &mut info.error {
                if error.code == "cli_too_old" {
                    *error = crate::account::host_auth::legacy_failure(error.clone());
                } else if error.code == "auth_flow_failed" {
                    *error = Failure::new("auth_check_failed", error.message.clone());
                }
            }
            let mut entry = info.to_json();
            if let Some(facts) = facts {
                entry["operation_facts_v1"] = facts;
            }
            entry
        })
        .collect()
}

/// The inventory answer to an invalid `list_providers` frame.
pub fn invalid_inventory() -> Vec<Value> {
    failed_inventory(&Failure::unreadable_frame())
}

/// An entry per provider that carries only `failure`: nothing was probed.
pub(crate) fn failed_inventory(failure: &Failure) -> Vec<Value> {
    Provider::ALL
        .iter()
        .map(|provider| {
            json!({
                "provider": provider.name(),
                "executable": null,
                "version": null,
                "compatible": false,
                "auth_status": "unknown",
                "plan": null,
                "limits": [],
                "usage_status": "not_requested",
                "error": failure.to_json(),
            })
        })
        .collect()
}

#[cfg(test)]
mod sign_in_facts;
