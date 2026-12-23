//! Checks a run's answer against the JSON Schema of `--output-schema`.
//!
//! A provider that enforces a schema enforces only part of it, and many cannot
//! at all, so the answer is always checked here. A schema that uses a keyword
//! this check does not know is refused before the run, because an answer
//! called matching has to match all of it.

use std::collections::BTreeMap;

use camino::Utf8Path;
use regex::Regex;
use rune_core::error::{Result, RuneError};
use serde_json::{Map, Value};

/// Largest schema file read: the model is sent the schema with the prompt.
const MAX_SCHEMA_BYTES: usize = 128 * 1024;

/// Most problems named for one answer.
const MAX_PROBLEMS: usize = 5;

/// How deep a schema and an answer may nest, which also ends a schema that
/// refers to itself.
const MAX_DEPTH: usize = 128;

/// Keywords that restrict nothing.
const ANNOTATIONS: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "$defs",
    "definitions",
    "title",
    "description",
    "default",
    "example",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "format",
    "contentEncoding",
    "contentMediaType",
];

/// A schema ready to check answers with.
#[derive(Clone, Debug)]
pub struct OutputSchema {
    root: Value,
    /// Every `pattern` of the schema, compiled.
    patterns: BTreeMap<String, Regex>,
}

impl OutputSchema {
    /// Reads a schema file.
    ///
    /// # Errors
    ///
    /// Fails for a file that cannot be read, is not a JSON Schema, or uses a
    /// keyword that cannot be checked.
    pub fn read(path: &Utf8Path) -> Result<Self> {
        let refuse = |message: String| RuneError::invalid_field("--output-schema", message);
        let text = std::fs::read_to_string(path)
            .map_err(|err| refuse(format!("`{path}` could not be read: {err}")))?;
        if text.len() > MAX_SCHEMA_BYTES {
            return Err(RuneError::too_large(
                "output schema",
                text.len(),
                MAX_SCHEMA_BYTES,
            ));
        }
        let root = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|err| refuse(format!("`{path}` is not JSON: {err}")))?;
        Self::new(root).map_err(|problem| {
            refuse(format!("`{path}` cannot be used: {problem}"))
                .with_hint("use the common keywords of JSON Schema draft 2020-12")
        })
    }

    /// Takes a schema whose every keyword can be checked, or says which cannot.
    fn new(root: Value) -> std::result::Result<Self, String> {
        let mut patterns = BTreeMap::new();
        prepare(&root, &root, "#", 0, &mut patterns)?;
        Ok(Self { root, patterns })
    }

    /// The schema, for the provider and the prompt.
    #[must_use]
    pub const fn value(&self) -> &Value {
        &self.root
    }

    /// Reads an answer as JSON and checks it.
    ///
    /// A code fence around the whole answer is taken off, since models add one
    /// out of habit. Returns the JSON as written, and its value.
    ///
    /// # Errors
    ///
    /// Returns what is wrong, most of it at once so one retry can mend it.
    pub fn check<'a>(&self, answer: &'a str) -> std::result::Result<(&'a str, Value), Vec<String>> {
        let text = unfenced(answer.trim());
        if text.is_empty() {
            return Err(vec!["the answer is empty".to_owned()]);
        }
        let value: Value = serde_json::from_str(text)
            .map_err(|err| vec![format!("the answer is not JSON alone: {err}")])?;
        let mut problems = Vec::new();
        self.visit(&self.root, &value, "", 0, &mut problems);
        if problems.is_empty() {
            Ok((text, value))
        } else {
            Err(problems)
        }
    }

    /// Whether a value matches a part of the schema.
    fn matches(&self, schema: &Value, value: &Value, depth: usize) -> bool {
        let mut problems = Vec::new();
        self.visit(schema, value, "", depth, &mut problems);
        problems.is_empty()
    }

    fn visit(
        &self,
        schema: &Value,
        value: &Value,
        at: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if problems.len() >= MAX_PROBLEMS {
            return;
        }
        let place = if at.is_empty() { "the answer" } else { at };
        let mut say = |problem: String| problems.push(format!("{place} {problem}"));
        let schema = match schema {
            Value::Bool(true) => return,
            Value::Object(schema) if depth < MAX_DEPTH => schema,
            Value::Object(_) => return say("is nested too deeply to check".to_owned()),
            _ => return say("must not be there".to_owned()),
        };
        let depth = depth.saturating_add(1);

        if let Some(expected) = schema.get("type")
            && !names(expected).any(|name| is_type(value, name))
        {
            let wanted: Vec<&str> = names(expected).collect();
            return say(format!("must be {}", wanted.join(" or ")));
        }
        if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
            && !allowed.iter().any(|one| same(one, value))
        {
            let allowed: Vec<String> = allowed.iter().map(Value::to_string).collect();
            say(format!("must be one of {}", allowed.join(", ")));
        }
        if let Some(only) = schema.get("const")
            && !same(only, value)
        {
            say(format!("must be {only}"));
        }
        match value {
            Value::Number(number) => {
                if let Some(problem) = number.as_f64().and_then(|n| number_problem(schema, n)) {
                    say(problem);
                }
            }
            Value::String(text) => {
                let length = text.chars().count();
                if let Some(problem) = size_problem(schema, "Length", length, "characters") {
                    say(problem);
                }
                if let Some(pattern) = schema.get("pattern").and_then(Value::as_str)
                    && !self.found(pattern, text)
                {
                    say(format!("must match the pattern {pattern}"));
                }
            }
            Value::Array(items) => {
                if let Some(problem) = size_problem(schema, "Items", items.len(), "items") {
                    say(problem);
                }
                if schema.get("uniqueItems") == Some(&Value::Bool(true))
                    && items
                        .iter()
                        .enumerate()
                        .any(|(index, item)| items.iter().take(index).any(|one| same(one, item)))
                {
                    say("must not repeat an item".to_owned());
                }
                if let Some(wanted) = schema.get("contains")
                    && !items.iter().any(|item| self.matches(wanted, item, depth))
                {
                    say("lacks an item its `contains` asks for".to_owned());
                }
                let first = schema.get("prefixItems").and_then(Value::as_array);
                let rest = schema.get("items");
                for (index, item) in items.iter().enumerate() {
                    if let Some(schema) = first.and_then(|first| first.get(index)).or(rest) {
                        self.visit(schema, item, &format!("{at}/{index}"), depth, problems);
                    }
                }
            }
            Value::Object(fields) => self.visit_object(schema, fields, at, depth, problems),
            Value::Null | Value::Bool(_) => {}
        }
        self.visit_combined(schema, value, at, depth, problems);
    }

    fn visit_object(
        &self,
        schema: &Map<String, Value>,
        fields: &Map<String, Value>,
        at: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        let place = if at.is_empty() { "the answer" } else { at };
        if let Some(problem) = size_problem(schema, "Properties", fields.len(), "properties") {
            problems.push(format!("{place} {problem}"));
        }
        let mut required: Vec<&str> = schema
            .get("required")
            .map_or(Vec::new(), |r| names(r).collect());
        if let Some(dependent) = schema.get("dependentRequired").and_then(Value::as_object) {
            for (name, more) in dependent {
                if fields.contains_key(name) {
                    required.extend(names(more));
                }
            }
        }
        for name in required {
            if !fields.contains_key(name) {
                problems.push(format!("{at}/{name} is missing"));
            }
        }
        let known = schema.get("properties").and_then(Value::as_object);
        let shaped = schema.get("patternProperties").and_then(Value::as_object);
        for (name, value) in fields {
            let at = format!("{at}/{name}");
            if let Some(wanted) = schema.get("propertyNames")
                && !self.matches(wanted, &Value::String(name.clone()), depth)
            {
                problems.push(format!("{at} has a name that is not allowed"));
            }
            let mut described = false;
            if let Some(schema) = known.and_then(|known| known.get(name)) {
                described = true;
                self.visit(schema, value, &at, depth, problems);
            }
            for (pattern, schema) in shaped.into_iter().flatten() {
                if self.found(pattern, name) {
                    described = true;
                    self.visit(schema, value, &at, depth, problems);
                }
            }
            if !described && let Some(schema) = schema.get("additionalProperties") {
                self.visit(schema, value, &at, depth, problems);
            }
        }
    }

    /// The keywords that hold other schemas for the same value.
    fn visit_combined(
        &self,
        schema: &Map<String, Value>,
        value: &Value,
        at: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        let place = if at.is_empty() { "the answer" } else { at };
        let branches = |name: &str| schema.get(name).and_then(Value::as_array);
        if let Some(target) = schema.get("$ref").and_then(Value::as_str)
            && let Some(target) = resolve(&self.root, target)
        {
            self.visit(target, value, at, depth, problems);
        }
        for part in branches("allOf").into_iter().flatten() {
            self.visit(part, value, at, depth, problems);
        }
        for (name, exactly) in [("anyOf", false), ("oneOf", true)] {
            let Some(branches) = branches(name) else {
                continue;
            };
            let matching = branches
                .iter()
                .filter(|branch| self.matches(branch, value, depth))
                .count();
            if matching == 0 {
                // One branch fits best when it is the only one of its type.
                let mut typed = branches.iter().filter(|branch| {
                    branch
                        .get("type")
                        .is_some_and(|kind| names(kind).any(|name| is_type(value, name)))
                });
                if let (Some(only), None) = (typed.next(), typed.next()) {
                    self.visit(only, value, at, depth, problems);
                } else {
                    problems.push(format!("{place} matches no choice of `{name}`"));
                }
            } else if exactly && matching > 1 {
                problems.push(format!("{place} matches more than one choice of `oneOf`"));
            }
        }
        if let Some(refused) = schema.get("not")
            && self.matches(refused, value, depth)
        {
            problems.push(format!("{place} is what `not` rules out"));
        }
        if let Some(condition) = schema.get("if") {
            let branch = if self.matches(condition, value, depth) {
                "then"
            } else {
                "else"
            };
            if let Some(branch) = schema.get(branch) {
                self.visit(branch, value, at, depth, problems);
            }
        }
    }

    fn found(&self, pattern: &str, text: &str) -> bool {
        self.patterns
            .get(pattern)
            .is_none_or(|pattern| pattern.is_match(text))
    }
}

