//! Whether a Claude process may start with "local calls only": the managed
//! sources of this computer, the organization settings cached in the account
//! folder and the subscription plan.

use crate::account::trust::{
    Budget, ManagedSources, harmless_setting, managed_documents, managed_fixture, managed_sources,
    read_document,
};
use crate::base::failure::{Failure, Result};
use crate::providers::claude_session::configured::Sources;
use crate::providers::{Provider, local_only_switches};
use crate::rules::local_only::refused;
use crate::screening::user_cli::screen::claude::parse;
use crate::system::policy::LocalOnly;
use crate::system::process::{Stop, before_stop, bounded_fs, restricted_environment};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

const PLANS: [&str; 2] = ["pro", "max"];
const CACHE: &str = "the organization settings cached in the account folder (remote-settings.json) are not empty";
const UNREADABLE: &str = "a managed Claude settings source cannot be read";
const LOOSER: &str = "a managed Claude settings source of this computer sets more than local calls allow";
const SERVERS: &str = "managed-mcp.json of this computer sets MCP servers";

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
pub(crate) async fn admit_start(
    local_only: LocalOnly,
    function: &'static str,
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if local_only == LocalOnly::Off {
        return Ok(());
    }
    let profile = Provider::Claude
        .store(&restricted_environment(), cwd)
        .ok_or_else(|| refused(function, "the account folder cannot be determined"))?;
    let fixture = managed_fixture();
    let read = bounded_fs(
        "claude-local-only-sources",
        deadline,
        "The managed Claude settings could not be read.",
        move || Ok(read(&profile, fixture.as_deref())),
    );
    let (managed, budget) = before_stop(read, stop, deadline)
        .await??
        .map_err(|rule| refused(function, rule))?;
    let documents = match managed_documents(managed, budget, stop, deadline).await {
        Ok(documents) => documents,
        Err(error) if matches!(error.code, "cancelled" | "timeout") => return Err(error.into()),
        Err(_) => None,
    };
    let documents = documents.ok_or_else(|| refused(function, UNREADABLE))?;
    judge(&documents).map_err(|rule| refused(function, rule).into())
}

type Read = (ManagedSources, Budget);

/// Read the sources, refusing what no later judgment has to see.
fn read(profile: &Path, fixture: Option<&Path>) -> std::result::Result<Read, &'static str> {
    let mut budget = Budget::default();
    let document = |path: PathBuf, budget: &mut Budget| {
        read_document(&path, budget).map_err(|_| UNREADABLE)
    };
    if let Some(cached) = document(profile.join("remote-settings.json"), &mut budget)?
        && !parse(&cached).is_ok_and(|settings| settings.is_empty())
    {
        return Err(CACHE);
    }
    let root = Sources(fixture.map(|root| root.join("policy"))).root().ok_or(UNREADABLE)?;
    if let Some(servers) = document(root.join("managed-mcp.json"), &mut budget)?
        && !parse(&servers).is_ok_and(|config| without_servers(&config))
    {
        return Err(SERVERS);
    }
    let managed = managed_sources(profile, fixture, &mut budget).map_err(|_| UNREADABLE)?;
    Ok((managed, budget))
}

fn without_servers(config: &Map<String, Value>) -> bool {
    config.iter().all(|(key, value)| {
        key == "mcpServers" && value.as_object().is_some_and(Map::is_empty)
    })
}

/// A source may only repeat a switch of the mode or a harmless setting. Hooks,
/// helpers, channels, other variables and looser values all refuse.
fn judge(documents: &[Vec<u8>]) -> std::result::Result<(), &'static str> {
    let switches = local_only_switches();
    for document in documents {
        let settings = parse(document).map_err(|_| UNREADABLE)?;
        for (name, value) in &settings {
            let repeated = match (value, switches.get(name)) {
                // An `env` may set some of the variables, each to the same value.
                (Value::Object(set), Some(Value::Object(ours))) => {
                    set.iter().all(|(name, value)| ours.get(name) == Some(value))
                }
                (value, Some(ours)) => value == ours,
                (_, None) => false,
            };
            if !repeated && !harmless_setting(name, value) {
                return Err(LOOSER);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
