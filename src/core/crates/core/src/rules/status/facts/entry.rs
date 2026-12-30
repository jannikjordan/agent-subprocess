//! The members of one inventory entry.

use super::{
    Facts, MAX_ITEMS, MAX_PATH, auth, candidate, list, object, optional_member, optional_text,
    problem, text, text_within, texts,
};
use crate::providers::Provider;
use crate::rules::model_catalog::REPLY_BUDGET;
use crate::rules::run_rules::table;
use serde_json::Value;

const MEMBERS: [&str; 15] = [
    "provider", "executable", "version", "compatible", "auth_status", "auth_source", "plan",
    "limits", "usage_status", "error", "features", "models", "model_catalog_error",
    "feature_checks", "operation_facts_v1",
];

/// The entry, without what the frame says beside it.
pub(super) fn read(value: &Value) -> Option<Facts> {
    let entry = object(value, &MEMBERS)?;
    let provider = Provider::parse(entry.get("provider")?.as_str()?)?;
    let executable = match entry.get("executable") {
        None | Some(Value::Null) => None,
        Some(path) => Some(text_within(path, MAX_PATH)?),
    };
    let version = optional_member(entry, "version")?;
    let compatible = match entry.get("compatible") {
        None => None,
        Some(value) => Some(value.as_bool()?),
    };
    let plan = optional_member(entry, "plan")?;
    for (name, states) in [
        ("auth_status", table::AUTH_STATUSES),
        ("auth_source", table::AUTH_SOURCES),
        ("usage_status", table::USAGE_STATUSES),
    ] {
        if let Some(state) = optional_member(entry, name)? {
            states.contains(&state.as_str()).then_some(())?;
        }
    }
    if let Some(limits) = entry.get("limits") {
        list(limits, MAX_ITEMS)?.iter().try_for_each(window)?;
    }
    let error = entry.get("error").map_or(Some(None), error)?;
    let catalog = entry.get("model_catalog_error").map_or(Some(None), self::error)?;
    let checks = match entry.get("feature_checks") {
        None => None,
        Some(value) => Some(object(value, &["run", "interactive", "auth"])?),
    };
    let check = |name| checks.and_then(|checks| checks.get(name));
    let binding = candidate::Entry {
        provider,
        version: version.as_deref(),
        compatible,
    };
    let run = check("run").map_or(Some(None), |facts| candidate::run(facts, &binding).map(Some))?;
    let interactive = check("interactive")
        .map_or(Some(None), |facts| candidate::interactive(facts, &binding).map(Box::new).map(Some))?;
    let routes = check("auth").map_or(Some(Vec::new()), auth::routes)?;
    let negotiated = match entry.get("operation_facts_v1") {
        None => auth::Negotiated::default(),
        Some(value) => auth::negotiated(
            value,
            &auth::Reported {
                provider,
                executable: executable.as_deref(),
                version: version.as_deref(),
                compatible,
                code: error.as_ref().map(|error| error.0.as_str()),
            },
        )?,
    };
    Some(Facts {
        provider,
        executable: executable.is_some(),
        plan,
        error_message: error.map(|error| error.1),
        features: entry.get("features").map_or(Some(Vec::new()), texts)?,
        core_features: Vec::new(),
        requested: None,
        models_listed: match entry.get("models") {
            None => false,
            Some(value) => models(value)?,
        },
        model_catalog_error: catalog.map(|error| error.1),
        run,
        interactive,
        auth: routes,
        detection: negotiated.detection,
        gui: negotiated.gui,
    })
}

/// The code and message of an error, or None for null.
fn error(value: &Value) -> Option<Option<(String, String)>> {
    if value.is_null() {
        return Some(None);
    }
    let error = object(value, &["code", "message", "reason", "tool", "remedy", "resets_at"])?;
    for name in ["reason", "tool", "remedy", "resets_at"] {
        optional_member(error, name)?;
    }
    let code = text(error.get("code")?)?;
    if !table::RUN_ERROR_CODES.contains(&code.as_str()) {
        return None;
    }
    Some(Some((code, problem(error.get("message")?)?)))
}

fn window(value: &Value) -> Option<()> {
    let window = object(value, &["kind", "used_percent", "resets_at", "window_minutes"])?;
    let kind = window.get("kind")?.as_str()?;
    let used = window.get("used_percent")?.as_f64()?;
    optional_text(window.get("resets_at")?)?;
    window.get("window_minutes")?.as_u64()?;
    (matches!(kind, "session" | "weekly") && (0.0..=100.0).contains(&used)).then_some(())
}

/// Whether models were listed, after their shape is checked. A CLI's reply
/// bounds its texts and lists only as a whole.
fn models(value: &Value) -> Option<bool> {
    // The two shapes a listing has, without and with `model_names`.
    const SELECTORS: [&str; 6] = ["id", "model", "display_name", "effort_levels", "context_window", "aliases"];
    const NAMES: [&str; 7] =
        ["id", "display_name", "effort_levels", "context_window", "family", "is_latest", "is_default"];
    let bounded = |value| text_within(value, REPLY_BUDGET);
    let names = |value| list(value, REPLY_BUDGET)?.iter().map(bounded).collect::<Option<Vec<_>>>();
    for model in list(value, MAX_ITEMS)? {
        if let Some(model) = object(model, &SELECTORS) {
            bounded(model.get("model")?)?;
            names(model.get("aliases")?)?;
        } else {
            let model = object(model, &NAMES)?;
            let family = model.get("family")?;
            if !family.is_null() {
                bounded(family)?;
            }
            model.get("is_latest")?.as_bool()?;
            model.get("is_default")?.as_bool()?;
        }
        let model = model.as_object()?;
        for name in ["id", "display_name"] {
            bounded(model.get(name)?)?;
        }
        names(model.get("effort_levels")?)?;
        let window = model.get("context_window")?;
        if !window.is_null() {
            window.as_u64()?;
        }
    }
    Some(true)
}
