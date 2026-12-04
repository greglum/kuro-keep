//! A bounded check of tool arguments against the pinned `inputSchema` of an upstream tool, made
//! before anything is sent. It covers the JSON Schema keywords tools use to shape their input:
//! `type`, `required`, `properties`, `additionalProperties`, `enum`, `const`, `minLength`,
//! `maxLength`, `minimum`, `maximum`, `items`, `minItems` and `maxItems`. Other keywords are not
//! checked here; the upstream still checks its own input. Depth and work are capped, and a schema
//! that is itself malformed (a keyword of the wrong type) refuses the call.

use serde_json::{Map, Value};

const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 20_000;

/// `Err` names the first failing place as a JSON pointer, with a fixed reason.
pub(crate) fn check(schema: &Value, args: &Value) -> Result<(), String> {
    let mut budget = MAX_NODES;
    walk(schema, args, "", 0, &mut budget)
}

fn walk(schema: &Value, v: &Value, at: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    let fail = |why: &str| Err(format!("arguments{at}: {why}"));
    *budget = budget.saturating_sub(1);
    if depth > MAX_DEPTH || *budget == 0 {
        return fail("too deeply nested or too large to check");
    }
    let s = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return fail("not allowed"),
        Value::Object(s) => s,
        _ => return fail("the tool schema is malformed"),
    };
    if let Some(t) = s.get("type") {
        let names: Vec<&str> = match t {
            Value::String(n) => vec![n.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => return fail("the tool schema is malformed"),
        };
        if !names.iter().any(|n| is_type(v, n)) {
            return fail(&format!("must be {}", names.join(" or ")));
        }
    }
    if let Some(e) = s.get("enum") {
        let Value::Array(options) = e else {
            return fail("the tool schema is malformed");
        };
        if !options.contains(v) {
            return fail("must be one of the allowed values");
        }
    }
    if s.get("const").is_some_and(|c| c != v) {
        return fail("must be the fixed value");
    }
    let checked = match v {
        Value::String(text) => {
            let n = text.chars().count() as f64;
            bound(s, "minLength", |m| n >= m, "too short")
                .and_then(|()| bound(s, "maxLength", |m| n <= m, "too long"))
        }
        Value::Number(num) => {
            let n = num.as_f64().unwrap_or(f64::NAN);
            bound(s, "minimum", |m| n >= m, "too small")
                .and_then(|()| bound(s, "maximum", |m| n <= m, "too large"))
        }
        Value::Array(items) => {
            let n = items.len() as f64;
            // Items report their own place, so only the counts take this one.
            bound(s, "minItems", |m| n >= m, "too few items")
                .and_then(|()| bound(s, "maxItems", |m| n <= m, "too many items"))
                .and_then(|()| match s.get("items") {
                    None => Ok(()),
                    Some(item) => items
                        .iter()
                        .enumerate()
                        .try_for_each(|(i, x)| walk(item, x, &format!("{at}/{i}"), depth + 1, budget)),
                })
        }
        Value::Object(fields) => object(s, fields, at, depth, budget),
        Value::Null | Value::Bool(_) => Ok(()),
    };
    checked.map_err(|why| match why.starts_with("arguments") {
        true => why,
        false => format!("arguments{at}: {why}"),
    })
}

fn object(
    s: &Map<String, Value>,
    fields: &Map<String, Value>,
    at: &str,
    depth: usize,
    budget: &mut usize,
) -> Result<(), String> {
    let empty = Map::new();
    let props = match s.get("properties") {
        None => &empty,
        Some(Value::Object(p)) => p,
        Some(_) => return Err("the tool schema is malformed".into()),
    };
    match s.get("required") {
        None => {}
        Some(Value::Array(names)) => {
            for name in names {
                let name = name.as_str().ok_or("the tool schema is malformed")?;
                if !fields.contains_key(name) {
                    return Err(format!("arguments{at}/{}: required", escape(name)));
                }
            }
        }
        Some(_) => return Err("the tool schema is malformed".into()),
    }
    let extra = s.get("additionalProperties").unwrap_or(&Value::Bool(true));
    for (k, x) in fields {
        let here = format!("{at}/{}", escape(k));
        match props.get(k) {
            Some(p) => walk(p, x, &here, depth + 1, budget)?,
            None => match extra {
                Value::Bool(false) => return Err(format!("arguments{here}: not an allowed field")),
                other => walk(other, x, &here, depth + 1, budget)?,
            },
        }
    }
    Ok(())
}

/// Check one numeric keyword, if the schema has it.
fn bound(s: &Map<String, Value>, key: &str, ok: impl Fn(f64) -> bool, why: &str) -> Result<(), String> {
    match s.get(key) {
        None => Ok(()),
        Some(Value::Number(m)) if m.as_f64().is_some_and(&ok) => Ok(()),
        Some(Value::Number(_)) => Err(why.into()),
        Some(_) => Err("the tool schema is malformed".into()),
    }
}

fn is_type(v: &Value, name: &str) -> bool {
    match (name, v) {
        ("object", Value::Object(_))
        | ("array", Value::Array(_))
        | ("string", Value::String(_))
        | ("boolean", Value::Bool(_))
        | ("null", Value::Null)
        | ("number", Value::Number(_)) => true,
        ("integer", Value::Number(n)) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

/// A JSON pointer token (RFC 6901).
fn escape(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::check;

    #[test]
    fn arguments_are_checked_against_the_pinned_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "minLength": 1, "maxLength": 4 },
                "n": { "type": "integer", "minimum": 1, "maximum": 3 },
                "mode": { "enum": ["a", "b"] },
                "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 2 },
            },
            "required": ["text"],
            "additionalProperties": false,
        });
        for (args, want) in [
            (json!({ "text": "ok", "n": 2, "mode": "a", "tags": ["x"] }), None),
            (json!({}), Some("arguments/text: required")),
            (json!({ "text": "" }), Some("arguments/text: too short")),
            (json!({ "text": "toolong" }), Some("arguments/text: too long")),
            (json!({ "text": 1 }), Some("arguments/text: must be string")),
            (
                json!({ "text": "a", "n": 1.5 }),
                Some("arguments/n: must be integer"),
            ),
            (json!({ "text": "a", "n": 9 }), Some("arguments/n: too large")),
            (
                json!({ "text": "a", "mode": "c" }),
                Some("arguments/mode: must be one of the allowed values"),
            ),
            (
                json!({ "text": "a", "tags": [1] }),
                Some("arguments/tags/0: must be string"),
            ),
            (
                json!({ "text": "a", "tags": ["1", "2", "3"] }),
                Some("arguments/tags: too many items"),
            ),
            (
                json!({ "text": "a", "x/y": 1 }),
                Some("arguments/x~1y: not an allowed field"),
            ),
        ] {
            assert_eq!(check(&schema, &args).err().as_deref(), want, "{args}");
        }
        let deep = (0..40).fold(json!({}), |v, _| json!({ "a": v }));
        let nested = (0..40).fold(json!({}), |s, _| json!({ "properties": { "a": s } }));
        assert!(check(&nested, &deep).is_err(), "depth is capped");
        assert!(
            check(&json!({ "maxLength": "4" }), &json!("x")).is_err(),
            "malformed schema refuses"
        );
    }
}
