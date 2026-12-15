//! Strict JSON for opt-in payloads whose numbers must survive a round trip.

use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use std::cmp::Ordering;
use std::collections::{HashMap, hash_map::Entry};
use std::fmt;
use std::io::{self, Write};

const MAX_CONTAINERS: usize = 32;
const MAX_VALUES: usize = 65_536;
const MAX_NUMBER_BYTES: usize = 64;
const MAX_DIGITS: usize = 34;
pub(crate) const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Keep raw JSON in a selective projection without decoding it as a Value.
pub(crate) fn raw_text(raw: &RawValue) -> serde_json::Value {
    serde_json::Value::String(raw.get().to_owned())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadError {
    Syntax,
    DuplicateMember,
    Number,
    Limit,
}

/// A normalized signed coefficient times ten to an exponent.
/// The derived order groups equal values for enum search.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Decimal {
    coefficient: u128,
    exponent: i16,
    negative: bool,
}

impl Decimal {
    /// Parse a standalone number with JSON syntax and the shared numeric bounds.
    pub(crate) fn read(token: &str) -> Option<Self> {
        if token.len() > MAX_NUMBER_BYTES {
            return None;
        }
        let negative = token.starts_with('-');
        let unsigned = token.strip_prefix('-').unwrap_or(token);
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => {
                if !digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)) {
                    return None;
                }
                (mantissa, exponent.parse::<i16>().ok()?)
            }
            None => (unsigned, 0),
        };
        if !(-999..=999).contains(&exponent) {
            return None;
        }
        let (whole, fraction) = match mantissa.split_once('.') {
            Some((whole, fraction)) if digits(fraction) => (whole, fraction),
            Some(_) => return None,
            None => (mantissa, ""),
        };
        if !digits(whole) || (whole.len() > 1 && whole.starts_with('0')) {
            return None;
        }
        let mut joined = String::with_capacity(whole.len() + fraction.len());
        joined.push_str(whole);
        joined.push_str(fraction);
        let significant = joined.trim_start_matches('0');
        if significant.is_empty() {
            return Some(Self {
                coefficient: 0,
                exponent: 0,
                negative: false,
            });
        }
        let trimmed = significant.trim_end_matches('0');
        let exponent =
            exponent + (significant.len() - trimmed.len()) as i16 - fraction.len() as i16;
        let adjusted = exponent + trimmed.len() as i16 - 1;
        if trimmed.len() > MAX_DIGITS || !(-308..=18).contains(&adjusted) {
            return None;
        }
        let coefficient = trimmed.parse::<u128>().ok()?;
        if adjusted == 18 {
            // Compare against a scaled integer endpoint, so a fractional
            // excess over that endpoint cannot disappear by rounding.
            let endpoint = i64::MAX as u128 + u128::from(negative);
            let above = if exponent < 0 {
                coefficient > endpoint * 10u128.pow((-exponent) as u32)
            } else {
                coefficient * 10u128.pow(exponent as u32) > endpoint
            };
            if above {
                return None;
            }
        }
        Some(Self {
            coefficient,
            exponent,
            negative,
        })
    }

    /// Return the exact signed integer when the value has no fractional part.
    pub(crate) fn as_i64(self) -> Option<i64> {
        if self.exponent < 0 {
            return None;
        }
        let magnitude = (self.coefficient * 10u128.pow(self.exponent as u32)) as i128;
        i64::try_from(if self.negative { -magnitude } else { magnitude }).ok()
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Keep the token for rendering and use its decimal value for comparisons.
#[derive(Clone)]
pub(crate) struct Number {
    decimal: Decimal,
    token: Box<RawValue>,
}

impl Number {
    pub(crate) fn as_i64(&self) -> Option<i64> {
        self.decimal.as_i64()
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        self.decimal == other.decimal
    }
}

impl Eq for Number {}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Self) -> Ordering {
        self.decimal.cmp(&other.decimal)
    }
}

impl Serialize for Number {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.decimal.coefficient == 0 {
            serializer.serialize_i64(0)
        } else {
            self.token.serialize(serializer)
        }
    }
}

/// The scalar types shared by schema enums and report fields.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(untagged)]
pub(crate) enum Scalar {
    Null,
    Boolean(bool),
    Number(Number),
    String(String),
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ExactValue {
    Scalar(Scalar),
    Object(Object),
    Array(Vec<ExactValue>),
}

impl ExactValue {
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(Scalar::String(text)) => Some(text),
            _ => None,
        }
    }
}

/// Index fields for validation and preserve their input order for serialization.
pub(crate) struct Object {
    pub(crate) fields: HashMap<String, ExactValue>,
    order: Vec<String>,
}

impl Serialize for Object {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for key in &self.order {
            map.serialize_entry(key, &self.fields[key])?;
        }
        map.end()
    }
}

/// A checked tree plus its compact JSON, with original number spelling except
/// that all representations of zero emit as 0.
pub(crate) struct Payload {
    pub(crate) value: ExactValue,
    json: String,
}

impl Payload {
    /// Read a provider result with the structured-output byte budget.
    pub(crate) fn read_output(input: &[u8]) -> Result<Self, ReadError> {
        Self::read(input, MAX_OUTPUT_BYTES)
    }

