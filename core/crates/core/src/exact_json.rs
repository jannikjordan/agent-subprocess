//! Strict JSON for opt-in payloads whose numbers must survive a round trip.

use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use std::collections::HashMap;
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

/// The scalar types shared by schema enums and report fields.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Scalar {
    Null,
    Boolean(bool),
    Number(Decimal),
    String(String),
}

pub(crate) enum ExactValue {
    Scalar(Scalar),
    Object(HashMap<String, ExactValue>),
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

/// A checked tree plus its compact JSON, with original number spelling except
/// that all representations of zero emit as 0.
pub(crate) struct Payload {
    pub(crate) value: ExactValue,
    json: Box<RawValue>,
}

impl Payload {
    /// Read a provider result with the structured-output byte budget.
    pub(crate) fn read_output(input: &[u8]) -> Result<Self, ReadError> {
        Self::read(input, MAX_OUTPUT_BYTES)
    }

    /// Read a complete payload and enforce its byte, depth and value limits.
    pub(crate) fn read(input: &[u8], byte_limit: usize) -> Result<Self, ReadError> {
        let input = std::str::from_utf8(input).map_err(|_| ReadError::Syntax)?;
        let mut reader = Reader {
            remaining: input,
            values_left: MAX_VALUES,
            compact: Compact {
                bytes: Vec::new(),
                limit: byte_limit,
            },
        };
        let value = reader.value(0)?;
        if !reader.trim().is_empty() {
            return Err(ReadError::Syntax);
        }
        let text = String::from_utf8(reader.compact.bytes).map_err(|_| ReadError::Syntax)?;
        let json = RawValue::from_string(text).map_err(|_| ReadError::Syntax)?;
        Ok(Self { value, json })
    }

    pub(crate) fn compact(&self) -> &str {
        self.json.get()
    }

    pub(crate) fn into_raw(self) -> Box<RawValue> {
        self.json
    }
}

impl Serialize for Payload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.json.serialize(serializer)
    }
}

/// Enforce the budget while compacting, before accepting an oversized tree.
struct Compact {
    bytes: Vec<u8>,
    limit: usize,
}

impl Compact {
    fn append(&mut self, text: &str) -> Result<(), ReadError> {
        self.write_all(text.as_bytes())
            .map_err(|_| ReadError::Limit)
    }

    fn remaining(&self) -> usize {
        self.limit - self.bytes.len()
    }
}

impl Write for Compact {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining() {
            return Err(io::Error::other("JSON payload exceeds compact byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Reader<'a> {
    remaining: &'a str,
    values_left: usize,
    compact: Compact,
}

impl Reader<'_> {
    fn trim(&mut self) -> &str {
        self.remaining = self.remaining.trim_start_matches([' ', '\n', '\r', '\t']);
        self.remaining
    }

    fn consume(&mut self, token: &str) -> Result<bool, ReadError> {
        self.trim();
        let Some(rest) = self.remaining.strip_prefix(token) else {
            return Ok(false);
        };
        self.remaining = rest;
        self.compact.append(token)?;
        Ok(true)
    }

    fn require(&mut self, token: &str) -> Result<(), ReadError> {
        self.consume(token)?.then_some(()).ok_or(ReadError::Syntax)
    }

    fn string(&mut self) -> Result<String, ReadError> {
        if !self.trim().starts_with('"') {
            return Err(ReadError::Syntax);
        }
        // Every JSON escape uses at most six input bytes per compact byte.
        // Bound what serde can allocate even for an unterminated string.
        let input = self.remaining.as_bytes();
        let limit = self.compact.remaining().saturating_mul(6);
        let window = &input[..input.len().min(limit)];
        let mut strings = serde_json::Deserializer::from_slice(window).into_iter::<String>();
        let text = strings.next().ok_or(ReadError::Limit)?.map_err(|error| {
            if error.is_eof() && window.len() < input.len() {
                ReadError::Limit
            } else {
                ReadError::Syntax
            }
        })?;
        self.remaining = &self.remaining[strings.byte_offset()..];
        serde_json::to_writer(&mut self.compact, &text).map_err(|_| ReadError::Limit)?;
        Ok(text)
    }

    fn number(&mut self) -> Result<Scalar, ReadError> {
        let len = self
            .remaining
            .bytes()
            .take(MAX_NUMBER_BYTES + 1)
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
            .count();
        let (token, rest) = self.remaining.split_at(len);
        let number = Decimal::read(token).ok_or(ReadError::Number)?;
        self.remaining = rest;
        self.compact
            .append(if number.coefficient == 0 { "0" } else { token })?;
        Ok(Scalar::Number(number))
    }

    fn sequence(
        &mut self,
        end: &str,
        mut item: impl FnMut(&mut Self) -> Result<(), ReadError>,
    ) -> Result<(), ReadError> {
        if !self.consume(end)? {
            loop {
                item(self)?;
                if self.consume(end)? {
                    break;
                }
                self.require(",")?;
            }
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<ExactValue, ReadError> {
        self.values_left = self.values_left.checked_sub(1).ok_or(ReadError::Limit)?;
        let scalar = match self.trim().as_bytes().first() {
            Some(b'{' | b'[') if depth == MAX_CONTAINERS => return Err(ReadError::Limit),
            Some(b'{') => {
                self.require("{")?;
                let mut fields = HashMap::new();
                self.sequence("}", |reader| {
                    let key = reader.string()?;
                    if fields.contains_key(&key) {
                        return Err(ReadError::DuplicateMember);
                    }
                    reader.require(":")?;
                    fields.insert(key, reader.value(depth + 1)?);
                    Ok(())
                })?;
                return Ok(ExactValue::Object(fields));
            }
            Some(b'[') => {
                self.require("[")?;
                let mut items = Vec::new();
                self.sequence("]", |reader| {
                    items.push(reader.value(depth + 1)?);
                    Ok(())
                })?;
                return Ok(ExactValue::Array(items));
            }
            Some(b'"') => Scalar::String(self.string()?),
            Some(b'-' | b'0'..=b'9') => self.number()?,
            Some(b'n') => {
                self.require("null")?;
                Scalar::Null
            }
            Some(b't') => {
                self.require("true")?;
                Scalar::Boolean(true)
            }
            Some(b'f') => {
                self.require("false")?;
                Scalar::Boolean(false)
            }
            _ => return Err(ReadError::Syntax),
        };
        Ok(ExactValue::Scalar(scalar))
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
        assert_eq!(read("0e999").as_i64(), Some(0));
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
        for (at_cap, above_cap) in [
            (nested(32), nested(33)),
            (array(65_535), array(65_536)),
            (
                format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_OUTPUT_BYTES - 8)),
                format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_OUTPUT_BYTES - 7)),
            ),
        ] {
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
}
