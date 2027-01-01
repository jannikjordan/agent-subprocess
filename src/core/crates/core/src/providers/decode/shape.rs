//! The part of a native JSON message that is kept: its declared shape and
//! the parser that builds only that part.

use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// The part of a provider's JSON message the core reads. The parser builds
/// only this part and skips every other member without nesting limits, so
/// large or deeply nested metadata the core ignores cannot fail a run or a
/// probe.
pub enum Shape {
    /// Keep each member and reject duplicate keys at every depth.
    Unique,
    /// A scalar. A nested value here becomes an empty one of the same kind.
    Leaf,
    /// A token count, read from its exact JSON text: a whole number from 0
    /// to 2^64-1, with `-0` as 0. Anything else becomes null, so only this
    /// count is lost.
    Count,
    /// Keep a payload as raw JSON text and reject repeated occurrences.
    Raw,
    Identity,
    /// A string identity whose malformed value can only affect accounting.
    AccountingId,
    /// A member that never fails a message. A repeated or unreadable one is
    /// kept as `true`, so it is never taken for the value it looks for.
    Tolerant(&'static Shape),
    Array(&'static Shape),
    Object(&'static [(&'static str, Shape)]),
    Extended(&'static Shape, &'static [(&'static str, Shape)]),
}

pub(super) const USAGE_SHAPE: Shape = Shape::Object(&[
    ("input_tokens", Shape::Count),
    ("output_tokens", Shape::Count),
    ("cached_input_tokens", Shape::Count),
    ("cache_write_input_tokens", Shape::Count),
    ("cache_read_input_tokens", Shape::Count),
    ("cache_creation_input_tokens", Shape::Count),
    ("reasoning_output_tokens", Shape::Count),
]);

const CODEX_ITEM: Shape = Shape::Object(&[("type", Shape::Leaf), ("text", Shape::Leaf)]);
pub(super) const ACCOUNTED_CODEX_ITEM: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("text", Shape::Leaf),
    ("id", Shape::AccountingId),
    ("thread_id", Shape::AccountingId),
    ("turn_id", Shape::AccountingId),
]);
pub(super) const CODEX_EVENT: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("thread_id", Shape::Leaf),
    ("message", Shape::Leaf),
    ("usage", USAGE_SHAPE),
    ("error", Shape::Object(&[("message", Shape::Leaf)])),
    ("item", CODEX_ITEM),
]);

pub(super) const IDENTIFIED_CODEX_EVENT: Shape = Shape::Extended(
    &CODEX_EVENT,
    &[
        ("turn_id", Shape::Leaf),
        (
            "item",
            Shape::Extended(
                &CODEX_ITEM,
                &[
                    ("id", Shape::Leaf),
                    ("phase", Shape::Leaf),
                    ("thread_id", Shape::Leaf),
                    ("turn_id", Shape::Leaf),
                ],
            ),
        ),
    ],
);

const CLAUDE_BLOCK: Shape = Shape::Object(&[("type", Shape::Leaf), ("name", Shape::Leaf)]);
const CLAUDE_PARTIAL: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("content_block", CLAUDE_BLOCK),
    (
        "delta",
        Shape::Object(&[("type", Shape::Leaf), ("text", Shape::Leaf)]),
    ),
]);

pub(super) const CLAUDE_EVENT: Shape = Shape::Object(&[
    // The category of an assistant record that reports a failed request.
    ("error", Shape::Tolerant(&Shape::Leaf)),
    // Read for the account only, so that no record fails over it.
    ("api_error_status", Shape::Tolerant(&Shape::Leaf)),
    ("type", Shape::Leaf),
    ("subtype", Shape::Leaf),
    ("session_id", Shape::Leaf),
    ("model", Shape::Leaf),
    ("tools", Shape::Array(&Shape::Leaf)),
    ("mcp_servers", Shape::Array(&Shape::Leaf)),
    ("parent_tool_use_id", Shape::Leaf),
    ("result", Shape::Leaf),
    ("is_error", Shape::Leaf),
    ("errors", Shape::Array(&Shape::Leaf)),
    ("usage", USAGE_SHAPE),
    ("event", CLAUDE_PARTIAL),
    ("local_command_outcome", Shape::Tolerant(&Shape::Object(&[("kind", Shape::Leaf)]))),
    (
        "message",
        Shape::Object(&[
            ("model", Shape::Tolerant(&Shape::Leaf)),
            ("content", Shape::Array(&CLAUDE_BLOCK)),
        ]),
    ),
]);