    /// Read a complete payload and enforce its byte, depth and value limits.
    pub(crate) fn read(input: &[u8], byte_limit: usize) -> Result<Self, ReadError> {
        let input = std::str::from_utf8(input).map_err(|_| ReadError::Syntax)?;
        let mut deserializer = serde_json::Deserializer::from_str(input);
        let mut reader = Reader {
            values_left: MAX_VALUES,
            string_bytes_left: byte_limit,
            error: None,
        };
        let value = reader
            .at(0)
            .deserialize(&mut deserializer)
            .map_err(|_| reader.error.unwrap_or(ReadError::Syntax))?;
        deserializer.end().map_err(|_| ReadError::Syntax)?;
        let mut compact = Compact {
            bytes: Vec::new(),
            limit: byte_limit,
        };
        serde_json::to_writer(&mut compact, &value).map_err(|_| ReadError::Limit)?;
        let json = String::from_utf8(compact.bytes).map_err(|_| ReadError::Syntax)?;
        Ok(Self { value, json })
    }

    pub(crate) fn compact(&self) -> &str {
        &self.json
    }

    pub(crate) fn into_compact(self) -> String {
        self.json
    }
}

impl Serialize for Payload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

/// Enforce the exact compact byte cap, including delimiters and escapes.
struct Compact {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Compact {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("JSON payload exceeds compact byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Reader {
    values_left: usize,
    string_bytes_left: usize,
    error: Option<ReadError>,
}

impl Reader {
    fn at(&mut self, depth: usize) -> Item<'_> {
        Item {
            reader: self,
            depth,
        }
    }

    fn fail<E: serde::de::Error>(&mut self, reason: ReadError) -> E {
        self.error = Some(reason);
        E::custom("invalid strict JSON payload")
    }

