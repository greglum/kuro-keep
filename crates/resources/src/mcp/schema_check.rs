//! A bounded check of tool arguments against the pinned `inputSchema` of an upstream tool, made
//! before anything is sent. It covers the JSON Schema keywords tools use to shape their input:
//! `type`, `required`, `properties`, `additionalProperties`, `enum`, `const`, `minLength`,
//! `maxLength`, `minimum`, `maximum`, `items`, `minItems` and `maxItems`. A schema with any other
//! keyword that asserts something is refused whole (`validate`), so nothing it says is skipped.
//! Numbers compare exactly as written (`decimal`). Every part of the arguments counts toward the
//! depth and size caps, also where the schema allows anything.

mod decimal;
#[cfg(test)]
mod tests;
mod validate;

use serde_json::{Map, Value};

use decimal::{Dec, same};
pub(crate) use validate::validate_schema;
use validate::{count, number, type_names};

const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 20_000;

/// `Err` names the first failing place as a JSON pointer, with a fixed reason.
pub(crate) fn check(schema: &Value, args: &Value) -> Result<(), String> {
    validate_schema(schema).map_err(|why| format!("the tool schema cannot be checked ({why})"))?;
    let mut budget = MAX_NODES;
    measure(args, 0, &mut budget)?;
    walk(schema, args, "")
}

/// Count every node of the arguments, whatever the schema says about them.
fn measure(v: &Value, depth: usize, budget: &mut usize) -> Result<(), String> {
    match budget.checked_sub(1) {
        Some(left) if depth <= MAX_DEPTH => *budget = left,
        _ => return Err("arguments: too deeply nested or too large to check".into()),
    }
    match v {
        Value::Array(items) => items.iter().try_for_each(|x| measure(x, depth + 1, budget)),
        Value::Object(fields) => fields.values().try_for_each(|x| measure(x, depth + 1, budget)),
        _ => Ok(()),
    }
}

fn walk(schema: &Value, v: &Value, at: &str) -> Result<(), String> {
    let fail = |why: &str| Err(format!("arguments{at}: {why}"));
    let s = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return fail("not allowed"),
        Value::Object(s) => s,
        _ => return fail("the tool schema is malformed"),
    };
    if let Some(t) = s.get("type") {
        let Some(names) = type_names(t) else {
            return fail("the tool schema is malformed");
        };
        if !names.iter().any(|n| is_type(v, n)) {
            return fail(&format!("must be {}", names.join(" or ")));
        }
    }
    if let Some(e) = s.get("enum") {
        let Value::Array(options) = e else {
            return fail("the tool schema is malformed");
        };
        if !options.iter().any(|o| same(o, v)) {
            return fail("must be one of the allowed values");
        }
    }
    if s.get("const").is_some_and(|c| !same(c, v)) {
        return fail("must be the fixed value");
    }
    let checked = match v {
        Value::String(text) => {
            let n = Dec::count(text.chars().count());
            lengths(s, ("minLength", "maxLength"), &n, ("too short", "too long"))
        }
        Value::Number(num) => match Dec::of(num) {
            Some(n) => bound(s, "minimum", number, |m| n >= *m, "too small")
                .and_then(|()| bound(s, "maximum", number, |m| n <= *m, "too large")),
            None => Err("not a number that can be checked".into()),
        },
        Value::Array(items) => {
            let n = Dec::count(items.len());
            // Items report their own place, so only the counts take this one.
            lengths(
                s,
                ("minItems", "maxItems"),
                &n,
                ("too few items", "too many items"),
            )
            .and_then(|()| match s.get("items") {
                None => Ok(()),
                Some(item) => items
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, x)| walk(item, x, &format!("{at}/{i}"))),
            })
        }
        Value::Object(fields) => object(s, fields, at),
        Value::Null | Value::Bool(_) => Ok(()),
    };
    checked.map_err(|why| match why.starts_with("arguments") {
        true => why,
        false => format!("arguments{at}: {why}"),
    })
}

fn object(s: &Map<String, Value>, fields: &Map<String, Value>, at: &str) -> Result<(), String> {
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
            Some(p) => walk(p, x, &here)?,
            None => match extra {
                Value::Bool(false) => return Err(format!("arguments{here}: not an allowed field")),
                other => walk(other, x, &here)?,
            },
        }
    }
    Ok(())
}

/// A lower and an upper count, for a length or a number of items.
fn lengths(s: &Map<String, Value>, keys: (&str, &str), n: &Dec, why: (&str, &str)) -> Result<(), String> {
    bound(s, keys.0, count, |m| n >= m, why.0).and_then(|()| bound(s, keys.1, count, |m| n <= m, why.1))
}

/// Check one keyword, if the schema has it, read with `read`.
fn bound(
    s: &Map<String, Value>,
    key: &str,
    read: fn(&Value) -> Option<Dec>,
    ok: impl Fn(&Dec) -> bool,
    why: &str,
) -> Result<(), String> {
    match s.get(key).map(read) {
        None => Ok(()),
        Some(Some(m)) if ok(&m) => Ok(()),
        Some(Some(_)) => Err(why.into()),
        Some(None) => Err("the tool schema is malformed".into()),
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
        ("integer", Value::Number(n)) => Dec::of(n).is_some_and(|d| d.is_integer()),
        _ => false,
    }
}

/// A JSON pointer token (RFC 6901).
fn escape(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}
