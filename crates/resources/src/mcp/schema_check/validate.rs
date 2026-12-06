//! Which pinned `inputSchema`s can be checked at all. A schema may use only the keywords
//! `schema_check` enforces, plus annotations that assert nothing. Any other keyword (`anyOf`,
//! `$ref`, `pattern`, `format`, …) would be skipped, so the whole schema is refused instead: at
//! approval, and again on every call. Each keyword must also have the shape it is checked with. A
//! declared `$schema` must name a dialect in which those keywords mean what they are checked as.
//! The values of `enum`, `const` and `required` count toward the size and depth caps too.

use std::io::{Error as IoError, Write};

use serde_json::Value;

use super::{MAX_DEPTH, MAX_NODES, MAX_SCHEMA_BYTES, SCHEMA_TOO_LARGE, decimal::Dec, escape};

/// Keywords that describe a schema without constraining a value.
const ANNOTATIONS: [&str; 9] = [
    "title",
    "description",
    "$id",
    "$comment",
    "default",
    "examples",
    "readOnly",
    "writeOnly",
    "deprecated",
];

/// Dialects in which every keyword above means what it is checked as. An empty fragment (`#`)
/// names the same dialect. Draft-04 and older read `integer`, `required` and bounds differently.
const DIALECTS: [&str; 6] = [
    "http://json-schema.org/draft-07/schema",
    "https://json-schema.org/draft-07/schema",
    "http://json-schema.org/draft/2019-09/schema",
    "https://json-schema.org/draft/2019-09/schema",
    "http://json-schema.org/draft/2020-12/schema",
    "https://json-schema.org/draft/2020-12/schema",
];

