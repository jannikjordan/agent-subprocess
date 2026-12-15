//! Compilation and bounded validation for the common output schema subset.

use crate::exact_json::{ExactValue, Payload, ReadError, Scalar};
use crate::process::{Stop, StopReason, check_deadline};
use std::collections::{BTreeMap, HashMap, HashSet};
use tokio::time::Instant;

const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_DEPTH: usize = 10;
const MAX_MEMBERS: usize = 100;
const MAX_BRANCHES: usize = 8;
const MAX_STEPS: usize = 1_000_000;
const CHECK_INTERVAL: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SchemaError {
    Payload(ReadError),
    Subset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ValidationError {
    Mismatch,
    StepLimit,
    TimedOut,
    Stopped(StopReason),
}

pub(crate) struct Schema {
    root: Node,
    json: String,
}

impl Schema {
    /// Compile a closed object schema and index its properties and enums once.
    pub(crate) fn compile(input: &[u8]) -> Result<Self, SchemaError> {
        let payload = Payload::read(input, MAX_SCHEMA_BYTES).map_err(SchemaError::Payload)?;
        let root = Node::compile(&payload.value, 1, false)?;
        if !matches!(root, Node::Object(_)) {
            return Err(SchemaError::Subset);
        }
        Ok(Self {
            root,
            json: payload.into_compact(),
        })
    }

    pub(crate) fn compact(&self) -> &str {
        &self.json
    }

    /// Check a provisional result, including the stop state at completion.
    pub(crate) fn validate(
        &self,
        value: &ExactValue,
        budget: &mut ValidationBudget<'_>,
    ) -> Result<(), ValidationError> {
        budget.checkpoint()?;
        let decision = self.root.matches(value, budget);
        budget.checkpoint()?;
        match decision? {
            true => Ok(()),
            false => Err(ValidationError::Mismatch),
        }
    }
}

/// One budget for all validation attempts of a run.
pub(crate) struct ValidationBudget<'a> {
    steps_left: usize,
    stop: &'a Stop,
    deadline: Instant,
    #[cfg(test)]
    first_step: Option<Box<dyn FnOnce() + Send>>,
}

impl<'a> ValidationBudget<'a> {
    pub(crate) fn new(stop: &'a Stop, deadline: Instant) -> Self {
        Self {
            steps_left: MAX_STEPS,
            stop,
            deadline,
            #[cfg(test)]
            first_step: None,
        }
    }

    fn checkpoint(&self) -> Result<(), ValidationError> {
        if let Some(reason) = self.stop.reason() {
            return Err(ValidationError::Stopped(reason));
        }
        check_deadline(self.deadline).map_err(|_| ValidationError::TimedOut)
    }

    fn step(&mut self) -> Result<(), ValidationError> {
        self.steps_left = self
            .steps_left
            .checked_sub(1)
            .ok_or(ValidationError::StepLimit)?;
        #[cfg(test)]
        if let Some(first_step) = self.first_step.take() {
            first_step();
        }
        if self.steps_left.is_multiple_of(CHECK_INTERVAL) {
            self.checkpoint()?;
        }
        Ok(())
    }
}

type Object = HashMap<String, ExactValue>;

enum Node {
    Object(BTreeMap<String, Node>),
    Array(Box<Node>),
    Scalar(Kind, Vec<Scalar>),
    Union(Vec<Node>),
}

impl Node {
    fn compile(value: &ExactValue, depth: usize, allow_union: bool) -> Result<Self, SchemaError> {
        let ExactValue::Object(fields) = value else {
            return Err(SchemaError::Subset);
        };
        let fields = &fields.fields;
        if depth > MAX_SCHEMA_DEPTH {
            return Err(SchemaError::Subset);
        }
        if let Some(union) = fields.get("anyOf") {
            keywords(fields, &["anyOf"])?;
            let ExactValue::Array(branches) = union else {
                return Err(SchemaError::Subset);
            };
            if !allow_union || !(2..=MAX_BRANCHES).contains(&branches.len()) {
                return Err(SchemaError::Subset);
            }
            return branches
                .iter()
                .map(|branch| Self::compile(branch, depth + 1, false))
                .collect::<Result<_, _>>()
                .map(Self::Union);
        }
        match fields.get("type").and_then(ExactValue::as_str) {
            Some("object") => Self::compile_object(fields, depth),
            Some("array") => {
                keywords(fields, &["type", "title", "items"])?;
                let item = fields.get("items").ok_or(SchemaError::Subset)?;
                Ok(Self::Array(Box::new(Self::compile(item, depth + 1, true)?)))
            }
            Some(name) => {
                keywords(fields, &["type", "title", "enum"])?;
                let kind = Kind::from_name(name).ok_or(SchemaError::Subset)?;
                Ok(Self::Scalar(kind, enum_values(fields.get("enum"), kind)?))
            }
            None => Err(SchemaError::Subset),
        }
    }

