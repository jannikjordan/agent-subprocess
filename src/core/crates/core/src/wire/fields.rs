//! Readers of single request members.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

pub(crate) fn is_wire_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// The members of one request frame, read the way a request spells them.
#[derive(Clone, Copy)]
pub(super) struct Fields<'a>(pub(super) &'a Map<String, Value>);

impl<'a> Fields<'a> {
    pub(super) fn get(self, key: &str) -> Option<&'a Value> {
        self.0.get(key)
    }

    pub(super) fn has(self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// The member when it is a string.
    pub(super) fn str(self, key: &str) -> Option<&'a str> {
        self.get(key).and_then(Value::as_str)
    }

    /// An owned copy of [`Self::str`].
    pub(super) fn string(self, key: &str) -> Option<String> {
        self.str(key).map(str::to_owned)
    }

    /// Null and absence both mean no string; any other type is refused.
    pub(super) fn string_or_null(self, key: &str) -> Result<Option<String>, ()> {
        match self.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(()),
        }
    }

    pub(super) fn is_true(self, key: &str) -> bool {
        self.get(key) == Some(&Value::Bool(true))
    }

    /// A flag a request may only set: absent is false, `false` is refused.
    pub(super) fn bool_flag(self, key: &str) -> Result<bool, ()> {
        match self.get(key) {
            None => Ok(false),
            Some(Value::Bool(true)) => Ok(true),
            _ => Err(()),
        }
    }

    /// A switch: absent is off, and anything but a boolean is refused.
    pub(super) fn switch(self, key: &str) -> Result<bool, ()> {
        self.get(key).map_or(Ok(false), |value| value.as_bool().ok_or(()))
    }

    /// A finite number of seconds above zero.
    pub(super) fn seconds(self, key: &str) -> Result<f64, ()> {
        match self.get(key).and_then(Value::as_f64) {
            Some(seconds) if seconds > 0.0 && seconds.is_finite() => Ok(seconds),
            _ => Err(()),
        }
    }

    /// Whether `session` is `persistent`; absent means `ephemeral`.
    pub(super) fn persistent(self) -> Result<bool, ()> {
        match self.get("session").map(Value::as_str) {
            None | Some(Some("ephemeral")) => Ok(false),
            Some(Some("persistent")) => Ok(true),
            Some(_) => Err(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ModelSelection {
    pub fn parse(frame: &Map<String, Value>) -> Result<Self, ()> {
        let fields = Fields(frame);
        Ok(Self {
            model: fields.string_or_null("model")?,
            effort: fields.string_or_null("effort")?,
        })
    }
}

/// A member that, when present, must be a string: unlike `model`, null is
/// not absence.
pub(crate) fn string_if_present(
    frame: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ()> {
    match frame.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

pub(crate) fn deadline(frame: &Map<String, Value>) -> Result<f64, ()> {
    Fields(frame).seconds("deadline_seconds")
}

pub(crate) fn executable(value: Option<&Value>) -> Result<Option<Vec<String>>, ()> {
    let Some(value) = value else { return Ok(None) };
    let items = value.as_array().ok_or(())?;
    let argv = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or(()))
        .collect::<Result<Vec<_>, ()>>()?;
    if argv.first().is_none_or(String::is_empty) {
        return Err(());
    }
    Ok(Some(argv))
}
/// `deadline_seconds` of a typed request, read as `deadline` reads it.
pub(crate) fn deadline_field<'de, D: Deserializer<'de>>(input: D) -> Result<f64, D::Error> {
    let frame = Map::from_iter([("deadline_seconds".to_owned(), Value::deserialize(input)?)]);
    deadline(&frame).map_err(|()| D::Error::custom("deadline_seconds"))
}

/// `executable` of a typed request, read as `executable` reads it.
pub(crate) fn executable_field<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Vec<String>>, D::Error> {
    let value = Value::deserialize(input)?;
    executable(Some(&value)).map_err(|()| D::Error::custom("executable"))
}