const ATTRIBUTED_CLAUDE_EVENT: Shape = Shape::Extended(
    &CLAUDE_EVENT,
    &[("agent_id", Shape::Leaf), ("isReplay", Shape::Leaf)],
);

pub(super) const SCHEMA_CLAUDE_EVENT: Shape = Shape::Extended(
    &ATTRIBUTED_CLAUDE_EVENT,
    &[
        ("structured_output", Shape::Raw),
        ("api_error_status", Shape::Leaf),
    ],
);

const CLAUDE_TEXT_BLOCK: Shape = Shape::Extended(&CLAUDE_BLOCK, &[("text", Shape::Leaf)]);

pub(super) const REPORT_CLAUDE_EVENT: Shape = Shape::Extended(
    &ATTRIBUTED_CLAUDE_EVENT,
    &[
        ("error", Shape::Leaf),
        ("uuid", Shape::Identity),
        (
            "event",
            Shape::Extended(
                &CLAUDE_PARTIAL,
                &[
                    ("index", Shape::Leaf),
                    ("message", Shape::Object(&[("id", Shape::Identity)])),
                    ("content_block", CLAUDE_TEXT_BLOCK),
                ],
            ),
        ),
        (
            "message",
            Shape::Object(&[
                ("id", Shape::Identity),
                ("model", Shape::Tolerant(&Shape::Leaf)),
                ("content", Shape::Array(&CLAUDE_TEXT_BLOCK)),
            ]),
        ),
    ],
);

pub(super) const CAPPED_CLAUDE_EVENT: Shape =
    Shape::Extended(&REPORT_CLAUDE_EVENT, &[("terminal_reason", Shape::Leaf)]);

pub(super) const NATIVE_CLAUDE_EVENT: Shape = Shape::Extended(
    &CLAUDE_EVENT,
    &[
        ("permissionMode", Shape::Leaf),
        ("tool_name", Shape::Leaf),
        ("task_type", Shape::Leaf),
        (
            "event",
            Shape::Extended(
                &CLAUDE_PARTIAL,
                &[(
                    "message",
                    Shape::Object(&[("content", Shape::Array(&CLAUDE_BLOCK))]),
                )],
            ),
        ),
    ],
);

/// A run in "local calls only" is read for both: what its route answers with and
/// what the checks of a native tool run look at.
pub(super) const CLOSED_CLAUDE_EVENT: Shape = Shape::Extended(
    &REPORT_CLAUDE_EVENT,
    &[
        ("permissionMode", Shape::Leaf),
        ("tool_name", Shape::Leaf),
        ("task_type", Shape::Leaf),
        ("structured_output", Shape::Raw),
        ("api_error_status", Shape::Leaf),
        (
            "event",
            Shape::Extended(
                &CLAUDE_PARTIAL,
                &[
                    ("index", Shape::Leaf),
                    (
                        "message",
                        Shape::Object(&[
                            ("id", Shape::Identity),
                            ("content", Shape::Array(&CLAUDE_BLOCK)),
                        ]),
                    ),
                    ("content_block", CLAUDE_TEXT_BLOCK),
                ],
            ),
        ),
    ],
);

impl Shape {
    pub(super) fn member(&self, name: &str) -> Option<&'static Shape> {
        match self {
            Self::Unique => Some(&Self::Unique),
            Self::Object(members) => named(members, name),
            Self::Extended(base, members) => named(members, name).or_else(|| base.member(name)),
            _ => None,
        }
    }
}

