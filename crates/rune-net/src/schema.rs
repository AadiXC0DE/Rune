//! Tool schemas rewritten into the JSON Schema subset an endpoint accepts.

use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::compat::SchemaRules;

/// Nesting past which a schema is left as it is.
const MAX_DEPTH: usize = 64;

/// Rewrites `schema` for `rules`, then for strict mode when `strict`; a schema
/// that needs no change is returned borrowed.
#[must_use]
pub fn sanitize(schema: &Value, rules: SchemaRules, strict: bool) -> Cow<'_, Value> {
    if rules == SchemaRules::Plain && !strict {
        return Cow::Borrowed(schema);
    }
    let mut owned = schema.clone();
    walk(&mut owned, rules, strict, 0);
    if owned == *schema {
        Cow::Borrowed(schema)
    } else {
        Cow::Owned(owned)
    }
}

/// String formats every provider that enforces a schema accepts.
const ENFORCED_FORMATS: &[&str] = &["date-time", "date", "time"];

/// Most parts of a schema looked at, so one that names the same definition over
/// and over cannot grow without end.
const MAX_ENFORCED_PARTS: usize = 2_000;

/// Reduces an answer's schema to what the providers that enforce one accept.
///
/// Each provider refuses a request over a keyword it does not enforce, and
/// each leaves out different ones. A keyword only narrows what matches, so one
/// left out here lets a few answers through that the full schema refuses, and
/// the caller checks for those. Objects are closed, which providers require and
/// which still matches the full schema.
///
/// `None` when the shape itself cannot be put this way, such as a map with keys
/// of its own or a type that contains itself.
#[must_use]
pub fn enforceable(schema: &Value) -> Option<Value> {
    Enforced {
        root: schema,
        parts: 0,
    }
    .node(schema, &mut Vec::new())
    .and_then(|mut reduced| {
        for key in ["$defs", "definitions"] {
            let Some(definitions) = schema.get(key).and_then(Value::as_object) else {
                continue;
            };
            let mut kept = Map::new();
            for (name, definition) in definitions {
                // One nothing refers to may be of a shape that has to go.
                if let Some(definition) = (Enforced {
                    root: schema,
                    parts: 0,
                })
                .node(definition, &mut vec![format!("#/{key}/{name}")])
                {
                    kept.insert(name.clone(), definition);
                }
            }
            reduced
                .as_object_mut()?
                .insert(key.to_owned(), Value::Object(kept));
        }
        Some(reduced)
    })
}

/// Whether every object of a reduced schema requires all it lists, which is
/// what the OpenAI dialects ask of a schema they enforce to the letter.
#[must_use]
pub fn requires_everything(schema: &Value) -> bool {
    match schema {
        Value::Object(object) => {
            let listed = object.get("properties").and_then(Value::as_object);
            let required = object.get("required").and_then(Value::as_array);
            listed.is_none_or(|listed| {
                required.is_some_and(|required| required.len() == listed.len())
                    && listed.values().all(requires_everything)
            }) && object
                .iter()
                .filter(|(key, _)| matches!(key.as_str(), "items" | "anyOf"))
                .all(|(_, part)| requires_everything(part))
                && ["$defs", "definitions"].iter().all(|key| {
                    object
                        .get(*key)
                        .and_then(Value::as_object)
                        .is_none_or(|all| all.values().all(requires_everything))
                })
        }
        Value::Array(parts) => parts.iter().all(requires_everything),
        _ => true,
    }
}

struct Enforced<'a> {
    root: &'a Value,
    parts: usize,
}

