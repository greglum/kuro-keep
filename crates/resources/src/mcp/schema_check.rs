//! A bounded check of tool arguments against the pinned `inputSchema` of an upstream tool, made
//! before anything is sent. It covers the JSON Schema keywords tools use to shape their input:
//! `type`, `required`, `properties`, `additionalProperties`, `enum`, `const`, `minLength`,
//! `maxLength`, `minimum`, `maximum`, `items`, `minItems` and `maxItems`. A schema with any other
//! keyword that asserts something, or a declared dialect that reads them differently, is refused
//! whole (`validate`), so nothing it says is skipped. Numbers compare exactly as written
//! (`decimal`). Every part of the arguments counts toward the depth and size caps, also where the
//! schema allows anything, and the comparisons made per argument count toward a work cap.

mod decimal;
#[cfg(test)]
mod tests;
mod validate;

use serde_json::{Map, Value};

use decimal::{Dec, same};
use validate::{count, number, type_names};
pub(crate) use validate::{fits_expanded_bytes, validate_schema};

const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 20_000;
/// The most bytes a pinned `inputSchema` may take, counting every number as PostgreSQL writes it.
pub(crate) const MAX_SCHEMA_BYTES: usize = 64 << 10;
/// The same cap for a pinned tool's annotations.
pub(crate) const MAX_ANNOTATIONS_BYTES: usize = 8 << 10;
/// The most `jsonb::text` bytes of a stored schema the database may read or send. It is 128 KiB,
/// not 64 KiB, because PostgreSQL adds a space after each colon and comma, so a valid schema of
/// at most 64 KiB compact JSON can pass 64 KiB as `::text` and stay well under 128 KiB. A `jsonb`
/// number with a huge exponent writes out far more digits, and this stops it before
/// `jsonb_pretty` or the wire carries it.
pub(crate) const MAX_SQL_SCHEMA_TEXT_BYTES: usize = 131_072;
/// The same SQL cap for annotations: twice their 8 KiB limit.
pub(crate) const MAX_SQL_ANNOTATIONS_TEXT_BYTES: usize = 16_384;
pub(crate) const SCHEMA_TOO_LARGE: &str = "inputSchema: exceeds the 64 KiB size limit";
pub(crate) const ANNOTATIONS_TOO_LARGE: &str = "annotations: exceeds the 8 KiB size limit";
/// Units of comparison work per call: one per value visited, plus one per 64 bytes of text read.
const MAX_WORK: usize = 1_000_000;
const TOO_MUCH: &str = "arguments: too much to check against the tool schema";

/// `Err` unless the annotations fit their cap, counting numbers as PostgreSQL writes them out.
pub(crate) fn check_annotations(annotations: &Value) -> Result<(), String> {
    match fits_expanded_bytes(annotations, MAX_ANNOTATIONS_BYTES) {
        true => Ok(()),
        false => Err(ANNOTATIONS_TOO_LARGE.to_owned()),
    }
}

/// `Err` names the first failing place as a JSON pointer, with a fixed reason.
pub(crate) fn check(schema: &Value, args: &Value) -> Result<(), String> {
    check_within(schema, args, MAX_WORK)
}

fn check_within(schema: &Value, args: &Value, work: usize) -> Result<(), String> {
    validate_schema(schema).map_err(|why| format!("the tool schema cannot be checked ({why})"))?;
    let mut budget = MAX_NODES;
    measure(args, 0, &mut budget)?;
    walk(schema, args, "", &mut Work(work))
}

/// What is left of the comparison work one call may do.
struct Work(usize);

impl Work {
    fn spend(&mut self, units: usize) -> Result<(), String> {
        self.0 = self.0.checked_sub(units).ok_or(TOO_MUCH)?;
        Ok(())
    }
}

/// The work of reading one value once: its text for a string or a number, else one unit.
fn cost(v: &Value) -> usize {
    let text = match v {
        Value::String(s) => s.len(),
        Value::Number(n) => n.as_str().len(),
        _ => 0,
    };
    1 + text / 64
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

fn walk(schema: &Value, v: &Value, at: &str, work: &mut Work) -> Result<(), String> {
    let fail = |why: &str| Err(format!("arguments{at}: {why}"));
    // Its place was spelled out to get here, so that text is paid for too.
    work.spend(cost(v) + at.len() / 64)?;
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
        let mut found = false;
        for o in options {
            if same(o, v, work)? {
                found = true;
                break;
            }
        }
        if !found {
            return fail("must be one of the allowed values");
        }
    }
    if let Some(c) = s.get("const")
        && !same(c, v, work)?
    {
        return fail("must be the fixed value");
    }
    let checked = match v {
        Value::String(text) => {
            let n = Dec::count(text.chars().count());
            lengths(s, ("minLength", "maxLength"), &n, ("too short", "too long"), work)
        }
        Value::Number(num) => match Dec::of(num) {
            Some(n) => bound(s, "minimum", number, |m| n >= *m, "too small", work)
                .and_then(|()| bound(s, "maximum", number, |m| n <= *m, "too large", work)),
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
                work,
            )
            .and_then(|()| match s.get("items") {
                None => Ok(()),
                Some(item) => items
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, x)| walk(item, x, &format!("{at}/{i}"), work)),
            })
        }
        Value::Object(fields) => object(s, fields, at, work),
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
    work: &mut Work,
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
                work.spend(cost(name))?;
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
            Some(p) => walk(p, x, &here, work)?,
            None => match extra {
                Value::Bool(false) => return Err(format!("arguments{here}: not an allowed field")),
                other => walk(other, x, &here, work)?,
            },
        }
    }
    Ok(())
}

/// A lower and an upper count, for a length or a number of items.
fn lengths(
    s: &Map<String, Value>,
    keys: (&str, &str),
    n: &Dec,
    why: (&str, &str),
    work: &mut Work,
) -> Result<(), String> {
    bound(s, keys.0, count, |m| n >= m, why.0, work)
        .and_then(|()| bound(s, keys.1, count, |m| n <= m, why.1, work))
}

/// Check one keyword, if the schema has it, read with `read`. Reading it is paid for each time.
fn bound(
    s: &Map<String, Value>,
    key: &str,
    read: fn(&Value) -> Option<Dec>,
    ok: impl Fn(&Dec) -> bool,
    why: &str,
    work: &mut Work,
) -> Result<(), String> {
    let Some(m) = s.get(key) else {
        return Ok(());
    };
    work.spend(cost(m))?;
    match read(m) {
        Some(m) if ok(&m) => Ok(()),
        Some(_) => Err(why.into()),
        None => Err("the tool schema is malformed".into()),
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
