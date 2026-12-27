//! The settings of one run, from a `check` frame or from a `run` frame.

use super::setting::Setting;
use crate::base::exact_json::Decimal;
use crate::rules::run_rules::table;
use crate::system::platform::{self, Platform};
use serde_json::{Map, Value, json};

/// The setting an absent one stands for, from the schema of `check`.
fn default_setting(written: &str) -> Setting {
    serde_json::from_str(written)
        .ok()
        .as_ref()
        .and_then(Setting::read)
        .expect("a generated default is a setting")
}

#[derive(Debug)]
pub(crate) struct Selection {
    settings: Vec<(&'static str, Setting)>,
    /// The launcher the run names, which test evidence depends on.
    pub(crate) executable: Option<Vec<String>>,
    /// The system the run would start on. None on an unsupported one.
    pub(crate) platform: Option<Platform>,
}

impl Selection {
    /// The `selection` member of a `check` frame. None for an unknown setting
    /// or marker, which a core must not pass over.
    pub(crate) fn read(members: &Map<String, Value>) -> Option<Self> {
        let known = |name: &String| table::CHECK_SETTINGS.iter().any(|(known, _)| known == name);
        if !members.keys().all(known) {
            return None;
        }
        let settings = table::CHECK_SETTINGS
            .iter()
            .map(|(name, default)| {
                let setting = match members.get(*name) {
                    Some(value) => Setting::read(value)?,
                    None => default_setting(default),
                };
                Some((*name, setting))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            settings,
            executable: None,
            platform: platform::current(),
        })
    }

    pub(crate) fn get(&self, name: &str) -> &Setting {
        self.settings
            .iter()
            .find_map(|(known, setting)| (*known == name).then_some(setting))
            .expect("settings come from the table of defaults")
    }

    /// The settings as the frame carries them, where a str subclass is text
    /// like any other.
    pub(crate) fn framed(&self) -> Self {
        let framed = |setting: &Setting| match setting {
            Setting::Text { text, .. } => Setting::text_of(text),
            other => other.clone(),
        };
        Self {
            settings: self.settings.iter().map(|(name, value)| (*name, framed(value))).collect(),
            executable: self.executable.clone(),
            platform: self.platform,
        }
    }

    /// The settings a `run` frame carries. A value no SDK writes there reads
    /// as invalid: a frame cannot spell a marker.
    pub(crate) fn of_run(frame: &Map<String, Value>, executable: Option<Vec<String>>) -> Self {
        let settings = table::CHECK_SETTINGS
            .iter()
            .map(|(name, default)| {
                let written = match (*name, frame.get(*name)) {
                    ("prompt", value) => Some(prompt(frame, value)),
                    // The shape of a run frame requires one. Its absence is
                    // that frame's error, not a rule of the settings.
                    ("cwd", None) => Some(json!("")),
                    (_, None) => None,
                    ("output_schema" | "reports", Some(_)) => Some(json!({"$present": true})),
                    ("app_tools", Some(value)) => Some(app_tools(value)),
                    ("max_used_percent", Some(value)) => Some(thresholds(value)),
                    ("max_turns", Some(value)) => Some(whole_number(value)),
                    ("native_tools", Some(value)) => Some(tuple(value)),
                    ("model" | "effort", Some(value)) => Some(plain(value)),
                    // No SDK writes null: it spells an absent setting by
                    // leaving it out. A number beyond the range reads as null.
                    (_, Some(Value::Null)) => Some(invalid()),
                    (_, Some(value)) => Some(plain(value)),
                };
                let setting = written.map_or_else(
                    || default_setting(default),
                    |value| {
                        Setting::read(&value).unwrap_or(Setting::Invalid {
                            images: false,
                            unencodable: false,
                            nul: false,
                        })
                    },
                );
                (*name, setting)
            })
            .collect();
        Self {
            settings,
            executable,
            platform: platform::current(),
        }
    }
}

fn prompt(frame: &Map<String, Value>, value: Option<&Value>) -> Value {
    if frame.contains_key("images") {
        json!({"$present": true, "images": true})
    } else if value.is_some_and(Value::is_string) {
        json!({"$present": true})
    } else {
        invalid()
    }
}

/// A turn limit as a run frame carries it, its exact text. The core has
/// always taken every exact spelling of a whole number there.
fn whole_number(value: &Value) -> Value {
    value
        .as_str()
        .and_then(Decimal::read)
        .and_then(Decimal::as_i64)
        .map_or_else(invalid, |turns| json!(turns))
}

fn invalid() -> Value {
    json!({"$invalid": true})
}

fn plain(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(plain).collect()),
        Value::Object(_) => invalid(),
        other => other.clone(),
    }
}

/// The object a run frame carries as the exact text of a member.
fn raw_object(value: &Value) -> Option<Map<String, Value>> {
    serde_json::from_str(value.as_str()?).ok()
}

fn thresholds(value: &Value) -> Value {
    match raw_object(value) {
        Some(object) => {
            json!({"$pairs": object.iter().map(|(key, value)| json!([key, plain(value)])).collect::<Vec<_>>()})
        }
        None if value.as_str() == Some("null") => Value::Null,
        None => invalid(),
    }
}

fn tuple(value: &Value) -> Value {
    match value {
        Value::Array(items) => json!({"$tuple": items.iter().map(plain).collect::<Vec<_>>()}),
        other => plain(other),
    }
}

/// The config object of one server, without the members it does not name.
fn server(object: &Map<String, Value>) -> Value {
    let mut fields = Map::new();
    for (name, value) in object {
        let setting = match name.as_str() {
            "command" => plain(value),
            "args" | "allowed_tools" | "native_tools" => tuple(value),
            _ => return invalid(),
        };
        fields.insert(name.clone(), setting);
    }
    for name in ["args", "native_tools"] {
        fields.entry(name).or_insert_with(|| json!({"$tuple": []}));
    }
    json!({"$app": fields})
}

fn app_tools(value: &Value) -> Value {
    let Some(object) = raw_object(value) else {
        return invalid();
    };
    let Some(servers) = object.get("servers") else {
        return server(&object);
    };
    let pairs = servers.as_array().and_then(|servers| {
        servers
            .iter()
            .map(|entry| match entry.as_array()?.as_slice() {
                [name, config] => Some(json!([plain(name), server(config.as_object()?)])),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
    });
    let native = object.get("native_tools").map_or_else(|| json!({"$tuple": []}), tuple);
    let servers = pairs.map_or_else(invalid, |pairs| json!({"$pairs": pairs}));
    json!({"$servers": {"servers": servers, "native_tools": native}})
}
