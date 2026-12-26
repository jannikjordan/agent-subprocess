//! Reads a JSON object and keeps only the members a request knows.

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// Reads a JSON object and keeps only the named members.
///
/// Other members are skipped without being built, so an unknown field
/// with deep nesting or an out-of-range number cannot fail the frame.
pub(super) struct Members<'a> {
    pub(super) fields: &'static [Field],
    pub(super) repeated: Option<&'a mut bool>,
    pub(super) presence_only: bool,
}

pub(super) struct Field {
    pub(super) name: &'static str,
    pub(super) projection: Projection,
}

pub(super) enum Projection {
    Value,
    Object(&'static [Field]),
    StrictObject(&'static [Field]),
    Payload { unique: bool, format: PayloadFormat },
    Presence,
}

pub(super) enum PayloadFormat {
    Decoded,
    Raw,
}

pub(super) const fn plain(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Value,
    }
}

pub(super) const fn payload(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: false,
            format: PayloadFormat::Decoded,
        },
    }
}

/// A unique exact opt-in object whose bytes reach its own validator.
pub(super) const fn raw_payload(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: true,
            format: PayloadFormat::Raw,
        },
    }
}

pub(super) const fn consent(name: &'static str) -> Field {
    Field {
        name,
        projection: Projection::Payload {
            unique: true,
            format: PayloadFormat::Decoded,
        },
    }
}

impl<'de> DeserializeSeed<'de> for Members<'_> {
    type Value = Map<String, Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Members<'_> {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut members = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            let Some(field) = self.fields.iter().find(|field| field.name == key) else {
                access.next_value::<IgnoredAny>()?;
                continue;
            };
            if let Some(repeated) = self.repeated.as_deref_mut()
                && members.contains_key(&key)
            {
                *repeated = true;
                access.next_value::<IgnoredAny>()?;
                continue;
            }
            if self.presence_only {
                access.next_value::<IgnoredAny>()?;
                members.insert(key, Value::Null);
                continue;
            }
            if matches!(field.projection, Projection::StrictObject(_)) && members.contains_key(&key)
            {
                return Err(serde::de::Error::custom("repeated event window"));
            }
            let value = match field.projection {
                Projection::StrictObject(inner) => {
                    let mut repeated = false;
                    let object = access.next_value_seed(Members {
                        fields: inner,
                        repeated: Some(&mut repeated),
                        presence_only: false,
                    })?;
                    if repeated {
                        return Err(serde::de::Error::custom("repeated window member"));
                    }
                    Value::Object(object)
                }
                Projection::Value => access.next_value()?,
                Projection::Object(inner) => Value::Object(access.next_value_seed(Members {
                    fields: inner,
                    repeated: None,
                    presence_only: false,
                })?),
                Projection::Payload { unique, ref format } => {
                    // Keep the command attributable when a value cannot be decoded. Null
                    // also prevents ambiguous permission or consent fields from being applied.
                    let raw: &RawValue = access.next_value()?;
                    if unique && members.contains_key(&key) {
                        Value::Null
                    } else {
                        match format {
                            PayloadFormat::Decoded => {
                                serde_json::from_str(raw.get()).unwrap_or(Value::Null)
                            }
                            PayloadFormat::Raw => crate::base::exact_json::raw_text(raw),
                        }
                    }
                }
                Projection::Presence => {
                    access.next_value::<IgnoredAny>()?;
                    Value::Null
                }
            };
            members.insert(key, value);
        }
        Ok(members)
    }
}

impl Members<'_> {
    pub(super) fn read(self, text: &str) -> Option<Map<String, Value>> {
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let members = self.deserialize(&mut deserializer).ok()?;
        deserializer.end().ok()?;
        Some(members)
    }
}

pub(super) fn members(text: &str, fields: &'static [Field]) -> Option<Map<String, Value>> {
    Members {
        fields,
        repeated: None,
        presence_only: false,
    }
    .read(text)
}
