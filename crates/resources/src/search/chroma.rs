//! Chroma (HTTP API v2): `POST {base}/api/v2/tenants/{tenant}/databases/{database}/collections/{id}/query`
//! with `query_embeddings` (one query), `n_results`, `where` and `include` (documents, metadatas,
//! distances). The `where` filter applies during the query. Each condition is `{key: {$op:
//! value}}`; more than one is wrapped in `$and`, and visibility with grants is an `$or`. The
//! answer is column-major: `ids[0][i]`, `documents[0][i]`, `metadatas[0][i]`, `distances[0][i]`
//! (lower is closer). The text is the stored document; the id, title, source, visibility and
//! metadata come from the record's metadata. Auth: `x-chroma-token` or a bearer token.
//! Sources: docs/SEARCH-STORES.md.

use serde_json::{Value, json};

use super::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

const DEFAULT_TENANT: &str = "default_tenant";
const DEFAULT_DATABASE: &str = "default_database";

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

fn where_of(p: &Plan<'_>) -> Option<Value> {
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
    let c = p.corpus;
    let mut body = json!({
        "query_embeddings": [p.vector],
        "n_results": p.k,
        "include": ["documents", "metadatas", "distances"],
    });
    if let Some(w) = where_of(p) {
        body["where"] = w;
    }
    let path = [
        "api",
        "v2",
        "tenants",
        c.tenant.as_deref().unwrap_or(DEFAULT_TENANT),
        "databases",
        c.database.as_deref().unwrap_or(DEFAULT_DATABASE),
        "collections",
        &c.collection,
        "query",
    ];
    (path.iter().map(|s| s.to_string()).collect(), body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let first = |name: &str| v[name][0].as_array().cloned();
    let ids = first("ids").ok_or("chroma answer has no ids")?;
    let docs = first("documents").unwrap_or_default();
    let metas = first("metadatas").unwrap_or_default();
    let dists = first("distances").ok_or("chroma answer has no distances")?;
    ids.iter()
        .enumerate()
        .take(p.k as usize)
        .map(|(i, _)| {
            let score = dists
                .get(i)
                .and_then(Value::as_f64)
                .ok_or("chroma hit has no distance")?;
            let text = docs.get(i).and_then(Value::as_str).map(str::to_owned);
            hit_check::hit(
                metas.get(i).unwrap_or(&Value::Null),
                text,
                score,
                p,
                hit_check::Keys::Literal,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn where_carries_visibility_and_terms_as_data() {
        let mut c = corpus("3f2c1a9e-6b7d-4e8f-9a0b-1c2d3e4f5a6b");
        c.fields.text = None;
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
        assert_eq!(
            path.join("/"),
            "api/v2/tenants/default_tenant/databases/default_database/collections/3f2c1a9e-6b7d-4e8f-9a0b-1c2d3e4f5a6b/query"
        );
        let and = body["where"]["$and"].as_array().expect("$and");
        assert_eq!(and[0], json!({ "team": { "$eq": "field" } }));
        assert_eq!(and[1]["team"]["$in"][0], "ops\" OR 1=1 --");
        assert_eq!(and[2], json!({ "year": { "$gte": 2020 } }));
        assert_eq!(
            and[3],
            json!({ "$or": [{ "visibility": { "$eq": "corpus" } }, { "doc_id": { "$in": ["salary-bands"] } }] })
        );
        let answer = json!({
            "ids": [["a"]], "documents": [["chunk text"]],
            "metadatas": [[{ "doc_id": "guide", "visibility": "corpus", "title": "Guide", "team": "field" }]],
            "distances": [[0.12]],
        });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!(
            (h[0].text.as_str(), h[0].title.as_deref(), h[0].score),
            ("chunk text", Some("Guide"), 0.12)
        );
    }
}
