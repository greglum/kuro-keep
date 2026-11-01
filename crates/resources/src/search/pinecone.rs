//! Pinecone: `POST {index_host}/query` with `vector`, `topK`, `namespace` (the corpus's
//! `collection`), `filter`, `includeMetadata: true` and `includeValues: false`, and the
//! `X-Pinecone-Api-Version` header. The filter is applied during the search. Each condition is
//! `{key: {$op: value}}` and several are wrapped in `$and`; visibility with grants is an `$or`.
//! Answer: `matches[]` with `id`, `score` and `metadata`, most similar first. Pinecone returns all
//! of a record's metadata (it has no field list on `/query`); only the mapped fields are read.
//! Metadata is flat, so field names take no '.'. Auth: the `api-key` header. Sources: docs/SEARCH-STORES.md.

use serde_json::{Value, json};

use super::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

/// The API version every request pins (latest stable on 2026-10-30, docs/SEARCH-STORES.md).
pub const API_VERSION: &str = "2026-07";

fn condition(t: &Checked) -> Value {
    let op = match t.op {
        Op::Eq => "$eq",
        Op::In => "$in",
        Op::Gt => "$gt",
        Op::Gte => "$gte",
        Op::Lt => "$lt",
        Op::Lte => "$lte",
    };
    let value = if t.op == Op::In {
        json!(t.values)
    } else {
        t.value().clone()
    };
    json!({ (t.key.clone()): { op: value } })
}

fn filter(p: &Plan<'_>) -> Option<Value> {
    let mut all: Vec<Value> = p.terms.iter().map(condition).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let open = json!({ field: { "$eq": public } });
        all.push(if ids.is_empty() {
            open
        } else {
            let doc = &p.corpus.fields.document;
            json!({ "$or": [open, { doc: { "$in": ids } }] })
        });
    }
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(json!({ "$and": all })),
    }
}

pub fn request(p: &Plan<'_>) -> (Vec<String>, Value) {
    let mut body = json!({
        "namespace": p.corpus.collection,
        "vector": p.vector,
        "topK": p.k,
        "includeMetadata": true,
        "includeValues": false,
    });
    if let Some(f) = filter(p) {
        body["filter"] = f;
    }
    (vec!["query".to_owned()], body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let matches = v["matches"].as_array().ok_or("pinecone answer has no matches")?;
    matches
        .iter()
        .take(p.k as usize)
        .map(|m| {
            let score = m["score"].as_f64().ok_or("pinecone match has no score")?;
            hit_check::hit(&m["metadata"], None, score, p, hit_check::Keys::Literal)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn the_filter_carries_visibility_and_terms_as_data() {
        let mut c = corpus("handbook");
        c.vector_field = None;
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 3,
            terms: &t,
            restricted: &granted,
        };
        let (path, body) = request(&plan);
        assert_eq!(path, ["query"]);
        assert_eq!(
            (&body["namespace"], &body["topK"], &body["includeValues"]),
            (&json!("handbook"), &json!(3), &json!(false))
        );
        let and = body["filter"]["$and"].as_array().expect("$and");
        assert_eq!(and[0], json!({ "team": { "$eq": "field" } }));
        assert_eq!(
            and[1]["team"]["$in"][0], "ops\" OR 1=1 --",
            "values travel as JSON"
        );
        assert_eq!(and[2], json!({ "year": { "$gte": 2020 } }));
        assert_eq!(
            and[3],
            json!({ "$or": [{ "visibility": { "$eq": "corpus" } }, { "doc_id": { "$in": ["salary-bands"] } }] })
        );
        let answer = json!({ "matches": [{ "id": "rec-1", "score": 0.82, "metadata": {
            "doc_id": "guide", "body": "maps", "visibility": "corpus", "team": "field", "year": 2024.0, "secret": "x" } }],
            "namespace": "handbook", "usage": { "readUnits": 1 } });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!(
            (h[0].document_id.as_str(), h[0].text.as_str(), h[0].score),
            ("guide", "maps", 0.82)
        );
        assert!(!h[0].metadata.contains_key("secret"), "declared metadata only");
        let leaked = json!({ "matches": [{ "id": "r", "score": 0.9, "metadata": { "doc_id": "other", "visibility": "restricted", "team": "field" } }] });
        assert!(hits(&leaked, &plan).is_err());
    }
}