fn named(members: &'static [(&'static str, Shape)], name: &str) -> Option<&'static Shape> {
    members
        .iter()
        .find(|(member, _)| *member == name)
        .map(|(_, shape)| shape)
}

#[derive(Clone, Copy)]
pub(super) struct Projection {
    pub(super) shape: &'static Shape,
    pub(super) accounting: &'static [(&'static str, Shape)],
    pub(super) strict: bool,
}

impl<'de> DeserializeSeed<'de> for Projection {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        match self.shape {
            Shape::Count => Box::<RawValue>::deserialize(deserializer).map(|raw| count(raw.get())),
            Shape::Raw => <&RawValue>::deserialize(deserializer).map(crate::base::exact_json::raw_text),
            Shape::AccountingId => <&RawValue>::deserialize(deserializer).map(|raw| {
                serde_json::from_str::<String>(raw.get()).map_or(Value::Null, Value::String)
            }),
            Shape::Tolerant(shape) => <&RawValue>::deserialize(deserializer).map(|raw| {
                let projection = Projection { shape, accounting: &[], strict: true };
                parse_projection(raw.get(), projection).unwrap_or(Value::Bool(true))
            }),
            _ => deserializer.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for Projection {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut kept = Vec::new();
        let shape = match self.shape {
            Shape::Array(item) => Some(*item),
            Shape::Unique => Some(self.shape),
            _ => None,
        };
        if let Some(shape) = shape {
            while let Some(value) = items.next_element_seed(Self { shape, ..self })? {
                kept.push(value);
            }
        } else {
            while items.next_element::<IgnoredAny>()?.is_some() {}
        }
        Ok(Value::Array(kept))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Value, A::Error> {
        let mut kept = Map::new();
        while let Some(name) = members.next_key::<String>()? {
            let observed = named(self.accounting, &name);
            match observed.or_else(|| self.shape.member(&name)) {
                Some(shape) => {
                    if kept.contains_key(&name) {
                        let member = self.shape.member(&name);
                        if observed.is_some() && member.is_none()
                            || matches!(member, Some(Shape::Tolerant(_)))
                        {
                            members.next_value::<IgnoredAny>()?;
                            let ambiguous = if name == "num_turns" { Value::Null } else { Value::Bool(true) };
                            kept.insert(name, ambiguous);
                            continue;
                        }
                        if self.strict
                            || (!matches!(shape, Shape::Identity | Shape::AccountingId)
                                && (matches!(self.shape, Shape::Unique | Shape::Extended(..))
                                    || matches!(shape, Shape::Raw)))
                        {
                            return Err(serde::de::Error::custom("duplicate JSON field"));
                        }
                        if matches!(shape, Shape::Identity | Shape::AccountingId) {
                            members.next_value::<IgnoredAny>()?;
                            kept.insert(name, Value::Null);
                            continue;
                        }
                    }
                    kept.insert(name, members.next_value_seed(Self { shape, accounting: &[], ..self })?);
                }
                None => {
                    members.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Value::Object(kept))
    }
}

/// The count a JSON number's text gives, as [`Shape::Count`] reads it.
fn count(text: &str) -> Value {
    let zero = text
        .strip_prefix('-')
        .is_some_and(|digits| digits.bytes().all(|digit| digit == b'0'));
    let digits = if zero { "0" } else { text };
    digits.parse::<u64>().map_or(Value::Null, Value::from)
}

/// Parse one JSON object, keeping only the members `shape` names. `None`
/// when the text is not one JSON object.
pub fn parse_object(text: &str, shape: &'static Shape) -> Option<Map<String, Value>> {
    match parse_value(text, shape)? {
        Value::Object(members) => Some(members),
        _ => None,
    }
}

pub(in crate::providers) fn parse_value(text: &str, shape: &'static Shape) -> Option<Value> {
    parse_projection(
        text,
        Projection {
            shape,
            accounting: &[],
            strict: false,
        },
    )
}

pub(super) fn parse_projection(text: &str, projection: Projection) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = projection.deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}