    fn charge_string<E: serde::de::Error>(&mut self, text: &str) -> Result<(), E> {
        // Decoded bytes are a lower bound before the exact escaped size check.
        self.string_bytes_left = self
            .string_bytes_left
            .checked_sub(text.len())
            .ok_or_else(|| self.fail(ReadError::Limit))?;
        Ok(())
    }
}

struct Item<'a> {
    reader: &'a mut Reader,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Item<'_> {
    type Value = ExactValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<ExactValue, D::Error> {
        self.reader.values_left = self
            .reader
            .values_left
            .checked_sub(1)
            .ok_or_else(|| self.reader.fail(ReadError::Limit))?;
        // RawValue lets serde check the grammar without interpreting a number as a float.
        let raw = <&RawValue>::deserialize(deserializer)?;
        let token = raw.get();
        let kind = token.as_bytes()[0];
        let scalar = match kind {
            b'{' | b'[' => {
                if self.depth == MAX_CONTAINERS {
                    return Err(self.reader.fail(ReadError::Limit));
                }
                let mut nested = serde_json::Deserializer::from_str(token);
                return if kind == b'{' {
                    nested.deserialize_map(self).map_err(D::Error::custom)
                } else {
                    nested.deserialize_seq(self).map_err(D::Error::custom)
                };
            }
            b'"' => {
                // Each decoded UTF-8 byte can account for up to six input bytes.
                let max_token = self
                    .reader
                    .string_bytes_left
                    .saturating_mul(6)
                    .saturating_add(2);
                if token.len() > max_token {
                    return Err(self.reader.fail(ReadError::Limit));
                }
                let text: String = serde_json::from_str(token).map_err(D::Error::custom)?;
                self.reader.charge_string(&text)?;
                Scalar::String(text)
            }
            b'n' => Scalar::Null,
            b't' | b'f' => Scalar::Boolean(kind == b't'),
            _ => {
                let decimal =
                    Decimal::read(token).ok_or_else(|| self.reader.fail(ReadError::Number))?;
                Scalar::Number(Number {
                    decimal,
                    token: raw.to_owned(),
                })
            }
        };
        Ok(ExactValue::Scalar(scalar))
    }
}

impl<'de> Visitor<'de> for Item<'_> {
    type Value = ExactValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array or object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<ExactValue, A::Error> {
        let mut object = Object {
            fields: HashMap::new(),
            order: Vec::new(),
        };
        while let Some(key) = members.next_key::<String>()? {
            self.reader.charge_string(&key)?;
            match object.fields.entry(key) {
                Entry::Occupied(_) => return Err(self.reader.fail(ReadError::DuplicateMember)),
                Entry::Vacant(entry) => {
                    let value = members.next_value_seed(self.reader.at(self.depth + 1))?;
                    object.order.push(entry.key().clone());
                    entry.insert(value);
                }
            }
        }
        Ok(ExactValue::Object(object))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<ExactValue, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = items.next_element_seed(self.reader.at(self.depth + 1))? {
            values.push(value);
        }
        Ok(ExactValue::Array(values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_json_rejects_duplicate_members_and_non_scalar_strings() {
        for text in [
            r#"{"x":0,"x":1}"#,
            r#"{"nested":[{"𝄞":0,"\uD834\uDD1E":1}]}"#,
            r#"{"x":0,"\u0078":1}"#,
        ] {
            assert_eq!(
                Payload::read(text.as_bytes(), MAX_OUTPUT_BYTES).err(),
                Some(ReadError::DuplicateMember),
                "{text}"
            );
        }
        for input in [
            br#"{"x":"\ud800"}"#.as_slice(),
            br#"{"\uDEAD":1}"#,
            b"[\"\xff\"]",
            b"[\"\xed\xa0\x80\"]",
            b"[\"\x01\"]",
            b"[1,]",
            br#"{"x":null,}"#,
            b"null false",
            b"[null\x0b]",
            b"NaN",
            b"Infinity",
        ] {
            assert_eq!(
                Payload::read(input, MAX_OUTPUT_BYTES).err(),
                Some(ReadError::Syntax)
            );
        }
    }

    #[test]
    fn raw_numbers_survive_serialization_without_binary_floats() {
        #[derive(Serialize)]
        struct Frame<'a> {
            text: &'a str,
            structured_output: &'a Payload,
        }

        let payload = Payload::read(
            br#" { "b": [9007199254740993, 0.1234567890123456789012345678901234,
             1e-308, -0.00e+999, -9223372036854775808, 1.0, 1e+0], "a": "\uD834\uDD1E" } "#,
            MAX_OUTPUT_BYTES,
        )
        .unwrap();
        let body = concat!(
            r#"{"b":[9007199254740993,0.1234567890123456789012345678901234,1e-308,"#,
            r#"0,-9223372036854775808,1.0,1e+0],"a":"𝄞"}"#
        );
        assert_eq!(payload.compact(), body);
        let mut bytes = Vec::new();
        serde_json::to_writer(
            &mut bytes,
            &Frame {
                text: "quoted \"\n",
                structured_output: &payload,
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!(
                r#"{{"text":{},"structured_output":{body}}}"#,
                json!("quoted \"\n")
            )
        );
    }

    #[test]
    fn decimal_vectors_cover_exact_equality_and_signed_limits() {
        let read = |token| Decimal::read(token).unwrap();
        assert_eq!(read("1"), read("1.0"));
        assert_eq!(read("1"), read("1e0"));
        assert_eq!(read("-0.00e-999"), read("0"));
        assert_eq!(read("0e+999").as_i64(), Some(0));
        assert_eq!(read("1.200e1").as_i64(), Some(12));
        assert_eq!(
            read("9007199254740993").as_i64(),
            Some(9_007_199_254_740_993)
        );
        assert_ne!(read("9007199254740992"), read("9007199254740993"));
        assert_eq!(read("9223372036854775807.0").as_i64(), Some(i64::MAX));
        assert_eq!(read("-9223372036854775808").as_i64(), Some(i64::MIN));
        assert_eq!(read("9.223372036854775807e18"), read("9223372036854775807"));
        assert_eq!(read("1.2e-308").as_i64(), None);
        assert_ne!(read("1.2e-308"), read("0"));
        assert_ne!(
            read("0.1234567890123456789012345678901234"),
            read("0.1234567890123456789012345678901235")
        );
        for token in [
            "0e-1000",
            "0e+1000",
            "1e309",
            "1e-309",
            "1e-999",
            "1e19",
            "9223372036854775808",
            "-9223372036854775809",
            "9223372036854775807.000000000000001",
            "-9223372036854775808.0001",
            "0.12345678901234567890123456789012345",
            "+1",
            "01",
            "-",
            "-.1",
            "1.",
            "1e",
            "1e+",
            "1e1e1",
        ] {
            assert!(Decimal::read(token).is_none(), "{token}");
        }
        assert_eq!(read(&format!("1.{}", "0".repeat(62))), read("1"));
        assert!(Decimal::read(&format!("1.{}", "0".repeat(63))).is_none());
    }

    #[test]
    fn raw_depth_count_and_compact_utf8_limits_are_inclusive() {
        let nested = |n: usize| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        let array = |n: usize| format!("[{}0]", "0,".repeat(n - 1));
        for (at_cap, above_cap) in [(nested(32), nested(33)), (array(65_535), array(65_536))] {
            assert!(Payload::read_output(at_cap.as_bytes()).is_ok());
            assert_eq!(
                Payload::read_output(above_cap.as_bytes()).err(),
                Some(ReadError::Limit)
            );
        }
        let escaped = br#"     {"x" : "\uD834\uDD1E"}     "#;
        assert_eq!(
            Payload::read(escaped, 12).unwrap().compact(),
            r#"{"x":"𝄞"}"#
        );
        assert_eq!(Payload::read(escaped, 11).err(), Some(ReadError::Limit));
    }

    #[test]
    fn structured_output_compact_cap_is_one_mib() {
        let payload = |size: usize| format!("{{\"x\":\"{}\"}}", "a".repeat(size - 8));
        assert!(Payload::read_output(payload(1_048_576).as_bytes()).is_ok());
        assert_eq!(
            Payload::read_output(payload(1_048_577).as_bytes()).err(),
            Some(ReadError::Limit)
        );
    }
}