    fn compile_object(fields: &Object, depth: usize) -> Result<Self, SchemaError> {
        keywords(
            fields,
            &[
                "type",
                "title",
                "properties",
                "required",
                "additionalProperties",
            ],
        )?;
        let (
            Some(ExactValue::Object(properties)),
            Some(ExactValue::Array(required)),
            Some(ExactValue::Scalar(Scalar::Boolean(false))),
        ) = (
            fields.get("properties"),
            fields.get("required"),
            fields.get("additionalProperties"),
        )
        else {
            return Err(SchemaError::Subset);
        };
        let properties = &properties.fields;
        if !(1..=MAX_MEMBERS).contains(&properties.len()) || required.len() != properties.len() {
            return Err(SchemaError::Subset);
        }
        let mut keys = HashSet::with_capacity(required.len());
        for key in required {
            let name = key.as_str().ok_or(SchemaError::Subset)?;
            if name.is_empty() || !properties.contains_key(name) || !keys.insert(name) {
                return Err(SchemaError::Subset);
            }
        }
        properties
            .iter()
            .map(|(name, node)| Ok((name.clone(), Self::compile(node, depth + 1, true)?)))
            .collect::<Result<_, _>>()
            .map(Self::Object)
    }

    fn matches(
        &self,
        value: &ExactValue,
        budget: &mut ValidationBudget<'_>,
    ) -> Result<bool, ValidationError> {
        budget.step()?;
        match (self, value) {
            (Self::Object(fields), ExactValue::Object(values))
                if fields.len() == values.fields.len() =>
            {
                // A fixed traversal order keeps near-limit decisions deterministic.
                for (key, node) in fields {
                    budget.step()?;
                    let Some(value) = values.fields.get(key) else {
                        return Ok(false);
                    };
                    if !node.matches(value, budget)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Self::Array(item), ExactValue::Array(items)) => {
                for element in items {
                    if !item.matches(element, budget)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Self::Scalar(kind, choices), ExactValue::Scalar(value)) if kind.matches(value) => {
                in_enum(choices, value, budget)
            }
            (Self::Union(branches), _) => {
                for branch in branches {
                    budget.step()?;
                    if branch.matches(value, budget)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }
}

fn keywords(fields: &Object, allowed: &[&str]) -> Result<(), SchemaError> {
    for (name, value) in fields {
        let name = name.as_str();
        if (name != "description" && !allowed.contains(&name))
            || (matches!(name, "title" | "description") && value.as_str().is_none())
        {
            return Err(SchemaError::Subset);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Kind {
    Null,
    Boolean,
    Number,
    Integer,
    String,
}

impl Kind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "null" => Some(Self::Null),
            "boolean" => Some(Self::Boolean),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            "string" => Some(Self::String),
            _ => None,
        }
    }

    fn matches(self, value: &Scalar) -> bool {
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

fn enum_values(value: Option<&ExactValue>, kind: Kind) -> Result<Vec<Scalar>, SchemaError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let ExactValue::Array(values) = value else {
        return Err(SchemaError::Subset);
    };
    if !(1..=MAX_MEMBERS).contains(&values.len()) {
        return Err(SchemaError::Subset);
    }
    let mut choices = Vec::with_capacity(values.len());
    for value in values {
        match value {
            ExactValue::Scalar(value) if kind.matches(value) => choices.push(value.clone()),
            _ => return Err(SchemaError::Subset),
        }
    }
    choices.sort_unstable();
    if choices.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(SchemaError::Subset);
    }
    Ok(choices)
}

fn in_enum(
    choices: &[Scalar],
    value: &Scalar,
    budget: &mut ValidationBudget<'_>,
) -> Result<bool, ValidationError> {
    // Charge each comparison and propagate exhaustion out of a failed branch.
    if choices.is_empty() {
        return Ok(true);
    }
    let mut range = choices;
    while !range.is_empty() {
        budget.step()?;
        let middle = range.len() / 2;
        match range[middle].cmp(value) {
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Less => range = &range[middle + 1..],
            std::cmp::Ordering::Greater => range = &range[..middle],
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exact_json::MAX_OUTPUT_BYTES;
    use crate::process::{StopHandle, stop_channel};
    use serde_json::{Value, json};
    use std::time::Duration;

    fn object(properties: Value) -> Value {
        let names: Vec<_> = properties.as_object().unwrap().keys().cloned().collect();
        json!({
            "type": "object",
            "properties": properties,
            "required": names,
            "additionalProperties": false
        })
    }

    fn wrapped(node: Value) -> Value {
        object(json!({"x": node}))
    }

    fn compile(schema: &Value) -> Result<Schema, SchemaError> {
        Schema::compile(schema.to_string().as_bytes())
    }

    fn validate(schema: &Schema, text: &str) -> Result<(), ValidationError> {
        let (_, stop) = stop_channel();
        let mut budget = ValidationBudget::new(&stop, Instant::now() + Duration::from_secs(30));
        let payload = Payload::read(text.as_bytes(), MAX_OUTPUT_BYTES).unwrap();
        schema.validate(&payload.value, &mut budget)
    }

    #[test]
    fn schema_subset_rejects_rules_outside_the_common_contract() {
        for schema in [
            json!(true),
            json!({"type": "string"}),
            json!({"anyOf": [wrapped(json!({"type": "null"})), wrapped(json!({"type": "boolean"}))]}),
            object(json!({})),
            object(json!({"": {"type": "null"}})),
            json!({"type": "object", "properties": {"x": {"type": "null"}}, "required": ["x"]}),
            json!({"type": "object", "properties": {"x": {"type": "null"}}, "required": [], "additionalProperties": false}),
            json!({"type": "object", "properties": {"x": {"type": "null"}}, "required": ["y"], "additionalProperties": false}),
            json!({"type": "object", "properties": {"x": {"type": "null"}, "y": {"type": "null"}}, "required": ["x", "x"], "additionalProperties": false}),
            json!({"type": "object", "properties": {"x": {"type": "null"}}, "required": ["x"], "additionalProperties": true}),
        ] {
            assert_eq!(
                compile(&schema).err(),
                Some(SchemaError::Subset),
                "{schema}"
            );
        }
        for node in [
            json!({"type": ["string", "null"]}),
            json!({"type": "string", "format": "email"}),
            json!({"type": "string", "description": 1}),
            json!({"type": "number", "$ref": "#/other"}),
            json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"], "additionalProperties": true}),
            json!({"type": "array", "items": [{"type": "null"}]}),
            json!({"type": "array", "items": {"type": "null"}, "enum": [[null]]}),
            json!({"type": "integer", "enum": [true]}),
            json!({"type": "integer", "enum": [0.5]}),
            json!({"type": "boolean", "enum": []}),
            json!({"anyOf": [{"type": "string"}]}),
            json!({"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Union"}),
            json!({"anyOf": [{"type": "string"}, {"anyOf": [{"type": "number"}, {"type": "null"}]}]}),
        ] {
            assert_eq!(
                compile(&wrapped(node.clone())).err(),
                Some(SchemaError::Subset),
                "{node}"
            );
        }
    }

    #[test]
    fn subset_count_and_depth_caps_are_inclusive() {
        for n in [100, 101] {
            let properties: serde_json::Map<String, Value> = (0..n)
                .map(|index| (format!("p{index}"), json!({"type": "null"})))
                .collect();
            assert_eq!(
                compile(&object(Value::Object(properties))).is_ok(),
                n == 100
            );
            let choices: Vec<_> = (0..n).collect();
            assert_eq!(
                compile(&wrapped(json!({"type": "integer", "enum": choices}))).is_ok(),
                n == 100
            );
        }
        for n in [8, 9] {
            let branches = vec![json!({"type": "null"}); n];
            assert_eq!(
                compile(&wrapped(json!({"anyOf": branches}))).is_ok(),
                n == 8
            );
            let arrays = (0..n).fold(
                json!({"type": "null"}),
                |items, _| json!({"type": "array", "items": items}),
            );
            assert_eq!(compile(&wrapped(arrays)).is_ok(), n == 8);
        }
    }

    #[test]
    fn schema_compact_cap_is_sixteen_kib() {
        let schema = wrapped(json!({"type": "null", "description": ""})).to_string();
        let at_cap = "a".repeat(16_384 - schema.len());
        let schema_with_description =
            |description: &str| schema.replace("\"\"", &format!("\"{description}\""));
        let compact = schema_with_description(&at_cap);
        let spaced = format!("   {compact}  ");
        assert_eq!(
            Schema::compile(spaced.as_bytes()).unwrap().compact(),
            compact
        );
        assert_eq!(
            Schema::compile(schema_with_description(&(at_cap + "a")).as_bytes()).err(),
            Some(SchemaError::Payload(ReadError::Limit))
        );
    }

    #[test]
    fn union_accepts_a_string_description() {
        let schema = wrapped(json!({
            "description": "Value may be absent",
            "anyOf": [{"type": "string"}, {"type": "null"}]
        }));
        assert!(compile(&schema).is_ok());
    }

    #[test]
    fn schema_depth_counts_both_the_union_and_its_branch() {
        let union = json!({"anyOf": [{"type": "string"}, {"type": "null"}]});
        let schema = |count| {
            wrapped((0..count).fold(
                union.clone(),
                |items, _| json!({"type": "array", "items": items}),
            ))
        };
        assert!(compile(&schema(7)).is_ok());
        assert_eq!(compile(&schema(8)).err(), Some(SchemaError::Subset));
    }

    #[test]
    fn enums_use_exact_numeric_identity_and_scalar_types() {
        let with_enum = |kind, choices: &str| {
            let template = wrapped(json!({"type": kind, "enum": []})).to_string();
            Schema::compile(template.replace("[]", choices).as_bytes())
        };
        for choices in ["[1,1.0]", "[1,1e0]", "[0,-0.00]", "[true,1]"] {
            assert_eq!(
                with_enum("number", choices).err(),
                Some(SchemaError::Subset)
            );
        }
        let integer = with_enum(
            "integer",
            "[9007199254740993,9223372036854775807,-9223372036854775808,1]",
        )
        .unwrap();
        for text in [
            "1.0",
            "1e0",
            "9007199254740993.0",
            "9223372036854775807",
            "-9223372036854775808",
        ] {
            assert_eq!(validate(&integer, &format!(r#"{{"x":{text}}}"#)), Ok(()));
        }
        for text in ["9007199254740992", "true", "1.000000000000000000001"] {
            assert_eq!(
                validate(&integer, &format!(r#"{{"x":{text}}}"#)),
                Err(ValidationError::Mismatch)
            );
        }
        let fraction =
            with_enum("number", "[1e-308,0.1234567890123456789012345678901234]").unwrap();
        assert_eq!(validate(&fraction, r#"{"x":10e-309}"#), Ok(()));
        assert_eq!(
            validate(&fraction, r#"{"x":0.1234567890123456789012345678901235}"#),
            Err(ValidationError::Mismatch)
        );
        let number = compile(&wrapped(json!({"type": "number"}))).unwrap();
        assert_eq!(validate(&number, r#"{"x":1}"#), Ok(()));
    }

    #[test]
    fn subset_matches_reference_validator_for_exactly_representable_values() {
        let schema = object(json!({
            "items": {"type": "array", "title": "Items", "items": {"anyOf": [
                {"type": "number", "enum": [2, 0.25]},
                {"type": "string", "enum": ["blue", "green"]},
                {"type": "object", "properties": {"ok": {"type": "boolean"}},
                    "required": ["ok"], "additionalProperties": false},
                {"type": "null"}
            ]}},
            "id": {"type": "integer", "description": "Sequence"}
        }));
        let ours = compile(&schema).unwrap();
        let reference = jsonschema::validator_for(&schema).unwrap();
        let compare = |value: &Value| {
            let expected = if reference.is_valid(value) {
                Ok(())
            } else {
                Err(ValidationError::Mismatch)
            };
            assert_eq!(validate(&ours, &value.to_string()), expected, "{value}");
        };
        for first in [
            json!(2.0),
            json!(0.25),
            json!(0.5),
            json!(null),
            json!("green"),
            json!("red"),
            json!({"ok": true}),
            json!({"ok": 1}),
            json!({"ok": true, "extra": 0}),
            json!({}),
            json!([]),
        ] {
            for id in [json!(2), json!(-2.0), json!(2.5), json!(true)] {
                let value = json!({"items": [first, "blue", null], "id": id});
                compare(&value);
            }
        }
        for value in [
            json!({"items": [], "id": 0}),
            json!({"items": []}),
            json!({"items": [], "name": 0}),
            json!({"items": [], "id": 0, "name": 0}),
            json!({"items": null, "id": 0}),
            json!([]),
        ] {
            compare(&value);
        }
    }

    #[test]
    fn step_cap_counts_lookups_branch_attempts_and_failed_enum_comparisons() {
        let (_, stop) = stop_channel();
        let deadline = Instant::now() + Duration::from_secs(30);
        let schema = compile(&wrapped(json!({"anyOf": [
            {"type": "integer", "enum": [1]},
            {"type": "integer"}
        ]})))
        .unwrap();
        let payload = Payload::read(br#"{"x":2}"#, MAX_OUTPUT_BYTES).unwrap();
        let mut budget = ValidationBudget::new(&stop, deadline);
        // Leave exactly the eight steps for this value. The next visit
        // belongs to the same run and cannot reset the counter.
        for _ in 0..1_000_000 - 8 {
            budget.step().unwrap();
        }
        assert_eq!(schema.validate(&payload.value, &mut budget), Ok(()));
        assert_eq!(budget.step(), Err(ValidationError::StepLimit));
        assert_eq!(
            schema.validate(&payload.value, &mut budget),
            Err(ValidationError::StepLimit)
        );
    }

    #[test]
    fn nested_arrays_and_unions_exhaust_the_fixed_budget() {
        let choices: Vec<_> = (0..100).collect();
        let mut branches = vec![json!({"type": "integer", "enum": choices}); 7];
        branches.push(json!({"type": "integer"}));
        let schema = compile(&wrapped(json!({
            "type": "array", "items": {"type": "array", "items": {"anyOf": branches}}
        })))
        .unwrap();
        let text = |count| format!(r#"{{"x":[[{}100]]}}"#, "100,".repeat(count));
        assert_eq!(validate(&schema, &text(10)), Ok(()));
        assert_eq!(
            validate(&schema, &text(25_000)),
            Err(ValidationError::StepLimit)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn validation_budget_checks_deadline_and_stop_between_batches() {
        let (handle, stop) = stop_channel();
        let mut budget = ValidationBudget::new(&stop, Instant::now() + Duration::from_secs(1));
        budget.steps_left = 2 * CHECK_INTERVAL + 1;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(budget.step(), Err(ValidationError::TimedOut));
        assert_eq!(budget.checkpoint(), Err(ValidationError::TimedOut));

        let mut budget = ValidationBudget::new(&stop, Instant::now() + Duration::from_secs(1));
        budget.steps_left = 2 * CHECK_INTERVAL + 2;
        handle.request(StopReason::Cancel);
        assert_eq!(budget.step(), Ok(()));
        assert_eq!(
            budget.step(),
            Err(ValidationError::Stopped(StopReason::Cancel))
        );
        assert_eq!(
            budget.checkpoint(),
            Err(ValidationError::Stopped(StopReason::Cancel))
        );
    }

    async fn interrupt_short_validation(
        interrupt: impl AsyncFnOnce(StopHandle),
    ) -> Result<(), ValidationError> {
        let (handle, stop) = stop_channel();
        let (entered, walking) = tokio::sync::oneshot::channel();
        let (resume, continue_walk) = std::sync::mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(1);
        let validation = tokio::task::spawn_blocking(move || {
            let schema = compile(&wrapped(json!({"type": "boolean"}))).unwrap();
            let payload = Payload::read_output(br#"{"x":true}"#).unwrap();
            let mut budget = ValidationBudget::new(&stop, deadline);
            budget.first_step = Some(Box::new(move || {
                entered.send(()).unwrap();
                continue_walk.recv().unwrap();
            }));
            let result = schema.validate(&payload.value, &mut budget);
            assert_eq!(budget.steps_left, 999_997);
            result
        });
        walking.await.unwrap();
        interrupt(handle).await;
        resume.send(()).unwrap();
        validation.await.unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn validation_completion_catches_a_deadline_crossed_within_one_batch() {
        let result = interrupt_short_validation(async |_| {
            tokio::time::advance(Duration::from_secs(1)).await;
        })
        .await;
        assert_eq!(result, Err(ValidationError::TimedOut));
    }

    #[tokio::test(start_paused = true)]
    async fn validation_completion_catches_a_stop_requested_within_one_batch() {
        let result =
            interrupt_short_validation(async |handle| handle.request(StopReason::Cancel)).await;
        assert_eq!(result, Err(ValidationError::Stopped(StopReason::Cancel)));
    }
}
