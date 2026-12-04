//! Which pinned `inputSchema`s can be checked at all. A schema may use only the keywords
//! `schema_check` enforces, plus annotations that assert nothing. Any other keyword (`anyOf`,
//! `$ref`, `pattern`, `format`, …) would be skipped, so the whole schema is refused instead: at
//! approval, and again on every call. Each keyword must also have the shape it is checked with.

use serde_json::Value;

use super::{MAX_DEPTH, MAX_NODES, decimal::Dec, escape};

/// Keywords that describe a schema without constraining a value.
const ANNOTATIONS: [&str; 10] = [
    "title",
    "description",
    "$schema",
    "$id",
    "$comment",
    "default",
    "examples",
    "readOnly",
    "writeOnly",
    "deprecated",
];

const TYPES: [&str; 7] = [
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// `Err` names the first keyword that cannot be checked, as a JSON pointer into the schema.
pub(crate) fn validate_schema(schema: &Value) -> Result<(), String> {
    let mut budget = MAX_NODES;
    node(schema, "", 0, &mut budget)
}

/// The names `type` allows: one known name, or a non-empty array of them.
pub(super) fn type_names(t: &Value) -> Option<Vec<&str>> {
    fn known(v: &Value) -> Option<&str> {
        v.as_str().filter(|n| TYPES.contains(n))
    }
    match t {
        Value::String(_) => Some(vec![known(t)?]),
        Value::Array(a) if !a.is_empty() => a.iter().map(known).collect(),
        _ => None,
    }
}

/// A `minLength`, `maxLength`, `minItems` or `maxItems`: a non-negative integer.
pub(super) fn count(v: &Value) -> Option<Dec> {
    let d = number(v)?;
    (d.is_integer() && !d.is_negative()).then_some(d)
}

/// A `minimum` or `maximum`.
pub(super) fn number(v: &Value) -> Option<Dec> {
    match v {
        Value::Number(n) => Dec::of(n),
        _ => None,
    }
}

fn node(s: &Value, at: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    let fail = |at: &str, why: &str| Err(format!("inputSchema{at}: {why}"));
    match budget.checked_sub(1) {
        Some(left) if depth <= MAX_DEPTH => *budget = left,
        _ => return fail(at, "too deeply nested or too large to check"),
    }
    let map = match s {
        Value::Bool(_) => return Ok(()),
        Value::Object(m) => m,
        _ => return fail(at, "a schema must be an object or a boolean"),
    };
    for (k, v) in map {
        let here = format!("{at}/{}", escape(k));
        let ok = match k.as_str() {
            "type" => type_names(v).is_some(),
            "required" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
            "enum" => v.is_array(),
            "minLength" | "maxLength" | "minItems" | "maxItems" => count(v).is_some(),
            "minimum" | "maximum" => number(v).is_some(),
            "properties" => {
                let Value::Object(props) = v else {
                    return fail(&here, "malformed");
                };
                for (name, sub) in props {
                    node(sub, &format!("{here}/{}", escape(name)), depth + 1, budget)?;
                }
                true
            }
            // A schema each; the array form of `items` (tuples) is refused here.
            "additionalProperties" | "items" => {
                node(v, &here, depth + 1, budget)?;
                true
            }
            "const" => true,
            k if ANNOTATIONS.contains(&k) => true,
            _ => return fail(&here, "this keyword is not supported"),
        };
        if !ok {
            return fail(&here, "malformed");
        }
    }
    Ok(())
}
