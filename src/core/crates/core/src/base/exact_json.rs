//! Strict JSON for opt-in payloads whose numbers must survive a round trip.

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, hash_map::Entry};
use std::fmt;
use std::io::{self, Write};

// A path, so the conformance tests can compile this file on its own.
#[path = "exact_limits.rs"]
mod limits;
use limits::{
    MAX_EXACT_ADJUSTED, MAX_EXACT_CONTAINERS as MAX_CONTAINERS, MAX_EXACT_DIGITS as MAX_DIGITS,
    MAX_EXACT_EXPONENT, MAX_EXACT_NEGATIVE_ADJUSTED, MAX_EXACT_NUMBER_BYTES as MAX_NUMBER_BYTES,
    MAX_EXACT_VALUES as MAX_VALUES,
};
pub(crate) const MAX_SCHEMA_BYTES: usize = 16 * 1024;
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
        if exponent.unsigned_abs() as usize > MAX_EXACT_EXPONENT {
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
        let range = -(MAX_EXACT_NEGATIVE_ADJUSTED as i16)..=MAX_EXACT_ADJUSTED as i16;
        if trimmed.len() > MAX_DIGITS || !range.contains(&adjusted) {
            return None;
        }
        let coefficient = trimmed.parse::<u128>().ok()?;
        if adjusted == MAX_EXACT_ADJUSTED as i16 {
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

    /// Test a nonnegative decimal against an integer without rounding.
    pub(crate) fn at_most(self, limit: u128) -> bool {
        if self.negative {
            return false;
        }
        if self.exponent >= 0 {
            self.coefficient * 10u128.pow(self.exponent as u32) <= limit
        } else {
            10u128.checked_pow((-self.exponent) as u32)
                .and_then(|scale| limit.checked_mul(scale))
                .is_none_or(|scaled| self.coefficient <= scaled)
        }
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
    fn read(bytes: &[u8]) -> Result<Self, ReadError> {
        if bytes.len() > MAX_NUMBER_BYTES {
            return Err(ReadError::Number);
        }
        let token: &RawValue = serde_json::from_slice(bytes).map_err(|_| ReadError::Syntax)?;
        let decimal = Decimal::read(token.get()).ok_or(ReadError::Number)?;
        Ok(Self {
            decimal,
            token: token.to_owned(),
        })
    }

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
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Scalar {
    Null,
    Boolean(bool),
    Number(Number),
    String(String),
}

// Delegate without enum tags or derive macros. The standalone core builds
// without the serde derive feature that its development validator enables.
impl Serialize for Scalar {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Boolean(value) => value.serialize(serializer),
            Self::Number(value) => value.serialize(serializer),
            Self::String(value) => value.serialize(serializer),
        }
    }
}

/// Exact scalar types supported by schemas and report specifications.
#[derive(Clone, Copy)]
pub(crate) enum ScalarKind {
    Null,
    Boolean,
    Number,
    Integer,
    String,
}

impl ScalarKind {
    /// Resolve a declared scalar type name.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "null" => Some(Self::Null),
            "boolean" => Some(Self::Boolean),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            "string" => Some(Self::String),
            _ => None,
        }
    }

    /// Match the exact JSON value, including integral decimal spellings.
    pub(crate) fn matches(self, value: &Scalar) -> bool {
        match (self, value) {
            (Self::Integer, Scalar::Number(number)) => number.as_i64().is_some(),
            (Self::Null, Scalar::Null)
            | (Self::Boolean, Scalar::Boolean(_))
            | (Self::Number, Scalar::Number(_))
            | (Self::String, Scalar::String(_)) => true,
            _ => false,
        }
    }
}

#[derive(Eq, PartialEq)]
pub(crate) enum ExactValue {
    Scalar(Scalar),
    Object(Object),
    Array(Vec<ExactValue>),
}

impl Serialize for ExactValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Scalar(value) => value.serialize(serializer),
            Self::Object(value) => value.serialize(serializer),
            Self::Array(value) => value.serialize(serializer),
        }
    }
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

impl PartialEq for Object {
    fn eq(&self, other: &Self) -> bool {
        self.fields == other.fields
    }
}

