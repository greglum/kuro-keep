//! The JSON Schema subset a decision resource may store, checked when the revision is saved,
//! and the validator that holds a model's answer to it.
//!
//! Every node is an object with a single `type` (`object`, `array`, `string`, `number`,
//! `integer`, `boolean` or `null`) and only these keywords: `properties`, `required` and
//! `additionalProperties: false` (objects), `items` (arrays), `maxLength` (strings), `minimum` and
//! `maximum` (numbers), `enum` (any type; each member must match the type) and `description`.
//! Anything else is refused on save, so a stored schema never means more than the validator
//! checks.

use serde_json::{Map, Value};

/// Largest stored schema, serialized.
pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;
pub(super) const MAX_DEPTH: usize = 8;
pub(super) const MAX_PROPERTIES: usize = 64;
pub(super) const MAX_ENUM: usize = 64;
pub(super) const MAX_DESCRIPTION: usize = 500;

pub(super) const TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// Check a schema on save. The error is a short operator-facing message.
pub fn check(schema: &Value) -> Result<(), String> {
    let size = serde_json::to_vec(schema).map_or(usize::MAX, |b| b.len());
    if size > MAX_SCHEMA_BYTES {
        return Err(format!("schema must be at most {MAX_SCHEMA_BYTES} bytes"));
    }
    node(schema, 0, "schema")
}

fn node(v: &Value, depth: usize, at: &str) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("{at}: schema nests deeper than {MAX_DEPTH} levels"));
    }
    let m = v.as_object().ok_or_else(|| format!("{at} must be an object"))?;
    let ty = m
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| TYPES.contains(t))
        .ok_or_else(|| format!("{at}.type must be one of {}", TYPES.join(", ")))?;
    for key in m.keys() {
        let allowed = match key.as_str() {
            "type" | "enum" | "description" => true,
            "properties" | "required" | "additionalProperties" => ty == "object",
            "items" => ty == "array",
            "maxLength" => ty == "string",
            "minimum" | "maximum" => matches!(ty, "number" | "integer"),
            _ => false,
        };
        if !allowed {
            return Err(format!("{at}: keyword {key:?} is not supported for type {ty}"));
        }
    }
    if let Some(d) = m.get("description")
        && d.as_str().is_none_or(|d| d.chars().count() > MAX_DESCRIPTION)
    {
        return Err(format!(
            "{at}.description must be a string of at most {MAX_DESCRIPTION} characters"
        ));
    }
    if let Some(e) = m.get("enum") {
        let items = e
            .as_array()
            .filter(|a| (1..=MAX_ENUM).contains(&a.len()))
            .ok_or_else(|| format!("{at}.enum must list 1-{MAX_ENUM} values"))?;
        if items.iter().any(|i| !type_matches(ty, i)) {
            return Err(format!("{at}.enum values must be of type {ty}"));
        }
    }
    match ty {
        "object" => object(m, depth, at),
        "array" => match m.get("items") {
            Some(items) => node(items, depth + 1, &format!("{at}.items")),
            None => Ok(()),
        },
        "string" => match m.get("maxLength") {
            Some(n) if n.as_u64().is_none() => Err(format!("{at}.maxLength must be a whole number")),
            _ => Ok(()),
        },
        "number" | "integer" => {
            let bound = |k: &str| match m.get(k) {
                None => Ok(None),
                Some(n) => n
                    .as_f64()
                    .map(Some)
                    .ok_or_else(|| format!("{at}.{k} must be a number")),
            };
            match (bound("minimum")?, bound("maximum")?) {
                (Some(lo), Some(hi)) if lo > hi => Err(format!("{at}.minimum is above its maximum")),
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

fn object(m: &Map<String, Value>, depth: usize, at: &str) -> Result<(), String> {
    let empty = Map::new();
    let props = match m.get("properties") {
        None => &empty,
        Some(p) => p
            .as_object()
            .ok_or_else(|| format!("{at}.properties must be an object"))?,
    };
    if props.len() > MAX_PROPERTIES {
        return Err(format!("{at} declares more than {MAX_PROPERTIES} properties"));
    }
    for (name, sub) in props {
        node(sub, depth + 1, &format!("{at}.properties.{name}"))?;
    }
    if let Some(r) = m.get("required") {
        let names = r
            .as_array()
            .ok_or_else(|| format!("{at}.required must be a list of property names"))?;
        let mut seen = std::collections::HashSet::new();
        for n in names {
            match n.as_str() {
                Some(s) if props.contains_key(s) && seen.insert(s) => {}
                _ => {
                    return Err(format!(
                        "{at}.required must name each declared property at most once"
                    ));
                }
            }
        }
    }
    match m.get("additionalProperties") {
        None | Some(Value::Bool(false)) => Ok(()),
        Some(_) => Err(format!("{at}.additionalProperties may only be false")),
    }
}

fn type_matches(ty: &str, v: &Value) -> bool {
    match ty {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        _ => false,
    }
}

/// JSON equality with numbers compared by value, so an answer of `1.0` matches an enum member
/// `1` (and the reverse).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        // Integers compare exactly: two distinct large integers can share one f64.
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64(), x.as_u64(), y.as_u64()) {
            (Some(p), Some(q), ..) => p == q,
            (.., Some(p), Some(q)) => p == q,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, p)| y.get(k).is_some_and(|q| same(p, q)))
        }
        _ => a == b,
    }
}

