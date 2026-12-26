//! How `fake-cli` answers one invocation: the context and scenario lookup
//! here, one module per job below.

pub(crate) mod account;
pub(crate) mod argv;
mod input;
pub(crate) mod metadata;
pub(crate) mod mutation;
pub(crate) mod run;
pub(crate) mod steps;
mod system;

use fake_cli::scenario::{self, Observer};
use fake_cli::steps::status;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// Exit code when the scenario has no answer for this invocation.
pub(crate) const UNCONFIGURED_EXIT: i32 = 3;

pub(crate) type Outcome = Result<i32, String>;

/// Where relative scenario paths resolve, and where observations go.
pub(crate) struct Context<'a> {
    pub(crate) base: PathBuf,
    pub(crate) observer: Option<&'a Observer>,
}

impl Context<'_> {
    pub(crate) fn path(&self, value: &str) -> Result<PathBuf, String> {
        scenario::resolve(&self.base, value)
    }

    pub(crate) fn record(&self, entry: Value) -> Result<(), String> {
        self.observer
            .map_or(Ok(()), |observer| observer.record(entry))
    }
}

pub(crate) fn section<'a>(scenario: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    scenario.get(name).and_then(Value::as_object)
}

/// The section an invocation is answered from. A scenario without it says so,
/// and the caller exits with `UNCONFIGURED_EXIT`.
pub(crate) fn configured<'a>(scenario: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    let found = section(scenario, name);
    if found.is_none() {
        eprintln!("fake-cli: no {name} configured");
    }
    found
}

pub(crate) fn exit_code(section: &Map<String, Value>, default: i32) -> Result<i32, String> {
    Ok(status(section, "exit_code")?.unwrap_or(default))
}