impl Eq for Object {}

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
        let state = ReadState::new(byte_limit);
        let input = JsonInput::new(input, &state);
        let mut deserializer = serde_json::Deserializer::from_reader(input);
        let value = state
            .at(0)
            .deserialize(&mut deserializer)
            .map_err(|_| state.error.get().unwrap_or(ReadError::Syntax))?;
        deserializer.end().map_err(|_| ReadError::Syntax)?;
        // A rejected number can reach serde as EOF. After the root, it is trailing input.
        if state.error.get().is_some() {
            return Err(ReadError::Syntax);
        }
        let mut compact = Compact {
            bytes: Vec::new(),
            limit: byte_limit,
        };
        serde_json::to_writer(&mut compact, &value).map_err(|_| ReadError::Limit)?;
        let json = String::from_utf8(compact.bytes).map_err(|_| ReadError::Syntax)?;
        Ok(Self { value, json })
    }

    #[cfg(test)]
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

/// Feed serde one token stream and retain the original number at each 0 placeholder.
/// Serde still handles all container structure, literals and string decoding.
struct JsonInput<'a> {
    remaining: &'a [u8],
    state: &'a ReadState,
    string_limit: Option<usize>,
    escaped: bool,
}

impl<'a> JsonInput<'a> {
    fn new(input: &'a [u8], state: &'a ReadState) -> Self {
        Self {
            remaining: input,
            state,
            string_limit: None,
            escaped: false,
        }
    }

    fn number(&mut self, out: &mut u8) -> usize {
        let width = self
            .remaining
            .iter()
            .take(MAX_NUMBER_BYTES + 1)
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
            .count();
        let number = match Number::read(&self.remaining[..width]) {
            Ok(number) => number,
            Err(error) => {
                self.state.error.set(Some(error));
                return 0;
            }
        };
        self.state.number.set(Some(number));
        self.remaining = &self.remaining[width..];
        *out = b'0';
        1
    }
}

impl io::Read for JsonInput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Serde can ask for more input while unwinding a rejected container.
        if self.state.error.get().is_some() {
            return Ok(0);
        }
        let (Some(out), Some((&byte, rest))) = (buffer.first_mut(), self.remaining.split_first())
        else {
            return Ok(0);
        };
        if let Some(left) = self.string_limit {
            if left == 0 {
                self.state.error.set(Some(ReadError::Limit));
                return Ok(0);
            }
            self.string_limit = (self.escaped || byte != b'"').then_some(left - 1);
            self.escaped = !self.escaped && byte == b'\\';
        } else if byte == b'"' {
            // Escapes use at most six input bytes per decoded byte.
            self.string_limit = Some(
                self.state
                    .string_bytes_left
                    .get()
                    .saturating_mul(6)
                    .saturating_add(1),
            );
        } else if matches!(byte, b'-' | b'0'..=b'9') {
            return Ok(self.number(out));
        }
        self.remaining = rest;
        *out = byte;
        Ok(1)
    }
}

struct ReadState {
    values_left: Cell<usize>,
    string_bytes_left: Cell<usize>,
    number: Cell<Option<Number>>,
    error: Cell<Option<ReadError>>,
}

impl ReadState {
    fn new(byte_limit: usize) -> Self {
        Self {
            values_left: Cell::new(MAX_VALUES),
            string_bytes_left: Cell::new(byte_limit),
            number: Cell::new(None),
            error: Cell::new(None),
        }
    }

    fn at(&self, depth: usize) -> Item<'_> {
        Item { state: self, depth }
    }

    fn fail<E: serde::de::Error>(&self, reason: ReadError) -> E {
        self.error.set(Some(reason));
        E::custom("invalid strict JSON payload")
    }

    fn charge<E: serde::de::Error>(&self, budget: &Cell<usize>, amount: usize) -> Result<(), E> {
        budget.set(
            budget
                .get()
                .checked_sub(amount)
                .ok_or_else(|| self.fail(ReadError::Limit))?,
        );
        Ok(())
    }

    fn check_depth<E: serde::de::Error>(&self, depth: usize) -> Result<(), E> {
        if depth == MAX_CONTAINERS {
            return Err(self.fail(ReadError::Limit));
        }
        Ok(())
    }
}