/// Takes the code fence off an answer that is nothing but one.
fn unfenced(text: &str) -> &str {
    text.strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .and_then(|rest| rest.split_once('\n'))
        .filter(|(language, _)| !language.contains(['{', '[', '"']))
        .map_or(text, |(_, body)| body.trim())
}

/// Checks that every keyword of a schema can be checked, and compiles patterns.
fn prepare(
    schema: &Value,
    root: &Value,
    at: &str,
    depth: usize,
    patterns: &mut BTreeMap<String, Regex>,
) -> std::result::Result<(), String> {
    let schema = match schema {
        Value::Bool(_) => return Ok(()),
        Value::Object(schema) if depth < MAX_DEPTH => schema,
        Value::Object(_) => return Err(format!("{at} is nested too deeply")),
        _ => return Err(format!("{at} is not a schema")),
    };
    let depth = depth.saturating_add(1);
    let mut compile = |pattern: &str, at: &str| match Regex::new(pattern) {
        Ok(compiled) => {
            patterns.insert(pattern.to_owned(), compiled);
            Ok(())
        }
        Err(_) => Err(format!("the pattern at {at} is not supported")),
    };
    // Where other schemas are, by keyword.
    let mut inner: Vec<(&Value, String)> = Vec::new();
    for (keyword, value) in schema {
        let at = format!("{at}/{keyword}");
        let is_text = |value: &Value| value.is_string();
        let sound = match keyword.as_str() {
            "$defs" | "definitions" | "properties" | "patternProperties" => {
                for (name, schema) in value.as_object().into_iter().flatten() {
                    if keyword == "patternProperties" {
                        compile(name, &at)?;
                    }
                    inner.push((schema, format!("{at}/{name}")));
                }
                value.is_object()
            }
            "items"
            | "additionalProperties"
            | "propertyNames"
            | "contains"
            | "not"
            | "if"
            | "then"
            | "else" => {
                inner.push((value, at.clone()));
                !value.is_array()
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                for (index, schema) in value.as_array().into_iter().flatten().enumerate() {
                    inner.push((schema, format!("{at}/{index}")));
                }
                value.is_array()
            }
            "type" => {
                names(value).next().is_some()
                    && names(value).all(|name| {
                        matches!(
                            name,
                            "object"
                                | "array"
                                | "string"
                                | "number"
                                | "integer"
                                | "boolean"
                                | "null"
                        )
                    })
            }
            "enum" => value.is_array(),
            "required" => value.as_array().is_some_and(|all| all.iter().all(is_text)),
            "dependentRequired" => value.is_object(),
            "pattern" => {
                if let Some(pattern) = value.as_str() {
                    compile(pattern, &at)?;
                }
                value.is_string()
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                value.is_number()
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" => value.is_u64(),
            "uniqueItems" => value.is_boolean(),
            "$ref" => {
                let known = value.as_str().is_some_and(|to| resolve(root, to).is_some());
                if !known {
                    return Err(format!("{at} names nothing in this file"));
                }
                true
            }
            "const" => true,
            // Assertions of the standard this check does not make.
            "$anchor"
            | "$dynamicRef"
            | "$dynamicAnchor"
            | "$recursiveRef"
            | "additionalItems"
            | "dependencies"
            | "dependentSchemas"
            | "minContains"
            | "maxContains"
            | "unevaluatedItems"
            | "unevaluatedProperties" => {
                return Err(format!("{at} is not supported"));
            }
            // The rest restricts nothing, whether the standard names it or not.
            _ => {
                debug_assert!(ANNOTATIONS.contains(&keyword.as_str()) || !keyword.is_empty());
                true
            }
        };
        if !sound {
            return Err(format!("{at} has a value that is not supported"));
        }
    }
    inner
        .into_iter()
        .try_for_each(|(schema, at)| prepare(schema, root, &at, depth, patterns))
}

/// The part of the schema a local reference names.
fn resolve<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    root.pointer(reference.strip_prefix('#')?)
}

