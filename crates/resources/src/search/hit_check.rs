//! The check every store hit passes before it reaches the caller: the document id is read, and a
//! hit outside the visibility filter, the operator's fixed filter or the app's `document_id` terms
//! fails the search (a store that skipped a filter).

use std::cmp::Ordering;

use serde_json::{Map, Value};

use super::{Hit, filter::Checked, store::Plan};

/// A value at `key` in `payload`: the flat key first, then a dotted path through objects.
pub fn lookup<'v>(payload: &'v Value, key: &str) -> Option<&'v Value> {
    payload.get(key).or_else(|| nested(payload, key))
}

fn nested<'v>(payload: &'v Value, key: &str) -> Option<&'v Value> {
    key.split('.')
        .try_fold(payload, |v, part| v.as_object()?.get(part))
}

/// How a store reads a dotted field name, for the fields the hit check relies on (document id,
/// visibility, fixed-filter terms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    /// A dot is a path through objects (Qdrant; Vertex's `structData.` form). A key that holds a
    /// dot along that path is not the field the store filtered on, so the hit fails the search.
    Path,
    /// A dotted key and the object path are one indexed field (OpenSearch, Elasticsearch: dots
    /// expand into objects). Either spelling is read; more than one fails the search, since the
    /// store matched any of them.
    Either,
    /// A name is one literal key (Chroma's flat metadata, and the stores whose names take no dot).
    Literal,
}

/// Each way `payload` spells the dotted `parts` (keys that join one or more parts, through
/// objects), with whether it is the plain nested path. A spelling that reaches an array or a
/// scalar before its last part is recorded as `None`: the store may index values under it
/// (Elasticsearch flattens arrays of objects) that the check cannot read. Stops after two.
fn spellings<'v>(payload: &'v Value, parts: &[&str], plain: bool, out: &mut Vec<(Option<&'v Value>, bool)>) {
    let Some(o) = payload.as_object() else { return };
    for j in 1..=parts.len() {
        if out.len() >= 2 {
            return;
        }
        if let Some(v) = o.get(&parts[..j].join(".")) {
            match &parts[j..] {
                [] => out.push((Some(v), plain && j == 1)),
                rest if v.is_object() => spellings(v, rest, plain && j == 1, out),
                _ => out.push((None, false)),
            }
        }
    }
}

/// The value of a field the hit check relies on, read as the store reads `key`. A spelling the
/// store did not filter on, or more than one it did, fails the search instead of being judged.
fn checked<'v>(payload: &'v Value, key: &str, keys: Keys) -> Result<Option<&'v Value>, &'static str> {
    if keys == Keys::Literal {
        return Ok(payload.get(key));
    }
    let parts: Vec<&str> = key.split('.').collect();
    let mut found = Vec::new();
    spellings(payload, &parts, true, &mut found);
    match (keys, found.as_slice()) {
        (_, []) => Ok(None),
        (_, [(None, _)]) => Err("store hit holds a filtered field under an array or value"),
        (Keys::Path, [(Some(v), true)]) | (Keys::Either, [(Some(v), _)]) => Ok(Some(*v)),
        (Keys::Path, _) => Err("store hit holds a filtered field under a dotted key"),
        _ => Err("store hit holds a filtered field both flat and nested"),
    }
}

fn text_of(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Whether a returned value satisfies a term exactly. Numbers compare as numbers; a missing value
/// or an array (which a store might match by element) never satisfies it.
fn satisfies(t: &Checked, v: Option<&Value>) -> bool {
    use super::filter::Op;
    let Some(v) = v else { return false };
    use std::cmp::Ordering::{Equal, Greater, Less};
    let same = |want: &Value| match order(v, want) {
        Some(o) => o == Equal,
        None => v == want,
    };
    let num = |ok: &[std::cmp::Ordering]| order(v, t.value()).is_some_and(|o| ok.contains(&o));
    match t.op {
        Op::Eq => same(t.value()),
        Op::In => t.values.iter().any(same),
        Op::Gt => num(&[Greater]),
        Op::Gte => num(&[Greater, Equal]),
        Op::Lt => num(&[Less]),
        Op::Lte => num(&[Less, Equal]),
    }
}

/// Compare numbers without rounding integers to f64. `None` when either is not a number.
fn order(a: &Value, b: &Value) -> Option<Ordering> {
    let int = |v: &Value| v.as_i64().map(i128::from).or_else(|| v.as_u64().map(i128::from));
    match (int(a), int(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        (Some(x), None) => cmp_int_f64(x, b.as_f64()?),
        (None, Some(y)) => cmp_int_f64(y, a.as_f64()?).map(Ordering::reverse),
        (None, None) => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

fn cmp_int_f64(x: i128, f: f64) -> Option<Ordering> {
    const MIN_I128: f64 = -170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    const MAX_I128_PLUS_ONE: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if f.is_nan() {
        return None;
    }
    if f.is_infinite() {
        return Some(if f.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    if f < MIN_I128 {
        return Some(Ordering::Greater);
    }
    if f >= MAX_I128_PLUS_ONE {
        return Some(Ordering::Less);
    }
    let trunc = f.trunc();
    match x.cmp(&(trunc as i128)) {
        Ordering::Equal => trunc.partial_cmp(&f),
        non_eq => Some(non_eq),
    }
}

/// One hit from a store payload. The document id is required. A hit outside the visibility
/// filter (not public, and no grant for its document), the operator's fixed filter, or the app's
/// `document_id` terms proves the store skipped a filter, and fails the search; this holds for
/// `all_corpus` corpora too. `keys` is how the store reads a dotted name.
pub fn hit(
    payload: &Value,
    text: Option<String>,
    score: f64,
    plan: &Plan<'_>,
    keys: Keys,
) -> Result<Hit, &'static str> {
    let f = &plan.corpus.fields;
    let document_id = text_of(checked(payload, &f.document, keys)?).ok_or("store hit has no document id")?;
    let restricted = if let Some((name, public, granted)) = plan.visibility() {
        let open = checked(payload, name, keys)?.and_then(Value::as_str) == Some(public);
        if !open && !granted.contains(&document_id) {
            return Err("store returned a document outside the visibility filter");
        }
        !open
    } else {
        false
    };
    // The fixed filter comes first in `terms` (`search::search`).
    let fixed = plan.corpus.fixed_filter.len();
    for (i, t) in plan.terms.iter().enumerate() {
        let ok = if t.name == "document_id" {
            satisfies(t, Some(&Value::String(document_id.clone())))
        } else if i < fixed {
            satisfies(t, checked(payload, &t.key, keys)?)
        } else {
            continue;
        };
        if !ok {
            return Err("store returned a document outside the search filter");
        }
    }
    let text = text.or_else(|| f.text.as_ref().and_then(|t| text_of(lookup(payload, t))));
    let mut metadata = Map::new();
    for m in &plan.corpus.metadata {
        if let Some(v) = lookup(payload, &m.name).filter(|v| v.is_string() || v.is_number() || v.is_boolean())
        {
            metadata.insert(m.name.clone(), v.clone());
        }
    }
    Ok(Hit {
        text: text.unwrap_or_default(),
        document_id,
        restricted,
        title: f.title.as_ref().and_then(|t| text_of(lookup(payload, t))),
        source: f.source.as_ref().and_then(|s| text_of(lookup(payload, s))),
        chunk: None,
        score,
        metadata,
    })
}

#[cfg(test)]
#[path = "hit_check_tests.rs"]
mod tests;
