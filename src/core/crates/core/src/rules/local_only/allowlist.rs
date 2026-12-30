//! The one table of what "local only" offers, keyed by operation and route.
//! It is asked before anything is started. A route that is not listed is
//! refused.

use super::refused;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::system::policy::LocalOnly;

/// Closes every Claude entry that starts a process until the proof before the
/// prompt exists. The change that adds the proof deletes this constant and its
/// branch in [`provider_rule`]; it must not survive as `true`.
const CLAUDE_PROOF: bool = false;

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
    SignIn { by_code: bool, extra_arguments: bool },
    SignOut { extra_arguments: bool },
    Trust,
    Install,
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

/// What a run asks for beyond text. Resume, answer deltas, output schema,
/// reports, the usage guard, turn limits, run usage and app tools are offered
/// and so are not listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) profile: Profile,
    pub(crate) images: bool,
    /// Provider tools: web search, image generation and the like.
    pub(crate) native_tools: bool,
    pub(crate) tool_inventory: bool,
    pub(crate) extra_arguments: bool,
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
        Operation::Update => Some(("Updating a CLI", "the administrator updates the programs")),
        Operation::Run(route) => named(
            "This run",
            provider_rule(provider).or_else(|| route_rule(route)),
        ),
        Operation::Probe { extra_arguments } => named(
            "Reading the CLI status",
            provider_rule(provider).or_else(|| executable_rule(extra_arguments)),
        ),
        Operation::Usage { extra_arguments } => named(
            "Reading the usage",
            provider_rule(provider).or_else(|| executable_rule(extra_arguments)),
        ),
        Operation::Models { extra_arguments } => named(
            "Reading the models",
            provider_rule(provider).or_else(|| executable_rule(extra_arguments)),
        ),
        Operation::SignIn { by_code, extra_arguments } => named(
            "This sign-in",
            provider_rule(provider)
                .or_else(|| (!by_code).then_some("only sign-in by code is offered"))
                .or_else(|| executable_rule(extra_arguments)),
        ),
        Operation::SignOut { extra_arguments } => named(
            "Sign-out",
            provider_rule(provider).or_else(|| executable_rule(extra_arguments)),
        ),
    }
}

fn provider_rule(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Codex => Some("Codex is not qualified for the mode yet"),
        Provider::Claude if !CLAUDE_PROOF => {
            Some("the proof that Claude Code runs locally is not built yet")
        }
        Provider::Claude => None,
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
    } else if route.tool_inventory {
        Some("the tool inventory report is not qualified yet")
    } else {
        executable_rule(route.extra_arguments)
    }
}
