//! The `list_providers` request.

use super::Inbound;
use crate::rules::run_rules::table;
use crate::wire::fields::{deadline, executable};
use crate::wire::members::{Field, Projection, plain};
use serde_json::{Map, Value};

/// A validated `list_providers` frame.
#[derive(Debug)]
pub struct InventoryFrame {
    pub operation_facts_v1: bool,
    pub windows_install: bool,
    pub operation: Option<String>,
    /// The operation the application wrote, before `include_models` implies one.
    pub requested_operation: Option<String>,
    /// Whether each entry carries the default status answers.
    pub status_answers: bool,
    pub include_usage: bool,
    pub include_models: bool,
    /// Whether model entries carry families instead of launch selectors.
    pub model_names: bool,
    pub deadline_seconds: f64,
    pub codex: Option<Vec<String>>,
    pub claude: Option<Vec<String>>,
}

pub(super) const INVENTORY: &[Field] = &[
    plain("operation_facts_v1"),
    plain("windows_install"),
    plain("type"),
    plain("include_usage"),
    plain("include_models"),
    plain("model_names"),
    plain("operation"),
    plain("status_answers"),
    plain("deadline_seconds"),
    Field {
        name: "executables",
        projection: Projection::Object(&[plain("codex"), plain("claude")]),
    },
];

pub(super) fn parse_inventory(frame: &Map<String, Value>) -> Inbound {
    let parsed = (|| {
        let include_usage = frame
            .get("include_usage")
            .and_then(Value::as_bool)
            .ok_or(())?;
        let deadline_seconds = deadline(frame)?;
        let (codex, claude) = match frame.get("executables") {
            None => (None, None),
            Some(Value::Object(executables)) => (
                executable(executables.get("codex"))?,
                executable(executables.get("claude"))?,
            ),
            Some(_) => return Err(()),
        };
        let operation = match frame.get("operation") {
            None => None,
            Some(Value::String(value))
                if matches!(value.as_str(), "run" | "interactive" | "auth") =>
            {
                Some(value.clone())
            }
            _ => return Err(()),
        };
        let include_models = match frame.get("include_models") {
            None => false,
            Some(value) => value.as_bool().ok_or(())? && matches!(operation.as_deref(), None | Some(table::MODEL_OPERATION)),
        };
        let requested_operation = operation.clone();
        let operation = if include_models && operation.is_none() { Some(table::MODEL_OPERATION.into()) } else { operation };
        let model_names = match frame.get("model_names") {
            None => false,
            Some(value) => value.as_bool().ok_or(())?,
        };
        let status_answers = match frame.get("status_answers") {
            None => false,
            Some(value) => value.as_bool().ok_or(())?,
        };
        let auth_opt_in = |name| match frame.get(name) {
            None | Some(Value::Bool(false)) => Ok(false),
            Some(Value::Bool(true)) if operation.as_deref() == Some("auth") => Ok(true),
            _ => Err(()),
        };
        let operation_facts_v1 = auth_opt_in("operation_facts_v1")?;
        let windows_install = auth_opt_in("windows_install")?;
        Ok(InventoryFrame {
            operation_facts_v1,
            windows_install,
            operation,
            requested_operation,
            status_answers,
            include_usage,
            include_models,
            model_names,
            deadline_seconds,
            codex,
            claude,
        })
    })();
    parsed.map_or(Inbound::InvalidInventory, Inbound::Inventory)
}
