//! The `list_providers` request.

use super::Inbound;
use crate::wire::fields::{Fields, deadline, executable};
use crate::wire::members::{Field, Projection, plain};
use serde_json::{Map, Value};

/// A validated `list_providers` frame.
#[derive(Debug)]
pub struct InventoryFrame {
    pub operation_facts_v1: bool,
    pub windows_install: bool,
    pub operation: Option<String>,
    pub include_usage: bool,
    pub include_models: bool,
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
    plain("operation"),
    plain("deadline_seconds"),
    Field {
        name: "executables",
        projection: Projection::Object(&[plain("codex"), plain("claude")]),
    },
];

pub(super) fn parse_inventory(frame: &Map<String, Value>) -> Inbound {
    let fields = Fields(frame);
    let parsed = (|| {
        let include_usage = fields
            .get("include_usage")
            .and_then(Value::as_bool)
            .ok_or(())?;
        let deadline_seconds = deadline(frame)?;
        let (codex, claude) = match fields.get("executables") {
            None => (None, None),
            Some(Value::Object(executables)) => (
                executable(executables.get("codex"))?,
                executable(executables.get("claude"))?,
            ),
            Some(_) => return Err(()),
        };
        let operation = match fields.get("operation") {
            None => None,
            Some(Value::String(value))
                if matches!(value.as_str(), "run" | "interactive" | "auth") =>
            {
                Some(value.clone())
            }
            _ => return Err(()),
        };
        let include_models = match fields.get("include_models") {
            None => false,
            Some(value) => value.as_bool().ok_or(())? && matches!(operation.as_deref(), None | Some("run")),
        };
        let operation = if include_models && operation.is_none() { Some("run".into()) } else { operation };
        let auth_opt_in = |name| match fields.get(name) {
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
            include_usage,
            include_models,
            deadline_seconds,
            codex,
            claude,
        })
    })();
    parsed.map_or(Inbound::InvalidInventory, Inbound::Inventory)
}
