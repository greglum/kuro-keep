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

/// Range terms (`gt`, `gte`, `lt`, `lte` on numbers): a returned value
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