struct Item<'a> {
    state: &'a ReadState,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Item<'_> {
    type Value = ExactValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<ExactValue, D::Error> {
        self.state.charge(&self.state.values_left, 1)?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Item<'_> {
    type Value = ExactValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<ExactValue, E> {
        Ok(ExactValue::Scalar(Scalar::Null))
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<ExactValue, E> {
        Ok(ExactValue::Scalar(Scalar::Boolean(value)))
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<ExactValue, E> {
        self.state
            .charge(&self.state.string_bytes_left, text.len())?;
        Ok(ExactValue::Scalar(Scalar::String(text.to_owned())))
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<ExactValue, E> {
        let number = self
            .state
            .number
            .take()
            .ok_or_else(|| self.state.fail(ReadError::Syntax))?;
        Ok(ExactValue::Scalar(Scalar::Number(number)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<ExactValue, A::Error> {
        self.state.check_depth(self.depth)?;
        let mut object = Object {
            fields: HashMap::new(),
            order: Vec::new(),
        };
        while let Some(key) = members.next_key::<String>()? {
            self.state
                .charge(&self.state.string_bytes_left, key.len())?;
            match object.fields.entry(key) {
                Entry::Occupied(_) => return Err(self.state.fail(ReadError::DuplicateMember)),
                Entry::Vacant(entry) => {
                    let value = members.next_value_seed(self.state.at(self.depth + 1))?;
                    object.order.push(entry.key().clone());
                    entry.insert(value);
                }
            }
        }
        Ok(ExactValue::Object(object))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<ExactValue, A::Error> {
        self.state.check_depth(self.depth)?;
        let mut values = Vec::new();
        while let Some(value) = items.next_element_seed(self.state.at(self.depth + 1))? {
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
            b"null 1e309",
            b"[0 1]",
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
             1e-308, -0.00e+999, -9223372036854775808, 1.0, 1e+0],
             "a": "\uD834\uDD1E", "s": "\"-0 1E2 \\ 9" } "#,
            MAX_OUTPUT_BYTES,
        )
        .unwrap();
        let body = concat!(
            r#"{"b":[9007199254740993,0.1234567890123456789012345678901234,1e-308,"#,
            r#"0,-9223372036854775808,1.0,1e+0],"a":"𝄞","s":"\"-0 1E2 \\ 9"}"#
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
    fn shared_scalar_kinds_match_exact_json_values() {
        let names = ["null", "boolean", "number", "integer", "string"];
        assert!(ScalarKind::from_name("object").is_none());
        for (text, expected) in [
            ("null", [true, false, false, false, false]),
            ("true", [false, true, false, false, false]),
            ("9223372036854775807.0", [false, false, true, true, false]),
            ("1e0", [false, false, true, true, false]),
            (
                "1.000000000000000000001",
                [false, false, true, false, false],
            ),
            ("\"1\"", [false, false, false, false, true]),
        ] {
            let ExactValue::Scalar(value) = Payload::read_output(text.as_bytes()).unwrap().value
            else {
                panic!("{text} must decode as a scalar");
            };
            for (name, matches) in names.into_iter().zip(expected) {
                let kind = ScalarKind::from_name(name).unwrap();
                assert_eq!(kind.matches(&value), matches, "{text} as {name}");
            }
        }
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
    fn depth_limit_rejects_the_33rd_opener_before_its_tail() {
        let token = "9007199254740993.0E-0";
        for (opening, closing) in [("[", "]"), (r#"{"x":"#, "}")] {
            let prefix = opening.repeat(32);
            let at_cap = format!("{prefix}{token}{}", closing.repeat(32));
            let parsed = Payload::read_output(at_cap.as_bytes()).unwrap();
            assert_eq!(parsed.compact(), at_cap);
            assert_eq!(serde_json::to_string(&parsed).unwrap(), at_cap);

            let malformed_tail = format!("{prefix}{opening}{}!", " ".repeat(8192));
            assert_eq!(
                Payload::read_output(malformed_tail.as_bytes()).err(),
                Some(ReadError::Limit),
                "the 33rd opener must take precedence over malformed contents"
            );
        }
    }

    #[test]
    fn depth_rejection_leaves_the_tail_unread_during_unwind() {
        let tail = b"    !";
        for (prefix, opener) in [(b"[".as_slice(), b"["), (br#"{"x":"#, b"{")] {
            let bytes = [prefix.repeat(32).as_slice(), opener, tail].concat();
            let state = ReadState::new(MAX_OUTPUT_BYTES);
            let mut input = JsonInput::new(&bytes, &state);
            let mut deserializer = serde_json::Deserializer::from_reader(&mut input);
            assert!(state.at(0).deserialize(&mut deserializer).is_err());
            assert_eq!(state.error.get(), Some(ReadError::Limit));
            assert_eq!(input.remaining, tail);
        }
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
