//! The settings of one run, from a `check` frame or from a `run` frame.

use super::setting::Setting;
use crate::system::platform::{self, Platform};
use serde_json::{Map, Value, json};

/// Every setting of a run. An absent one has its default.
const DEFAULTS: &[(&str, Default)] = &[
    ("provider", Default::Null),
    ("cwd", Default::Null),
    ("prompt", Default::Present),
    ("model", Default::Null),
    ("effort", Default::Null),
    ("permissions", Default::Text("prompt_only")),
    ("deadline_seconds", Default::Deadline),
    ("session", Default::Text("ephemeral")),
    ("resume_session_id", Default::Null),
    ("output_schema", Default::Null),
    ("reports", Default::Null),
    ("answer_deltas", Default::False),
    ("approval_policy", Default::Null),
    ("approval_timeout_seconds", Default::Null),
    ("workspace_trusted", Default::False),
    ("native_tools", Default::Empty),
    ("artifact_dir", Default::Null),
    ("tags", Default::Null),
    ("max_turns", Default::Null),
    ("app_tools", Default::Null),
    ("system_prompt", Default::Null),
    ("max_used_percent", Default::Null),
    ("on_unavailable", Default::Text("refuse")),
    ("model_literal", Default::False),
];

enum Default {
    Null,
    False,
    Text(&'static str),
    Empty,
    Present,
    Deadline,
}

impl Default {
    fn setting(&self) -> Setting {
        match self {
            Self::Null => Setting::Null,
            Self::False => Setting::Bool(false),
            Self::Text(text) => Setting::text_of(text),
            Self::Empty => Setting::Tuple(Vec::new()),
            Self::Present => Setting::Present { images: false },
            Self::Deadline => Setting::Integer(120),
        }
    }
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
        let known = |name: &String| DEFAULTS.iter().any(|(known, _)| known == name);
        if !members.keys().all(known) {
            return None;
        }
        let settings = DEFAULTS
            .iter()
            .map(|(name, default)| {
                let setting = match members.get(*name) {
                    Some(value) => Setting::read(value)?,
                    None => default.setting(),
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

    /// The settings a `run` frame carries. A value no SDK writes there reads
    /// as invalid: a frame cannot spell a marker.
    pub(crate) fn of_run(frame: &Map<String, Value>, executable: Option<Vec<String>>) -> Self {
        let mut members = Map::new();
        for (name, _) in DEFAULTS {
            let Some(value) = frame.get(*name) else {
                continue;
            };
            let setting = match *name {
                "prompt" => continue,
                "output_schema" | "reports" => json!({"$present": true}),
                "app_tools" => app_tools(value),
                "max_used_percent" => thresholds(value),
                "native_tools" => tuple(value),
                _ => plain(value),
            };
            members.insert((*name).to_owned(), setting);
        }
        let prompt = if frame.contains_key("images") {
            json!({"$present": true, "images": true})
        } else if frame.get("prompt").is_some_and(Value::is_string) {
            json!({"$present": true})
        } else {
            json!({"$invalid": true})
        };
        members.insert("prompt".to_owned(), prompt);
        let mut selection = Self::read(&members).expect("a run frame spells only known markers");
        selection.executable = executable;
        selection
    }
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