const TYPES: [&str; 7] = [
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// `Err` names the first keyword that cannot be checked, as a JSON pointer into the schema.
pub(crate) fn validate_schema(schema: &Value) -> Result<(), String> {
    check_size(schema)?;
    let mut budget = MAX_NODES;
    node(schema, "", 0, &mut budget)
}

struct Cap(usize);

impl Write for Cap {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or_else(|| IoError::other("too large"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Bound the serialized schema size after database decoding (such as expanded `jsonb` numbers).
fn check_size(schema: &Value) -> Result<(), String> {
    match fits_expanded_bytes(schema, MAX_SCHEMA_BYTES) {
        true => Ok(()),
        false => Err(SCHEMA_TOO_LARGE.to_owned()),
    }
}

/// Whether `value` takes at most `max_bytes` as compact JSON and also once PostgreSQL has written
/// every number in scientific notation out in full (`1e70000` becomes 70,001 digits). The second
/// count is exact for each such number: it is the length PostgreSQL's `numeric` output gives. A
/// value deeper or larger than a schema may be does not fit.
pub(crate) fn fits_expanded_bytes(value: &Value, max_bytes: usize) -> bool {
    let mut cap = Cap(max_bytes);
    if serde_json::to_writer(&mut cap, value).is_err() {
        return false;
    }
    let compact = max_bytes - cap.0;
    let mut budget = MAX_NODES;
    expansion(value, 0, &mut budget)
        .and_then(|extra| compact.checked_add(extra))
        .is_some_and(|total| total <= max_bytes)
}

/// The most bytes beyond the compact text that writing out every number of `v` in full adds, or
/// `None` when `v` is too deep or too large to count or the sum overflows.
fn expansion(v: &Value, depth: usize, budget: &mut usize) -> Option<usize> {
    match budget.checked_sub(1) {
        Some(left) if depth <= MAX_DEPTH => *budget = left,
        _ => return None,
    }
    match v {
        Value::Number(n) => number_expansion(n.as_str()),
        Value::Array(items) => items
            .iter()
            .try_fold(0usize, |sum, x| sum.checked_add(expansion(x, depth + 1, budget)?)),
        Value::Object(fields) => fields
            .values()
            .try_fold(0usize, |sum, x| sum.checked_add(expansion(x, depth + 1, budget)?)),
        _ => Some(0),
    }
}

/// The extra bytes one number's text takes once PostgreSQL's `numeric` output writes it out in
/// full: zero unless it has an exponent, and never less than zero. The output has the number's
/// integer digits, then a `.` and `dscale` digits when `dscale` is above zero, where `dscale` is
/// the fraction digits the text has minus its exponent. A zero has one integer digit and no sign.
fn number_expansion(text: &str) -> Option<usize> {
    let Some((mantissa, exp)) = text.split_once(['e', 'E']) else {
        return Some(0);
    };
    let (neg, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let exp: i64 = exp.parse().ok()?;
    let dscale = i64::try_from(frac.len()).ok()?.checked_sub(exp)?.max(0);
    let leading_zeros = int.bytes().chain(frac.bytes()).take_while(|&b| b == b'0').count();
    let (sign_bytes, int_bytes) = if leading_zeros == int.len() + frac.len() {
        (0usize, 1usize)
    } else {
        let msd = i64::try_from(int.len())
            .ok()?
            .checked_sub(1)?
            .checked_sub(i64::try_from(leading_zeros).ok()?)?
            .checked_add(exp)?;
        let digits = match msd >= 0 {
            true => usize::try_from(msd.checked_add(1)?).ok()?,
            false => 1,
        };
        (usize::from(neg), digits)
    };
    let frac_bytes = match dscale > 0 {
        true => usize::try_from(dscale).ok()?.checked_add(1)?,
        false => 0,
    };
    let expanded = sign_bytes.checked_add(int_bytes)?.checked_add(frac_bytes)?;
    Some(expanded.saturating_sub(text.len()))
}

/// The names `type` allows: one known name, or a non-empty array of distinct ones (so at most 7).
pub(super) fn type_names(t: &Value) -> Option<Vec<&str>> {
    fn known(v: &Value) -> Option<&str> {
        v.as_str().filter(|n| TYPES.contains(n))
    }
    match t {
        Value::String(_) => Some(vec![known(t)?]),
        Value::Array(a) if !a.is_empty() && a.len() <= TYPES.len() => {
            let names: Vec<&str> = a.iter().map(known).collect::<Option<_>>()?;
            let distinct = names.iter().enumerate().all(|(i, n)| !names[..i].contains(n));
            distinct.then_some(names)
        }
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

fn known_dialect(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|uri| DIALECTS.contains(&uri.strip_suffix('#').unwrap_or(uri)))
}

/// Count every node of a keyword's value against the schema's own caps.
fn fits(v: &Value, depth: usize, budget: &mut usize) -> bool {
    match budget.checked_sub(1) {
        Some(left) if depth <= MAX_DEPTH => *budget = left,
        _ => return false,
    }
    match v {
        Value::Array(items) => items.iter().all(|x| fits(x, depth + 1, budget)),
        Value::Object(fields) => fields.values().all(|x| fits(x, depth + 1, budget)),
        _ => true,
    }
}

fn node(s: &Value, at: &str, depth: usize, budget: &mut usize) -> Result<(), String> {
    const TOO_BIG: &str = "too deeply nested or too large to check";
    let fail = |at: &str, why: &str| Err(format!("inputSchema{at}: {why}"));
    match budget.checked_sub(1) {
        Some(left) if depth <= MAX_DEPTH => *budget = left,
        _ => return fail(at, TOO_BIG),
    }
    let map = match s {
        Value::Bool(_) => return Ok(()),
        Value::Object(m) => m,
        _ => return fail(at, "a schema must be an object or a boolean"),
    };
    for (k, v) in map {
        let here = format!("{at}/{}", escape(k));
        if matches!(k.as_str(), "required" | "enum" | "const") && !fits(v, depth + 1, budget) {
            return fail(&here, TOO_BIG);
        }
        let ok = match k.as_str() {
            "type" => type_names(v).is_some(),
            "$schema" => known_dialect(v),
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
            let why = match k.as_str() {
                "$schema" => "this dialect is not supported",
                _ => "malformed",
            };
            return fail(&here, why);
        }
    }
    Ok(())
}
