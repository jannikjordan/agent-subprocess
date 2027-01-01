//! The one table of what "local only" offers, keyed by operation and route.
//! It is asked before anything is started. A route that is not listed is
//! refused.

use crate::account::host_auth::Method;
use super::refused;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::system::policy::LocalOnly;

/// What an inbound operation does. Every frame that can start a process names
/// one, so a new operation does not compile without an entry.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Operation {
    Run(Route),
    /// An interactive chat.
    Chat,
    /// Account status reading.
    Probe { extra_arguments: bool },
    /// Usage reading.
    Usage { extra_arguments: bool },
    /// Model catalog reading.
    Models { extra_arguments: bool },
    SignIn { method: Option<Method>, extra_arguments: bool },
    SignOut { extra_arguments: bool },
    Trust,
    Install,
    /// Reads the installed and the available version; no updater starts.
    UpdateCheck,
    Update,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Profile {
    PromptOnly,
    WorkspaceRead,
    AppTools,
    Configured,
    #[default]
    Unlisted,
}

impl Profile {
    pub(crate) fn parse(permissions: &str) -> Self {
        match permissions {
            "prompt_only" => Self::PromptOnly,
            "workspace_read" => Self::WorkspaceRead,
            "app_tools" => Self::AppTools,
            "user_cli" => Self::Configured,
            _ => Self::Unlisted,
        }
    }
}

/// What a run asks for beyond text. Resume, the usage guard, run usage and app
/// tools need no entry of their own: the profile and the provider decide them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) profile: Profile,
    pub(crate) images: bool,
    /// Provider tools: web search, image generation and the like.
    pub(crate) native_tools: bool,
    pub(crate) extra_arguments: bool,
    /// The run signs in with an API key; the mode proves a personal plan.
    pub(crate) api_key: bool,
    /// Additions to a text answer, offered where the held route serves them.
    pub(crate) output_schema: bool,
    pub(crate) reports: bool,
    pub(crate) answer_deltas: bool,
    pub(crate) turn_limit: bool,
}

/// Refuse what the mode does not offer. Without the mode nothing is asked.
pub(crate) fn check(local: LocalOnly, provider: Provider, operation: Operation) -> Result<(), Failure> {
    if !local.is_on() {
        return Ok(());
    }
    rule(provider, operation).map_or(Ok(()), |(function, rule)| Err(refused(function, rule)))
}

/// The function an operation is, and the rule that refuses it.
fn rule(provider: Provider, operation: Operation) -> Option<(&'static str, &'static str)> {
    let named = |function, rule: Option<&'static str>| rule.map(|rule| (function, rule));
    match operation {
        Operation::Chat => Some(("An interactive chat", "it loads the user's setup")),
        Operation::Trust => Some(("A workspace trust change", "the mode does not change the CLI setup")),
        Operation::Install => Some(("Installing a CLI", "the administrator installs the programs")),
        // Its version probe passes the start gate and its request is closed.
        Operation::UpdateCheck => None,
        Operation::Update => named("Updating a CLI", update_rule(provider)),
        Operation::Run(route) => named(
            "This run",
            route_rule(route).or_else(|| provider_rule(provider, route)),
        ),
        Operation::Probe { extra_arguments } => {
            named("Reading the CLI status", executable_rule(extra_arguments))
        }
        Operation::Usage { extra_arguments } => {
            named("Reading the usage", executable_rule(extra_arguments))
        }
        Operation::Models { extra_arguments } => {
            named("Reading the models", executable_rule(extra_arguments))
        }
        Operation::SignIn { method, extra_arguments } => named(
            "This sign-in",
            sign_in_rule(provider, method).or_else(|| executable_rule(extra_arguments)),
        ),
        Operation::SignOut { extra_arguments } => {
            named("Sign-out", executable_rule(extra_arguments))
        }
    }
}

/// What a run of one provider cannot do beyond the common rules. Codex runs on
/// an isolated App Server thread, which serves text only.
fn provider_rule(provider: Provider, route: Route) -> Option<&'static str> {
    if provider == Provider::Claude {
        return None;
    }
    match route.profile {
        Profile::WorkspaceRead => Some("Codex needs its shell tool to read the workspace"),
        Profile::AppTools => Some("app tools are not qualified for Codex"),
        _ if route.reports => Some("reports are not qualified for Codex"),
        _ if route.answer_deltas => Some("answer deltas are not qualified for Codex"),
        _ if route.turn_limit => Some("a turn limit is not qualified for Codex"),
        _ => None,
    }
}

/// An update has its own entry: a provider whose runs the mode offers is not
/// by that shown to update closed.
fn update_rule(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Codex => Some("the Codex update is not qualified for the mode yet"),
        Provider::Claude => None,
    }
}

/// Claude runs every one of its sign-ins with the switches of the mode. Codex
/// has the one by code.
fn sign_in_rule(provider: Provider, method: Option<Method>) -> Option<&'static str> {
    match provider {
        Provider::Claude => (!matches!(method, Some(Method::Code | Method::Gui | Method::Terminal)))
            .then_some("only sign-in by code, in a window or in a terminal is offered"),
        Provider::Codex => (method != Some(Method::by_code(provider)))
            .then_some("only sign-in by code is offered"),
    }
}

fn executable_rule(extra_arguments: bool) -> Option<&'static str> {
    extra_arguments.then_some("an executable with extra arguments is not allowed")
}

/// The rules of a run that apply to every provider the mode offers.
pub(super) fn route_rule(route: Route) -> Option<&'static str> {
    match route.profile {
        Profile::PromptOnly | Profile::WorkspaceRead | Profile::AppTools => {}
        Profile::Configured => return Some("configured runs load the user's setup"),
        Profile::Unlisted => return Some("this permission profile is not listed"),
    }
    if route.images {
        Some("image input is not qualified yet")
    } else if route.native_tools {
        Some("provider tools are not qualified")
    } else if route.api_key {
        Some("an API key has no personal plan to prove")
    } else {
        executable_rule(route.extra_arguments)
    }
}