/// One name, or the names of a list.
fn names(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .map_or(std::slice::from_ref(value), Vec::as_slice)
        .iter()
        .filter_map(Value::as_str)
}

fn is_type(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

/// Equality as JSON Schema has it, where `1` and `1.0` are one number.
fn same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a == b || a.as_f64() == b.as_f64(),
        _ => left == right,
    }
}

fn number_problem(schema: &Map<String, Value>, number: f64) -> Option<String> {
    let bound = |name: &str| schema.get(name).and_then(Value::as_f64);
    if let Some(least) = bound("minimum").filter(|least| number < *least) {
        return Some(format!("must be at least {least}"));
    }
    if let Some(most) = bound("maximum").filter(|most| number > *most) {
        return Some(format!("must be at most {most}"));
    }
    if let Some(least) = bound("exclusiveMinimum").filter(|least| number <= *least) {
        return Some(format!("must be more than {least}"));
    }
    if let Some(most) = bound("exclusiveMaximum").filter(|most| number >= *most) {
        return Some(format!("must be less than {most}"));
    }
    bound("multipleOf")
        .filter(|step| {
            let times = number / step;
            (times - times.round()).abs() > 1e-9
        })
        .map(|step| format!("must be a multiple of {step}"))
}

/// Checks a count against `min<what>` and `max<what>`.
fn size_problem(
    schema: &Map<String, Value>,
    what: &str,
    count: usize,
    unit: &str,
) -> Option<String> {
    let count = u64::try_from(count).unwrap_or(u64::MAX);
    let bound = |side: &str| schema.get(&format!("{side}{what}")).and_then(Value::as_u64);
    if let Some(least) = bound("min").filter(|least| count < *least) {
        return Some(format!("must have at least {least} {unit}"));
    }
    bound("max")
        .filter(|most| count > *most)
        .map(|most| format!("must have at most {most} {unit}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn problems(schema: Value, answer: &str) -> Vec<String> {
        OutputSchema::new(schema)
            .expect("schema")
            .check(answer)
            .err()
            .unwrap_or_default()
    }

    #[test]
    fn each_keyword_is_checked() {
        // (schema, an answer that matches, one that does not)
        let table = [
            (json!({"type": "integer"}), "2.0", "2.5"),
            (json!({"type": ["string", "null"]}), "null", "1"),
            (json!({"enum": ["a", 1]}), "1.0", "\"b\""),
            (json!({"const": {"a": 1}}), r#"{"a":1}"#, r#"{"a":2}"#),
            (json!({"minimum": 1, "exclusiveMaximum": 3}), "1", "3"),
            (json!({"multipleOf": 0.1}), "0.3", "0.35"),
            (json!({"minLength": 2, "maxLength": 3}), "\"éé\"", "\"é\""),
            (json!({"pattern": "^a+$"}), "\"aa\"", "\"ab\""),
            (json!({"minItems": 1, "maxItems": 2}), "[1]", "[]"),
            (json!({"uniqueItems": true}), "[1,2]", "[1,1.0]"),
            (json!({"items": {"type": "string"}}), r#"["a"]"#, "[1]"),
            (
                json!({"prefixItems": [{"type": "string"}], "items": false}),
                r#"["a"]"#,
                r#"["a",1]"#,
            ),
            (json!({"contains": {"const": 1}}), "[2,1]", "[2]"),
            (json!({"required": ["a"]}), r#"{"a":1}"#, "{}"),
            (
                json!({"properties": {"a": {"type": "null"}}}),
                r#"{"a":null}"#,
                r#"{"a":1}"#,
            ),
            (
                json!({"properties": {"a": true}, "additionalProperties": false}),
                r#"{"a":1}"#,
                r#"{"b":1}"#,
            ),
            (
                json!({"patternProperties": {"^x": {"type": "integer"}}}),
                r#"{"x1":1}"#,
                r#"{"x1":"a"}"#,
            ),
            (
                json!({"propertyNames": {"maxLength": 1}}),
                r#"{"a":1}"#,
                r#"{"ab":1}"#,
            ),
            (json!({"minProperties": 1}), r#"{"a":1}"#, "{}"),
            (
                json!({"dependentRequired": {"a": ["b"]}}),
                r#"{"b":1}"#,
                r#"{"a":1}"#,
            ),
            (
                json!({"anyOf": [{"type": "null"}, {"minimum": 5}]}),
                "6",
                "1",
            ),
            (
                json!({"oneOf": [{"type": "integer"}, {"minimum": 5}]}),
                "1",
                "6",
            ),
            (json!({"allOf": [{"minimum": 1}, {"maximum": 2}]}), "2", "3"),
            (json!({"not": {"type": "string"}}), "1", "\"a\""),
            (
                json!({"if": {"minimum": 5}, "then": {"multipleOf": 2}, "else": {"const": 1}}),
                "6",
                "7",
            ),
            (
                json!({"$ref": "#/$defs/n", "$defs": {"n": {"type": "null"}}}),
                "null",
                "1",
            ),
            (
                json!({"properties": {"next": {"$ref": "#"}, "v": {"type": "integer"}}, "required": ["v"]}),
                r#"{"v":1,"next":{"v":2}}"#,
                r#"{"v":1,"next":{}}"#,
            ),
        ];
        for (schema, good, bad) in table {
            assert_eq!(problems(schema.clone(), good), [""; 0], "{schema} {good}");
            assert!(!problems(schema.clone(), bad).is_empty(), "{schema} {bad}");
        }
    }

    #[test]
    fn a_problem_names_its_place() {
        let schema = json!({
            "type": "object",
            "properties": {"findings": {"type": "array", "items": {
                "type": "object",
                "properties": {"line": {"type": "integer"}, "file": {"type": "string"}},
                "required": ["file", "line"],
            }}},
        });
        assert_eq!(
            problems(schema, r#"{"findings":[{"line":"3"}]}"#),
            [
                "/findings/0/file is missing",
                "/findings/0/line must be integer"
            ]
        );
        // A choice of one type says what is wrong inside it.
        let choice = json!({"anyOf": [
            {"type": "null"},
            {"type": "object", "properties": {"a": {"type": "integer"}}},
        ]});
        assert_eq!(problems(choice, r#"{"a":"x"}"#), ["/a must be integer"]);
    }

    #[test]
    fn a_fence_is_taken_off_and_prose_is_not() {
        let schema = OutputSchema::new(json!({"type": "object"})).expect("schema");
        for answer in ["{}", "```json\n{}\n```", "```\n{}\n```\n", " {} \n"] {
            assert_eq!(schema.check(answer).expect(answer).0, "{}");
        }
        for answer in ["", "Here it is: {}", "{} done", "```json\n{}\n```\nDone."] {
            assert!(schema.check(answer).is_err(), "{answer}");
        }
    }

    #[test]
    fn what_cannot_be_checked_is_refused_before_the_run() {
        for (schema, says) in [
            (json!([]), "# is not a schema"),
            (
                json!({"unevaluatedProperties": false}),
                "#/unevaluatedProperties",
            ),
            (
                json!({"$ref": "https://example.com/s.json"}),
                "names nothing",
            ),
            (json!({"$ref": "#/$defs/none"}), "names nothing"),
            (json!({"pattern": "(?=a)"}), "pattern at #/pattern"),
            (json!({"items": [{"type": "string"}]}), "#/items"),
            (
                json!({"properties": {"a": {"type": "text"}}}),
                "#/properties/a/type",
            ),
            (json!({"exclusiveMinimum": true}), "#/exclusiveMinimum"),
        ] {
            let error = OutputSchema::new(schema).expect_err(says);
            assert!(error.contains(says), "{error}");
        }
        // It refers to itself and nothing else: checking it has to end.
        let endless = OutputSchema::new(json!({"$ref": "#"})).expect("schema");
        assert!(endless.check("1").is_err());
    }
}
