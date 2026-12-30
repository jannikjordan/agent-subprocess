//! Whether a Claude process may start with "local calls only": the managed
//! sources of this computer, the organization settings cached in the account
//! folder and the subscription plan. What was read is checked again by the
//! spawner right before the process starts. A write by the same user between
//! that check and the CLI's own read stays possible.

use crate::account::trust::{
    Budget, LocalSources, harmless_setting, local_sources, managed_documents, managed_fixture,
    registry_documents,
};
use crate::base::failure::{Failure, Result};
use crate::providers::{Provider, local_only_switches};
use crate::rules::local_only::refused;
use crate::screening::user_cli::screen::Screen;
use crate::screening::user_cli::screen::claude::parse;
use crate::system::policy::LocalOnly;
use crate::system::process::{InputGate, StartGate, Stop, before_stop, bounded_fs, restricted_environment};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const PLANS: [&str; 2] = ["pro", "max"];
const CACHE: &str = "the organization settings cached in the account folder (remote-settings.json) are not empty";
const UNREADABLE: &str = "a managed Claude settings source or the account folder cannot be read safely; each must be a plain file or folder reached without links";
const LOOSER: &str = "a managed Claude settings source of this computer sets more than local calls allow";
const SERVERS: &str = "this computer has a managed-mcp.json, which Claude Code does not combine with the closed MCP configuration of this mode";
const CHANGED: &str = "a settings source or the account folder changed before the start";

/// Only personal subscriptions run: an organization's settings can arrive
/// during startup.
pub(crate) fn check_plan(local_only: LocalOnly, plan: &str) -> std::result::Result<(), Failure> {
    if local_only == LocalOnly::Off || PLANS.contains(&plan) {
        return Ok(());
    }
    Err(refused("Claude", "only a Pro or Max subscription is offered"))
}

/// Check every managed source before one Claude process of `function` starts.
/// The account folder is the one that process is given. Nothing is changed.
/// The returned gate belongs to that start.
pub(crate) async fn admit_start(
    local_only: LocalOnly,
    function: &'static str,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<StartGate> {
    if local_only == LocalOnly::Off {
        return Ok(StartGate::outside_local_only());
    }
    let profile = Provider::Claude
        .store(&restricted_environment(), cwd)
        .ok_or_else(|| refused(function, "the account folder cannot be determined"))?;
    let fixture = managed_fixture();
    let read = {
        let (profile, fixture): (PathBuf, _) = (profile, fixture.clone());
        bounded_fs(
            "claude-local-only-sources",
            deadline,
            "The managed Claude settings could not be read.",
            move || Ok(local_sources(&profile, fixture.as_deref(), deadline)),
        )
    };
    let sources = before_stop(read, stop, deadline)
        .await??
        .map_err(|failure| unread(function, failure))?;
    let gate = judge_sources(function, sources, fixture, stop, deadline).await?;
    #[cfg(test)]
    let gate = noted(function, gate);
    Ok(StartGate::checked(gate))
}

#[cfg(test)]
tokio::task_local! {
    /// The function of every start whose gate the spawner asked.
    pub(crate) static TEST_ASKED_STARTS: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>;
}

/// A test counts the gates that reach the spawner against the processes.
#[cfg(test)]
fn noted(function: &'static str, mut gate: InputGate) -> InputGate {
    let Ok(asked) = TEST_ASKED_STARTS.try_with(Clone::clone) else { return gate };
    Box::new(move || {
        asked.lock().unwrap().push(function);
        gate()
    })
}

fn unread(function: &str, failure: Failure) -> Failure {
    if failure.code == "timeout" { failure } else { refused(function, UNREADABLE) }
}

/// Judge what was read and keep its witnesses for the start.
async fn judge_sources(
    function: &'static str,
    sources: LocalSources,
    fixture: Option<PathBuf>,
    stop: &Stop,
    deadline: Instant,
) -> Result<InputGate> {
    let LocalSources { screen, cache, servers, managed, registry } = sources;
    if cache.is_some_and(|cache| !parse(&cache).is_ok_and(|settings| settings.is_empty())) {
        return Err(refused(function, CACHE).into());
    }
    if servers {
        return Err(refused(function, SERVERS).into());
    }
    let documents = match managed_documents(managed, Budget::default(), stop, deadline).await {
        Ok(documents) => documents,
        Err(error) if matches!(error.code, "cancelled" | "timeout") => return Err(error.into()),
        Err(_) => None,
    };
    for document in documents.ok_or_else(|| refused(function, UNREADABLE))? {
        let settings = parse(&document).map_err(|_| refused(function, UNREADABLE))?;
        if !judged(&settings) {
            return Err(refused(function, LOOSER).into());
        }
    }
    Ok(unchanged(function, screen, registry, fixture, deadline))
}

fn unchanged(
    function: &'static str,
    screen: Screen,
    registry: Vec<String>,
    fixture: Option<PathBuf>,
    deadline: Instant,
) -> InputGate {
    Box::new(move || {
        screen.recheck_namespace(deadline).map_err(|failure| match failure.code {
            "timeout" => failure,
            _ => refused(function, CHANGED),
        })?;
        let now = registry_documents(fixture.as_deref()).ok();
        if now.as_ref() == Some(&registry) { Ok(()) } else { Err(refused(function, CHANGED)) }
    })
}

/// Whether one managed source only repeats a switch of the mode, is stricter
/// or is harmless. Hooks, helpers, other variables and looser values are not.
/// The check before the start and the proof before the prompt both ask this.
pub(crate) fn judged(settings: &Map<String, Value>) -> bool {
    let switches = local_only_switches();
    settings.iter().all(|(name, value)| {
        let repeated = match (value, switches.get(name)) {
            // An `env` may set some of the variables, each to the same value.
            (Value::Object(set), Some(Value::Object(ours))) => {
                set.iter().all(|(name, value)| ours.get(name) == Some(value))
            }
            (value, Some(ours)) => value == ours,
            (value, None) => name == "channelsEnabled" && *value == Value::Bool(false),
        };
        repeated || harmless_setting(name, value)
    })
}

#[cfg(test)]
mod tests;
