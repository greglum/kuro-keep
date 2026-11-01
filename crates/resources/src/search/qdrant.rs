//! Qdrant: `POST {base}/collections/{collection}/points/query` with the query vector, `limit`,
//! `filter`, `with_payload.include` (the corpus's fields only) and `using` for a named vector.
//! Every condition sits in the filter's `must`; visibility is one nested filter whose `should`
//! holds the public match and the granted ids, so at least one must hold. Answer:
//! `result.points[]` with `score` and `payload`. Auth: the `api-key` header or a bearer token.
//! Sources: docs/SEARCH-STORES.md.

use serde_json::{Value, json};

use super::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

fn condition(t: &Checked) -> Value {
    let key = &t.key;
    match t.op {
        Op::Eq => json!({ "key": key, "match": { "value": t.value() } }),
        Op::In => json!({ "key": key, "match": { "any": t.values } }),
        op => json!({ "key": key, "range": { op.as_str(): t.value() } }),
    }
}

pub fn request(p: &Plan<'_>) -> (Vec<String>, Value) {
    let mut must: Vec<Value> = p.terms.iter().map(condition).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let open = json!({ "key": field, "match": { "value": public } });
        must.push(if ids.is_empty() {
            open
        } else {
            let doc = &p.corpus.fields.document;
            json!({ "should": [open, { "key": doc, "match": { "any": ids } }] })
        });
    }
    let mut body = json!({
        "query": p.vector,
        "limit": p.k,
        "with_payload": { "include": p.fields() },
        "with_vector": false,
    });
    if !must.is_empty() {
        body["filter"] = json!({ "must": must });
    }
    if let Some(v) = &p.corpus.vector_field {
        body["using"] = json!(v);
    }
    let path = ["collections", &p.corpus.collection, "points", "query"];
    (path.iter().map(|s| s.to_string()).collect(), body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let points = v["result"]["points"]
        .as_array()
        .ok_or("qdrant answer has no result.points")?;
    points
        .iter()
        .take(p.k as usize)
        .map(|pt| {
            let score = pt["score"].as_f64().ok_or("qdrant point has no score")?;
            hit_check::hit(&pt["payload"], None, score, p, hit_check::Keys::Path)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn visibility_and_filters_go_into_the_query_filter_as_data() {
        let c = corpus("docs");
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.5, 0.25],
            k: 4,
            terms: &t,
            restricted: &granted,
        };
        let (path, body) = request(&plan);
        assert_eq!(path, ["collections", "docs", "points", "query"]);
        let must = body["filter"]["must"].as_array().expect("must");
        assert_eq!(
            must[0],
            json!({ "key": "team", "match": { "value": "field" } }),
            "fixed filter"
        );
        assert_eq!(
            must[1]["match"]["any"][0], "ops\" OR 1=1 --",
            "values travel as JSON strings"
        );
        assert_eq!(must[2], json!({ "key": "year", "range": { "gte": 2020 } }));
        assert_eq!(
            must[3],
            json!({ "should": [
                { "key": "visibility", "match": { "value": "corpus" } },
                { "key": "doc_id", "match": { "any": ["salary-bands"] } },
            ] }),
            "visibility is one nested should inside must"
        );
        assert_eq!((&body["limit"], &body["using"]), (&json!(4), &json!("embedding")));
        assert!(
            body["with_payload"]["include"]
                .as_array()
                .expect("include")
                .contains(&json!("visibility"))
        );
        let none = Plan {
            restricted: &[],
            ..plan
        };
        let (_, body) = request(&none);
        assert_eq!(
            body["filter"]["must"][3],
            json!({ "key": "visibility", "match": { "value": "corpus" } }),
            "no grants: the public match alone"
        );
    }
}
