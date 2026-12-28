//! Types and helpers every other module builds on.

pub(crate) mod exact_json;
pub(crate) mod failure;
#[cfg(debug_assertions)]
pub mod hooks;
#[cfg(not(debug_assertions))]
#[path = "hooks/disabled.rs"]
pub(crate) mod hooks;
pub(crate) mod limits;
pub(crate) mod schema_subset;
pub(crate) mod time;
