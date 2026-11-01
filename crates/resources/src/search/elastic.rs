//! OpenSearch k-NN and Elasticsearch kNN: `POST {base}/{index}/_search`. Both take Query DSL
//! filters inside the k-NN clause, which the engine applies during the search (OpenSearch: only
//! on the `faiss` and `lucene` engines; Elasticsearch: the `filter` of the top-level `knn`
//! option pre-filters). Filters outside the k-NN clause would apply after it, so none is sent
//! there. Visibility is a nested `bool` with `should` and `minimum_should_match: 1` inside the
//! outer `bool.filter`, so it can never become optional. Answer: `hits.hits[]` with `_score` and
//! `_source` (only the corpus's fields). Sources: docs/SEARCH-STORES.md.

use serde_json::{Value, json};

use super::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Opensearch,
    Elasticsearch,
}

fn clause(t: &Checked) -> Value {
    let key = &t.key;
    match t.op {
        Op::Eq => json!({ "term": { key: t.value() } }),
        Op::In => json!({ "terms": { key: t.values } }),
        op => json!({ "range": { key: { op.as_str(): t.value() } } }),
    }
}

/// The filter for the k-NN clause, or `None` when nothing narrows the search.
fn filter(p: &Plan<'_>) -> Option<Value> {
    let mut all: Vec<Value> = p.terms.iter().map(clause).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let open = json!({ "term": { field: public } });
        all.push(if ids.is_empty() {
            open
        } else {
            let doc = &p.corpus.fields.document;
            json!({ "bool": { "should": [open, { "terms": { doc: ids } }], "minimum_should_match": 1 } })
        });
    }
    (!all.is_empty()).then(|| json!({ "bool": { "filter": all } }))
}

/// Elasticsearch needs `num_candidates` of at least `k`: ten per hit, at most 10,000 (its cap,
/// which also bounds `k`; the deployment's `vector_max_matches` keeps `k` far below it).
fn candidates(k: u32) -> u32 {
    k.saturating_mul(10).min(10_000).max(k.min(10_000))
}

pub fn request(p: &Plan<'_>, dialect: Dialect) -> (Vec<String>, Value) {
    let field = p.corpus.vector_field.clone().unwrap_or_default();
    let body = match dialect {
        Dialect::Elasticsearch => {
            let mut knn = json!({ "field": field, "query_vector": p.vector, "k": p.k, "num_candidates": candidates(p.k) });
            if let Some(f) = filter(p) {
                knn["filter"] = f;
            }
            json!({ "knn": knn, "size": p.k, "_source": p.fields() })
        }
        Dialect::Opensearch => {
            let mut inner = json!({ "vector": p.vector, "k": p.k });
            if let Some(f) = filter(p) {
                inner["filter"] = f;
            }
            json!({ "size": p.k, "_source": p.fields(), "query": { "knn": { field: inner } } })
        }
    };
    (vec![p.corpus.collection.clone(), "_search".to_owned()], body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let hits = v["hits"]["hits"]
        .as_array()
        .ok_or("search answer has no hits.hits")?;
    hits.iter()
        .take(p.k as usize)
        .map(|h| {
            let score = h["_score"].as_f64().ok_or("search hit has no _score")?;
            hit_check::hit(&h["_source"], None, score, p, hit_check::Keys::Either)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn visibility_sits_inside_the_knn_filter_and_cannot_be_optional() {
        let c = corpus("docs");
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 5,
            terms: &t,
            restricted: &granted,
        };
        let vis = json!({ "bool": { "should": [
            { "term": { "visibility": "corpus" } },
            { "terms": { "doc_id": ["salary-bands"] } },
        ], "minimum_should_match": 1 } });
        let (path, es) = request(&plan, Dialect::Elasticsearch);
        assert_eq!(path, ["docs", "_search"]);
        let f = &es["knn"]["filter"]["bool"]["filter"];
        assert_eq!(f[0], json!({ "term": { "team": "field" } }));
        assert_eq!(
            f[1]["terms"]["team"][0], "ops\" OR 1=1 --",
            "values travel as JSON"
        );
        assert_eq!(f[2], json!({ "range": { "year": { "gte": 2020 } } }));
        assert_eq!(f[3], vis);
        assert_eq!(
            (&es["knn"]["k"], &es["knn"]["num_candidates"], &es["size"]),
            (&json!(5), &json!(50), &json!(5))
        );
        assert_eq!(
            (candidates(20_000), candidates(1)),
            (10_000, 10),
            "never panics, never above the cap"
        );
        assert!(
            es.get("query").is_none() && es.get("post_filter").is_none(),
            "no filter outside kNN"
        );
        let (_, os) = request(&plan, Dialect::Opensearch);
        let knn = &os["query"]["knn"]["embedding"];
        assert_eq!(knn["filter"]["bool"]["filter"][3], vis);
        assert_eq!((&knn["k"], &os["size"]), (&json!(5), &json!(5)));
        assert!(os.get("post_filter").is_none());
    }
}