/// Whether `v` matches a schema that passed `check`.
pub fn valid(schema: &Value, v: &Value) -> bool {
    let ty = schema["type"].as_str().unwrap_or_default();
    if !type_matches(ty, v) {
        return false;
    }
    if let Some(e) = schema["enum"].as_array()
        && !e.iter().any(|member| same(member, v))
    {
        return false;
    }
    match v {
        Value::String(s) => schema["maxLength"]
            .as_u64()
            .is_none_or(|n| s.chars().count() as u64 <= n),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            schema["minimum"].as_f64().is_none_or(|lo| f >= lo)
                && schema["maximum"].as_f64().is_none_or(|hi| f <= hi)
        }
        Value::Array(items) => match schema.get("items") {
            Some(s) => items.iter().all(|i| valid(s, i)),
            None => true,
        },
        Value::Object(m) => {
            let props = schema["properties"].as_object();
            let required = schema["required"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let closed = schema["additionalProperties"] == Value::Bool(false);
            required
                .iter()
                .filter_map(Value::as_str)
                .all(|r| m.contains_key(r))
                && m.iter().all(|(k, val)| match props.and_then(|p| p.get(k)) {
                    Some(s) => valid(s, val),
                    None => !closed,
                })
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn person() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "maxLength": 5 },
                "age": { "type": "integer", "minimum": 0, "maximum": 150 },
                "tags": { "type": "array", "items": { "type": "string", "enum": ["a", "b"] } },
                "note": { "type": "null" },
            },
            "required": ["name", "age"],
            "additionalProperties": false,
        })
    }

    #[test]
    fn check_accepts_the_subset_and_refuses_the_rest() {
        assert_eq!(check(&person()), Ok(()));
        for bad in [
            json!({ "properties": {} }),
            json!({ "type": ["string", "null"] }),
            json!({ "type": "string", "pattern": "x" }),
            json!({ "type": "string", "minimum": 1 }),
            json!({ "type": "object", "additionalProperties": true }),
            json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["b"] }),
            json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a", "a"] }),
            json!({ "type": "integer", "enum": [1.5] }),
            json!({ "type": "string", "enum": [] }),
            json!({ "type": "number", "minimum": 2, "maximum": 1 }),
            json!({ "type": "string", "maxLength": -1 }),
            json!({ "type": "array", "items": { "type": "string", "$ref": "#" } }),
        ] {
            assert!(check(&bad).is_err(), "{bad}");
        }
        let mut deep = json!({ "type": "string" });
        for _ in 0..=MAX_DEPTH {
            deep = json!({ "type": "array", "items": deep });
        }
        assert!(check(&deep).is_err(), "too deep");
        let big =
            json!({ "type": "string", "description": "x".repeat(400), "enum": vec!["y".repeat(300); 60] });
        assert!(check(&big).is_err(), "too large");
    }

    #[test]
    fn valid_holds_answers_to_the_schema() {
        let s = person();
        assert!(valid(&s, &json!({ "name": "Ann", "age": 30 })));
        assert!(valid(
            &s,
            &json!({ "name": "Ann", "age": 30.0, "tags": ["a"], "note": null })
        ));
        for bad in [
            json!({ "name": "Ann" }),
            json!({ "name": "Annabel", "age": 1 }),
            json!({ "name": "Ann", "age": -1 }),
            json!({ "name": "Ann", "age": 1.5 }),
            json!({ "name": "Ann", "age": 1, "tags": ["c"] }),
            json!({ "name": "Ann", "age": 1, "extra": true }),
            json!({ "name": 1, "age": 1 }),
            json!([]),
        ] {
            assert!(!valid(&s, &bad), "{bad}");
        }
        let open = json!({ "type": "object", "properties": { "a": { "type": "boolean" } } });
        assert!(
            valid(&open, &json!({ "b": 1 })),
            "undeclared keys pass an open object"
        );
        assert!(!valid(&open, &json!({ "a": "yes" })));
        // 2^53 + 1 and 2^53 are one f64; enum members still compare exactly.
        let big = json!({ "type": "integer", "enum": [9_007_199_254_740_993_i64] });
        assert!(!valid(&big, &json!(9_007_199_254_740_992_i64)));
        assert!(valid(&big, &json!(9_007_199_254_740_993_i64)));
    }

    #[test]
    fn numeric_enum_members_match_by_value() {
        let int = json!({ "type": "integer", "enum": [1, 2] });
        assert!(valid(&int, &json!(1.0)));
        assert!(!valid(&int, &json!(3)));
        let num = json!({ "type": "number", "enum": [1.0, 2.5] });
        assert!(valid(&num, &json!(1)));
        assert!(valid(&num, &json!(2.5)));
        let arr = json!({ "type": "array", "enum": [[1, 2]] });
        assert!(valid(&arr, &json!([1.0, 2])));
    }
}
