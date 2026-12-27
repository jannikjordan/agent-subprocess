//! One setting as an SDK wrote it: plain JSON, or a marker for what JSON
//! cannot express (`src/protocol/schema/check.schema.json`).

use serde_json::{Map, Number, Value};
use std::borrow::Cow;

/// The size from which an SDK sends a text's length instead of the text.
const LONG_BYTES: u64 = 64 * 1024 + 1;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Setting {
    Null,
    Bool(bool),
    Integer(i64),
    /// Any other number, integers beyond 64 bits included.
    Float(f64),
    /// `exact` is false for a string subclass.
    Text { text: String, exact: bool },
    /// Text over 64 KiB, of which only its size and whether it holds a NUL came.
    Long { nul: bool },
    Path(String),
    List(Vec<Setting>),
    Tuple(Vec<Setting>),
    Pairs(Vec<(Setting, Setting)>),
    /// A payload that goes only into the run frame.
    Present { images: bool },
    /// What JSON cannot carry. `unencodable` marks text that is not UTF-8,
    /// of which only whether it holds a NUL came.
    Invalid { images: bool, unencodable: bool, nul: bool },
    App(Box<AppTools>),
    Servers(Box<AppServers>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AppTools {
    pub(crate) command: Setting,
    pub(crate) args: Setting,
    pub(crate) allowed_tools: Setting,
    pub(crate) native_tools: Setting,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AppServers {
    pub(crate) servers: Setting,
    pub(crate) native_tools: Setting,
}

impl Setting {
    /// None for an unknown marker or a marker with a foreign member.
    pub(crate) fn read(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Bool(*value),
            Value::Number(number) => Self::number(number)?,
            Value::String(text) => Self::text_of(text),
            Value::Array(items) => Self::List(read_all(items)?),
            Value::Object(marker) => Self::marker(marker)?,
        })
    }

    pub(crate) fn text_of(text: &str) -> Self {
        Self::Text {
            text: text.to_owned(),
            exact: true,
        }
    }

    fn number(number: &Number) -> Option<Self> {
        number
            .as_i64()
            .map(Self::Integer)
            .or_else(|| number.as_f64().map(Self::Float))
    }

    fn marker(marker: &Map<String, Value>) -> Option<Self> {
        let flag = |name| match marker.get(name) {
            None => Some(false),
            Some(Value::Bool(true)) => Some(true),
            Some(_) => None,
        };
        let (images, nul) = (flag("images")?, flag("nul")?);
        let mut content = marker
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "images" | "nul"));
        let (name, value) = content.next()?;
        if content.next().is_some()
            || images && !matches!(name.as_str(), "$present" | "$invalid")
            || nul && !(name == "$long" || name == "$invalid" && value == "text")
        {
            return None;
        }
        Some(match name.as_str() {
            "$text" => Self::Text {
                text: value.as_str()?.to_owned(),
                exact: false,
            },
            "$long" => {
                value.as_u64().filter(|&bytes| bytes >= LONG_BYTES)?;
                Self::Long { nul }
            }
            "$path" => Self::Path(value.as_str()?.to_owned()),
            "$tuple" => Self::Tuple(read_all(value.as_array()?)?),
            "$pairs" => Self::Pairs(
                value
                    .as_array()?
                    .iter()
                    .map(|pair| match pair.as_array()?.as_slice() {
                        [key, value] => Some((Self::read(key)?, Self::read(value)?)),
                        _ => None,
                    })
                    .collect::<Option<_>>()?,
            ),
            "$present" if value == &Value::Bool(true) => Self::Present { images },
            "$invalid" if value == &Value::Bool(true) || value == "text" => Self::Invalid {
                images,
                unencodable: value == "text",
                nul,
            },
            "$app" => {
                let mut fields = members(value, &["command", "args", "allowed_tools", "native_tools"])?;
                Self::App(Box::new(AppTools {
                    command: fields.remove(0),
                    args: fields.remove(0),
                    allowed_tools: fields.remove(0),
                    native_tools: fields.remove(0),
                }))
            }
            "$servers" => {
                let mut fields = members(value, &["servers", "native_tools"])?;
                Self::Servers(Box::new(AppServers {
                    servers: fields.remove(0),
                    native_tools: fields.remove(0),
                }))
            }
            _ => return None,
        })
    }

    pub(crate) fn is_null(&self) -> bool {
        *self == Self::Null
    }

    /// Whether it is a string of any class, one UTF-8 cannot carry included.
    pub(crate) fn is_text(&self) -> bool {
        matches!(
            self,
            Self::Text { .. } | Self::Long { .. } | Self::Invalid { unencodable: true, .. }
        )
    }

    /// The content of a string of any class, where it was sent.
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text),
            _ => None,
        }
    }

    /// The content of a `str` itself, not of a subclass.
    pub(crate) fn exact(&self) -> Option<&str> {
        match self {
            Self::Text { text, exact: true } => Some(text),
            _ => None,
        }
    }

    pub(crate) fn eq_text(&self, expected: &str) -> bool {
        self.text() == Some(expected)
    }

    /// What `os.fspath` gives for a string or path. A long or unencodable one
    /// stands in as a placeholder, which keeps its NUL.
    pub(crate) fn path(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Text { text, .. } | Self::Path(text) => Some(text.into()),
            Self::Long { nul: true } | Self::Invalid { nul: true, .. } => Some("\0".into()),
            Self::Long { .. } | Self::Invalid { unencodable: true, .. } => Some("\u{fffd}".into()),
            _ => None,
        }
    }

    /// A finite number of seconds above zero.
    pub(crate) fn seconds(&self) -> Option<f64> {
        match *self {
            Self::Integer(value) => Some(value as f64),
            Self::Float(value) => Some(value),
            _ => None,
        }
        .filter(|value| *value > 0.0 && value.is_finite())
    }

    /// Python's truth of the value.
    pub(crate) fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Integer(value) => *value != 0,
            Self::Float(value) => *value != 0.0,
            Self::Text { text, .. } => !text.is_empty(),
            Self::List(items) | Self::Tuple(items) => !items.is_empty(),
            Self::Pairs(pairs) => !pairs.is_empty(),
            _ => true,
        }
    }
}

fn read_all(items: &[Value]) -> Option<Vec<Setting>> {
    items.iter().map(Setting::read).collect()
}

/// The named members of a config marker, in order; an absent one is null.
fn members(value: &Value, names: &[&str]) -> Option<Vec<Setting>> {
    let object = value.as_object()?;
    if object.keys().any(|name| !names.contains(&name.as_str())) {
        return None;
    }
    names
        .iter()
        .map(|name| object.get(*name).map_or(Some(Setting::Null), Setting::read))
        .collect()
}
