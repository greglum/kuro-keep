//! The check every store hit passes before it reaches the caller: the document id is read, and a
//! hit outside the visibility filter, the operator's fixed filter or the app's `document_id` terms
//! fails the search (a store that skipped a filter). Sources: docs/SEARCH.md, "Visibility".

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
/// visibility, fixed-filter terms). SEARCH-STORES.md, "Dotted field names", has the sources.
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
mod tests {
    use super::*;
    use crate::search::{
        config::Visibility,
        filter,
        store::tests::{corpus, terms},
    };
    use serde_json::json;

    #[test]
    fn hits_outside_the_visibility_filter_fail_the_search() {
        let c = corpus("docs");
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.0],
            k: 3,
            terms: &[],
            restricted: &granted,
        };
        let public =
            json!({ "doc_id": "guide", "body": "maps", "visibility": "corpus", "year": 2024, "secret": "x" });
        let h = hit(&public, None, 0.5, &plan, Keys::Path).expect("public");
        assert_eq!((h.document_id.as_str(), h.text.as_str()), ("guide", "maps"));
        assert!(!h.restricted);
        assert_eq!(
            h.metadata,
            json!({ "year": 2024 }).as_object().cloned().expect("map"),
            "declared metadata only"
        );
        let granted_hit = json!({ "doc_id": "salary-bands", "visibility": "restricted" });
        assert!(
            hit(&granted_hit, None, 0.4, &plan, Keys::Path)
                .expect("granted hit")
                .restricted
        );
        let leaked = json!({ "doc_id": "other", "visibility": "restricted" });
        assert!(hit(&leaked, None, 0.4, &plan, Keys::Path).is_err());
        assert!(
            hit(&json!({ "visibility": "corpus" }), None, 0.4, &plan, Keys::Path).is_err(),
            "no id"
        );
        assert_eq!(lookup(&json!({ "a": { "b": 1 } }), "a.b"), Some(&json!(1)));

        // The fixed filter (team = field) and the app's document_id terms are checked too, on
        // all_corpus corpora as well.
        let mut open = corpus("docs");
        open.visibility = Visibility::AllCorpus;
        let mut t = terms(&open);
        t.push(Checked {
            name: "document_id".into(),
            key: "doc_id".into(),
            op: filter::Op::In,
            values: vec![json!("guide")],
        });
        let plan = Plan {
            corpus: &open,
            vector: &[0.0],
            k: 3,
            terms: &t,
            restricted: &[],
        };
        assert!(
            !hit(
                &json!({ "doc_id": "guide", "team": "field", "year": 2024 }),
                None,
                0.5,
                &plan,
                Keys::Path
            )
            .expect("all-corpus hit")
            .restricted
        );
        // Integers compare exactly, past where f64 rounds.
        let big = Checked {
            name: "n".into(),
            key: "n".into(),
            op: filter::Op::Eq,
            values: vec![json!(9_007_199_254_740_993_i64)],
        };
        assert!(!satisfies(&big, Some(&json!(9_007_199_254_740_992_i64))));
        assert!(satisfies(&big, Some(&json!(9_007_199_254_740_993_i64))));
        assert!(satisfies(
            &Checked {
                values: vec![json!(2.0)],
                ..big.clone()
            },
            Some(&json!(2))
        ));
        for bad in [
            json!({ "doc_id": "guide", "team": "ops" }),
            json!({ "doc_id": "guide" }),
            json!({ "doc_id": "other", "team": "field" }),
        ] {
            assert!(hit(&bad, None, 0.5, &plan, Keys::Path).is_err(), "{bad}");
        }
    }

    #[test]
    fn mixed_numeric_terms_preserve_integer_precision_in_both_orders() {
        use Ordering::{Equal, Greater, Less};
        use filter::Op::{Eq, Gt, Gte, Lt, Lte};
        let rows = [
            (
                json!(9_007_199_254_740_993_i64),
                json!(9_007_199_254_740_992.0),
                Greater,
            ),
            (
                json!(-9_007_199_254_740_993_i64),
                json!(-9_007_199_254_740_992.0),
                Less,
            ),
            (json!(0), json!(-0.5), Greater),
            (json!(0), json!(0.5), Less),
            (json!(0), json!(-0.0), Equal),
            (json!(-1), json!(-1.5), Greater),
            (json!(i64::MAX), json!(9_223_372_036_854_775_808.0), Less),
            (json!(u64::MAX), json!(18_446_744_073_709_551_616.0), Less),
        ];
        for (int, float, expected) in rows {
            for (value, bound, want) in [(&int, &float, expected), (&float, &int, expected.reverse())] {
                for (op, accepted) in [
                    (Eq, want == Equal),
                    (Gt, want == Greater),
                    (Gte, want != Less),
                    (Lt, want == Less),
                    (Lte, want != Greater),
                ] {
                    let term = Checked {
                        name: "n".into(),
                        key: "n".into(),
                        op,
                        values: vec![bound.clone()],
                    };
                    assert_eq!(satisfies(&term, Some(value)), accepted, "{value} {op:?} {bound}");
                }
            }
        }
    }

    /// Range terms (SEARCH.md, "Filters": `gt`, `gte`, `lt`, `lte` on numbers): a returned value
    /// satisfies one only as a number on the right side of the bound. Integers compare exactly;
    /// a missing value, a string, a bool, an array or null never satisfies one.
    #[test]
    fn range_terms_check_the_bound_and_refuse_non_numbers() {
        use filter::Op::{Gt, Gte, Lt, Lte};
        let term = |op, bound: Value| Checked {
            name: "year".into(),
            key: "year".into(),
            op,
            values: vec![bound],
        };
        let past = 9_007_199_254_740_993_i64; // 2^53 + 1: f64 reads it as 2^53.
        // (bound, value, [gt, gte, lt, lte])
        let rows = [
            (json!(2020), json!(2019), [false, false, true, true]),
            (json!(2020), json!(2020), [false, true, false, true]),
            (json!(2020), json!(2021), [true, true, false, false]),
            (json!(2020), json!(2020.0), [false, true, false, true]),
            (json!(2020.5), json!(2020), [false, false, true, true]),
            (json!(2020), json!(2020.5), [true, true, false, false]),
            (json!(-1), json!(-1.5), [false, false, true, true]),
            (json!(past), json!(past - 1), [false, false, true, true]),
            (json!(past - 1), json!(past), [true, true, false, false]),
            (json!(i64::MAX), json!(u64::MAX), [true, true, false, false]),
            (json!(2020), json!("2021"), [false; 4]),
            (json!(2020), json!("2020"), [false; 4]),
            (json!(1), json!(true), [false; 4]),
            (json!(2020), json!([2021]), [false; 4]),
            (json!(2020), json!({ "v": 2021 }), [false; 4]),
            (json!(2020), Value::Null, [false; 4]),
        ];
        for (bound, value, want) in &rows {
            for (op, ok) in [Gt, Gte, Lt, Lte].into_iter().zip(want) {
                assert_eq!(
                    satisfies(&term(op, bound.clone()), Some(value)),
                    *ok,
                    "{value} {op:?} {bound}"
                );
            }
        }
        for op in [Gt, Gte, Lt, Lte] {
            assert!(!satisfies(&term(op, json!(2020)), None), "missing, {op:?}");
        }

        // Through `hit`: a fixed `year >= 2020` filter fails a search whose store returned 2019.
        let mut c = corpus("docs");
        c.visibility = Visibility::AllCorpus;
        c.fixed_filter = vec![filter::Term {
            field: "year".into(),
            op: "gte".into(),
            value: json!(2020),
        }];
        let t = [term(Gte, json!(2020))];
        let plan = Plan {
            corpus: &c,
            vector: &[0.0],
            k: 3,
            terms: &t,
            restricted: &[],
        };
        for (year, ok) in [(json!(2020), true), (json!(2019), false), (json!("2021"), false)] {
            let payload = json!({ "doc_id": "guide", "year": year });
            assert_eq!(hit(&payload, None, 0.5, &plan, Keys::Path).is_ok(), ok, "{year}");
        }
    }

    /// One row per payload shape: whether each store shape accepts it (Path for Qdrant and Vertex,
    /// Either for OpenSearch and Elasticsearch, Literal for Chroma and the dot-free stores).
    #[test]
    fn dotted_fields_are_read_the_way_each_store_reads_them() {
        let mut c = corpus("docs");
        c.fields.document = "m.id".into();
        c.visibility = Visibility::Field {
            name: "acl.doc.vis".into(),
            public: "corpus".into(),
        };
        let plan = Plan {
            corpus: &c,
            vector: &[0.0],
            k: 3,
            terms: &[],
            restricted: &[],
        };
        let shapes = [Keys::Path, Keys::Either, Keys::Literal];
        let rows = [
            // [Path, Either, Literal]
            (
                json!({ "m": { "id": "g" }, "acl": { "doc": { "vis": "corpus" } } }),
                [true, true, false],
                "nested",
            ),
            (
                json!({ "m.id": "g", "acl.doc.vis": "corpus" }),
                [false, true, true],
                "flat",
            ),
            (
                json!({ "m": { "id": "g" }, "acl": { "doc.vis": "corpus" } }),
                [false, true, false],
                "partly dotted visibility",
            ),
            (
                json!({ "m.id": "g", "acl": { "doc": { "vis": "corpus" } } }),
                [false, true, false],
                "flat id decoy",
            ),
            (
                json!({ "m": { "id": "g" }, "acl": [{ "doc": { "vis": "restricted" } }], "acl.doc.vis": "corpus" }),
                [false, false, false],
                "flat public decoy beside an array on the path",
            ),
            (
                json!({ "m": { "id": "g" }, "acl": [{ "doc": { "vis": "corpus" } }] }),
                [false, false, false],
                "array on the path",
            ),
            (
                json!({ "m": { "id": "g" }, "acl.doc.vis": "corpus", "acl": { "doc": { "vis": "restricted" } } }),
                [false, false, false],
                "flat public decoy beside the real nested field",
            ),
            (
                json!({ "m.id": "g", "acl.doc.vis": "corpus", "acl": { "doc": { "vis": "restricted" } } }),
                [false, false, true],
                "flat fields beside nested ones",
            ),
        ];
        for (payload, want, why) in &rows {
            for (keys, ok) in shapes.iter().zip(want) {
                assert_eq!(
                    hit(payload, None, 0.5, &plan, *keys).is_ok(),
                    *ok,
                    "{why}, {keys:?}"
                );
            }
        }
        // Bare names read the same on every shape.
        let bare = corpus("docs");
        let plan = Plan {
            corpus: &bare,
            ..plan
        };
        for (payload, ok) in [
            (json!({ "doc_id": "guide", "visibility": "corpus" }), true),
            (json!({ "doc_id": "guide", "visibility": "restricted" }), false),
            (
                json!({ "doc_id": "guide", "visibility": { "x": "corpus" } }),
                false,
            ),
        ] {
            for keys in shapes {
                assert_eq!(
                    hit(&payload, None, 0.5, &plan, keys).is_ok(),
                    ok,
                    "{payload}, {keys:?}"
                );
            }
        }
    }
}