impl Enforced<'_> {
    /// Reduces one part; `trail` holds the definitions it is inside of.
    fn node(&mut self, schema: &Value, trail: &mut Vec<String>) -> Option<Value> {
        self.parts = self.parts.saturating_add(1);
        if self.parts > MAX_ENFORCED_PARTS || trail.len() > MAX_DEPTH {
            return None;
        }
        let schema = schema.as_object()?;
        let mut out = Map::new();
        for key in ["title", "description"] {
            if let Some(text) = schema.get(key).filter(|text| text.is_string()) {
                out.insert(key.to_owned(), text.clone());
            }
        }
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let named = reference
                .strip_prefix("#/$defs/")
                .or_else(|| reference.strip_prefix("#/definitions/"))?;
            if named.contains('/') || trail.iter().any(|inside| inside == reference) {
                return None;
            }
            let target = self.root.pointer(reference.strip_prefix('#')?)?;
            trail.push(reference.to_owned());
            let sound = self.node(target, trail).is_some();
            trail.pop();
            out.insert("$ref".to_owned(), Value::String(reference.to_owned()));
            return sound.then_some(Value::Object(out));
        }
        let values = schema.get("enum").cloned().or_else(|| {
            schema
                .get("const")
                .map(|only| Value::Array(vec![only.clone()]))
        });
        if let Some(values) = values {
            let plain = |value: &Value| !value.is_object() && !value.is_array();
            if !values.as_array()?.iter().all(plain) {
                return None;
            }
            if let Some(kind) = schema.get("type") {
                out.insert("type".to_owned(), kind.clone());
            }
            out.insert("enum".to_owned(), values);
            return Some(Value::Object(out));
        }
        let kind = match schema.get("type") {
            Some(kind) => kind.clone(),
            None if schema.contains_key("properties") => Value::String("object".to_owned()),
            None if schema.contains_key("items") => Value::String("array".to_owned()),
            None => {
                let choices = schema.get("anyOf").or_else(|| schema.get("oneOf"))?;
                let choices: Option<Vec<Value>> = choices
                    .as_array()?
                    .iter()
                    .map(|choice| self.node(choice, trail))
                    .collect();
                out.insert("anyOf".to_owned(), Value::Array(choices?));
                return Some(Value::Object(out));
            }
        };
        let is = |name: &str| {
            kind == name
                || kind
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == name))
        };
        let (object, array) = (is("object"), is("array"));
        out.insert("type".to_owned(), kind.clone());
        if object {
            let listed = schema
                .get("properties")
                .and_then(Value::as_object)
                .filter(|listed| !listed.is_empty())?;
            if schema.contains_key("patternProperties")
                || schema
                    .get("additionalProperties")
                    .is_some_and(Value::is_object)
            {
                return None;
            }
            let mut properties = Map::new();
            for (name, property) in listed {
                properties.insert(name.clone(), self.node(property, trail)?);
            }
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !required
                .iter()
                .all(|name| name.as_str().is_some_and(|name| listed.contains_key(name)))
            {
                return None;
            }
            out.insert("properties".to_owned(), Value::Object(properties));
            out.insert("required".to_owned(), Value::Array(required));
            out.insert("additionalProperties".to_owned(), Value::Bool(false));
        }
        if array {
            out.insert("items".to_owned(), self.node(schema.get("items")?, trail)?);
            if schema.get("minItems").and_then(Value::as_u64) == Some(1) {
                out.insert("minItems".to_owned(), Value::from(1));
            }
        }
        if let Some(format) = schema
            .get("format")
            .filter(|format| ENFORCED_FORMATS.iter().any(|known| *format == known))
        {
            out.insert("format".to_owned(), format.clone());
        }
        Some(Value::Object(out))
    }
}

fn walk(node: &mut Value, rules: SchemaRules, strict: bool, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Value::Object(object) = node {
        match rules {
            SchemaRules::Gemini => gemini(object),
            SchemaRules::Moonshot => moonshot(object),
            SchemaRules::Plain => {}
        }
    }
    if strict {
        strict_node(node);
    }
    let Value::Object(object) = node else {
        return;
    };
    let next = depth.saturating_add(1);
    for key in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(children)) = object.get_mut(key) {
            for child in children.values_mut() {
                walk(child, rules, strict, next);
            }
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(children)) = object.get_mut(key) {
            for child in children {
                walk(child, rules, strict, next);
            }
        }
    }
    match object.get_mut("items") {
        Some(Value::Array(children)) => {
            for child in children {
                walk(child, rules, strict, next);
            }
        }
        Some(child) => walk(child, rules, strict, next),
        None => {}
    }
    if let Some(child @ Value::Object(_)) = object.get_mut("additionalProperties") {
        walk(child, rules, strict, next);
    }
}

fn gemini(object: &mut Map<String, Value>) {
    if let Some(Value::Array(values)) = object.get_mut("enum")
        && !values.iter().all(Value::is_string)
    {
        for value in values.iter_mut() {
            if !value.is_string() {
                *value = Value::String(value.to_string());
            }
        }
        object.insert("type".to_owned(), Value::String("string".to_owned()));
    }
    if let Some(Value::Array(types)) = object.get("type").cloned() {
        let nullable = types.iter().any(|kind| kind == "null");
        let rest: Vec<Value> = types.into_iter().filter(|kind| kind != "null").collect();
        object.remove("type");
        if nullable {
            object.insert("nullable".to_owned(), Value::Bool(true));
        }
        match rest.as_slice() {
            [] => {}
            [only] => {
                object.insert("type".to_owned(), only.clone());
            }
            several => {
                let any: Vec<Value> = several
                    .iter()
                    .map(|kind| {
                        let mut one = Map::new();
                        one.insert("type".to_owned(), kind.clone());
                        Value::Object(one)
                    })
                    .collect();
                object.insert("anyOf".to_owned(), Value::Array(any));
            }
        }
    }
    if let Some(Value::Array(required)) = object.get("required") {
        let present = |name: &Value| {
            name.as_str().is_some_and(|name| {
                object
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|properties| properties.contains_key(name))
            })
        };
        let kept: Vec<Value> = required
            .iter()
            .filter(|name| present(name))
            .cloned()
            .collect();
        if kept.is_empty() {
            object.remove("required");
        } else if kept.len() != required.len() {
            object.insert("required".to_owned(), Value::Array(kept));
        }
    }
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if kind.as_deref() == Some("array") && !object.contains_key("items") {
        let mut items = Map::new();
        items.insert("type".to_owned(), Value::String("string".to_owned()));
        object.insert("items".to_owned(), Value::Object(items));
    }
    if kind.is_some_and(|kind| kind != "object") {
        for key in ["properties", "required", "additionalProperties"] {
            object.remove(key);
        }
    }
}

fn moonshot(object: &mut Map<String, Value>) {
    if let Some(reference) = object.get("$ref").cloned() {
        object.clear();
        object.insert("$ref".to_owned(), reference);
        return;
    }
    if let Some(Value::Array(items)) = object.get("items") {
        let first = items
            .first()
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        object.insert("items".to_owned(), first);
    }
}

fn strict_node(node: &mut Value) {
    match node {
        Value::Bool(true) => *node = Value::Object(Map::new()),
        Value::Bool(false) => {
            let mut not = Map::new();
            not.insert("not".to_owned(), Value::Object(Map::new()));
            *node = Value::Object(not);
        }
        Value::Object(object) if !object.contains_key("type") => {
            let kind = if object.contains_key("properties") {
                Some("object")
            } else if object.contains_key("items") {
                Some("array")
            } else if object
                .get("enum")
                .and_then(Value::as_array)
                .is_some_and(|values| !values.is_empty() && values.iter().all(Value::is_string))
            {
                Some("string")
            } else {
                None
            };
            if let Some(kind) = kind {
                object.insert("type".to_owned(), Value::String(kind.to_owned()));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_schema_keeps_its_shape_and_loses_what_some_refuse() {
        let full = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "items": {"type": "array", "minItems": 1, "maxItems": 9, "items": {"$ref": "#/$defs/item"}},
                "level": {"const": "high", "x-order": 1},
                "either": {"oneOf": [{"type": "null"}, {"type": "string", "pattern": "^a", "format": "date"}]},
            },
            "required": ["items", "level", "either"],
            "$defs": {
                "item": {"properties": {"line": {"type": ["integer", "null"], "minimum": 1}}, "required": ["line"]},
                "unused": {"type": "object"},
            },
        });
        let reduced = enforceable(&full).expect("a shape providers take");
        assert_eq!(
            reduced,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "items": {"type": "array", "items": {"$ref": "#/$defs/item"}, "minItems": 1},
                    "level": {"enum": ["high"]},
                    "either": {"anyOf": [{"type": "null"}, {"type": "string", "format": "date"}]},
                },
                "required": ["items", "level", "either"],
                "additionalProperties": false,
                "$defs": {"item": {
                    "type": "object",
                    "properties": {"line": {"type": ["integer", "null"]}},
                    "required": ["line"],
                    "additionalProperties": false,
                }},
            })
        );
        assert!(requires_everything(&reduced));
        let mut optional = full;
        optional["$defs"]["item"]["required"] = serde_json::json!([]);
        assert!(!requires_everything(
            &enforceable(&optional).expect("reduced")
        ));
    }

    #[test]
    fn a_shape_no_provider_enforces_is_left_to_the_check() {
        let object = |more: Value| {
            let mut schema = serde_json::json!({"type": "object", "properties": {"a": more}});
            schema["$defs"] = serde_json::json!({
                "tree": {"type": "object", "properties": {"next": {"$ref": "#/$defs/tree"}}},
            });
            schema
        };
        for schema in [
            serde_json::json!({"type": "object"}),
            serde_json::json!({"type": "object", "additionalProperties": {"type": "string"}}),
            object(serde_json::json!({})),
            object(serde_json::json!({"type": "array"})),
            object(serde_json::json!({"$ref": "#"})),
            object(serde_json::json!({"$ref": "#/$defs/tree"})),
            object(serde_json::json!({"enum": [{"a": 1}]})),
        ] {
            assert_eq!(enforceable(&schema), None, "{schema}");
        }
    }
    use serde_json::json;

    fn gemini_of(schema: &Value) -> Value {
        sanitize(schema, SchemaRules::Gemini, false).into_owned()
    }

    #[test]
    fn a_nullable_type_list_becomes_one_nullable_type() {
        assert_eq!(
            gemini_of(&json!({"type": ["string", "null"]})),
            json!({"type": "string", "nullable": true})
        );
    }

    #[test]
    fn several_types_become_any_of() {
        assert_eq!(
            gemini_of(&json!({"type": ["string", "integer"]})),
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
        );
    }

    #[test]
    fn a_number_enum_becomes_strings() {
        assert_eq!(
            gemini_of(&json!({"type": "integer", "enum": [1, 2]})),
            json!({"type": "string", "enum": ["1", "2"]})
        );
    }

    #[test]
    fn required_names_must_be_properties() {
        assert_eq!(
            gemini_of(&json!({"type": "object", "properties": {"a": {}}, "required": ["a", "b"]})),
            json!({"type": "object", "properties": {"a": {}}, "required": ["a"]})
        );
        assert_eq!(
            gemini_of(&json!({"type": "object", "properties": {}, "required": ["b"]})),
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn an_array_without_items_gets_string_items_and_scalars_lose_object_keys() {
        assert_eq!(
            gemini_of(&json!({"type": "array"})),
            json!({"type": "array", "items": {"type": "string"}})
        );
        assert_eq!(
            gemini_of(&json!({"type": "string", "properties": {"x": {}}, "required": ["x"]})),
            json!({"type": "string"})
        );
    }

    #[test]
    fn nested_schemas_are_rewritten() {
        let schema = json!({"type": "object", "properties": {"n": {"type": ["integer", "null"]}}});
        assert_eq!(
            gemini_of(&schema),
            json!({"type": "object", "properties": {"n": {"type": "integer", "nullable": true}}})
        );
    }

    #[test]
    fn a_reference_keeps_only_itself_for_moonshot() {
        let schema = json!({"$ref": "#/$defs/x", "description": "d"});
        assert_eq!(
            sanitize(&schema, SchemaRules::Moonshot, false).into_owned(),
            json!({"$ref": "#/$defs/x"})
        );
    }

    #[test]
    fn an_item_list_keeps_its_first_schema_for_moonshot() {
        let schema = json!({"type": "array", "items": [{"type": "string"}, {"type": "number"}]});
        assert_eq!(
            sanitize(&schema, SchemaRules::Moonshot, false).into_owned(),
            json!({"type": "array", "items": {"type": "string"}})
        );
        assert_eq!(
            sanitize(&json!({"items": []}), SchemaRules::Moonshot, false).into_owned(),
            json!({"items": {}})
        );
    }

    #[test]
    fn strict_mode_replaces_boolean_schemas_and_infers_types() {
        let schema = json!({"properties": {"any": true, "none": false, "pick": {"enum": ["a"]}}});
        assert_eq!(
            sanitize(&schema, SchemaRules::Plain, true).into_owned(),
            json!({"type": "object", "properties": {
                "any": {}, "none": {"not": {}}, "pick": {"type": "string", "enum": ["a"]}
            }})
        );
    }

    #[test]
    fn a_deep_schema_does_not_panic() {
        let mut schema = json!({"type": ["string", "null"]});
        for _ in 0..70 {
            schema = json!({"type": "object", "properties": {"x": schema}});
        }
        let sanitized = gemini_of(&schema);
        assert_eq!(sanitized["type"], "object");
    }

    #[test]
    fn a_schema_that_needs_no_change_is_borrowed() {
        let schema =
            json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]});
        for (rules, strict) in [
            (SchemaRules::Plain, false),
            (SchemaRules::Gemini, false),
            (SchemaRules::Moonshot, false),
            (SchemaRules::Plain, true),
        ] {
            assert!(matches!(sanitize(&schema, rules, strict), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn schema_sanitize_never_panics() {
        let seeds = [
            r#"{"type": "object", "properties": {"path": {"type": "string"}, "lines": {"type": ["integer", "null"], "minimum": 1}}, "required": ["path"]}"#,
            r##"{"type": "object", "$defs": {"item": {"type": "string", "enum": ["a", "b"]}}, "properties": {"items": {"type": "array", "items": {"$ref": "#/$defs/item"}}, "choice": {"anyOf": [{"type": "string"}, {"type": "number"}]}}}"##,
        ];
        let mut garble = rune_testkit::garble::Garble::new("schema_sanitize_never_panics");
        let mut parsed = 0_usize;
        for seed in seeds {
            for variant in garble.variants(seed, 5_000) {
                let Ok(schema) = serde_json::from_str::<Value>(&variant) else {
                    continue;
                };
                parsed += 1;
                for rules in [
                    SchemaRules::Plain,
                    SchemaRules::Gemini,
                    SchemaRules::Moonshot,
                ] {
                    for strict in [false, true] {
                        let _ = sanitize(&schema, rules, strict);
                    }
                }
            }
        }
        assert!(parsed > 500, "only {parsed} variants parsed as JSON");
    }
}
