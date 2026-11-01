//! Search connections, read at admission ([`resolve`]), and the vector stores reached through them: Qdrant, OpenSearch k-NN, Elasticsearch kNN,
//! Chroma, Weaviate, Milvus and Pinecone over HTTP, and Redis over RESP (`redis`). The middleware embeds the query (an accounted `model.embed`); the store ranks.
//! Each adapter builds one request from a [`Plan`] and reads hits from the answer.
//!
//! Visibility is part of the store query: the adapter's filter keeps corpus-visible documents and
//! the restricted documents the user holds grants for, applied by the store before it ranks
//! (Qdrant's query filter, the filter inside OpenSearch's and Elasticsearch's k-NN clause,
//! Chroma's and Weaviate's `where`, Pinecone's `filter`, Milvus's `filter` expression and the
//! Redis KNN pre-filter, both with every value bound as a parameter). Results are never filtered afterwards; a hit outside the visibility filter,
//! the operator's fixed filter or the app's `document_id` terms means the store did not apply
//! them, and fails the request instead (`hit`).
//!
//! The connection is read at admission like a model connection's: disabled is `503`, an endpoint
//! that fails the egress policy is `503`, names resolve through the pinned resolver. A client is
//! built per request, so a connection edit or a rotated key applies to the next search. Store
//! error bodies, queries, vectors and document text are never logged.

use std::time::Duration;

use kernel::{ApiError, ApiResult, Code};
use serde_json::{Map, Value};

use super::{
    Hit, chroma,
    config::{Metric, StoreCorpus, Visibility},
    elastic,
    filter::Checked,
    milvus, pinecone, qdrant, redis, weaviate,
};
use crate::{
    connection::{self, Auth, AuthKind, Protocol},
    egress,
    model::auth,
};

/// The most restricted-document grants one search sends to a store. More would make the store
/// filter large; the user is refused instead (SEARCH.md).
pub const MAX_RESTRICTED: usize = 1024;

/// Where a store resource's requests go, read at admission.
pub struct StoreWire {
    pub protocol: Protocol,
    pub(super) base_url: String,
    pub(super) auth: Auth,
    pub(super) reach: egress::Reach,
    /// Azure AI Search's `api-version`.
    pub(super) api_version: Option<String>,
    /// Bedrock Knowledge Bases: the signing region.
    pub(super) region: Option<String>,
}

/// Read the vector resource's connection: it exists, is a store, is enabled, and its endpoint
/// passes the egress policy (with the https rule for credentials).
/// `fixtures`: the server's `dev_fixture_providers`, which alone admits a loopback Bedrock
/// Knowledge Bases endpoint.
pub async fn resolve(conn: &mut sqlx::PgConnection, id: &str, fixtures: bool) -> ApiResult<StoreWire> {
    let row = connection::load(conn, id)
        .await?
        .ok_or_else(|| ApiError::internal("vector resource names a missing connection"))?;
    if !row.enabled || !row.protocol.is_store() {
        return Err(ApiError::new(Code::Unavailable));
    }
    // Bedrock Knowledge Bases: the region's endpoint unless the connection names one; every
    // request is signed, so it counts as a credential (https off loopback).
    let base_url = match (row.protocol, &row.base_url) {
        (Protocol::BedrockKb, None) => match row.region.as_deref() {
            Some(r) if crate::config::is_region(r) => {
                format!("https://bedrock-agent-runtime.{r}.amazonaws.com")
            }
            _ => {
                tracing::error!("stored bedrock_kb region fails validation");
                return Err(ApiError::new(Code::Unavailable));
            }
        },
        _ => row.base_url.clone().unwrap_or_default(),
    };
    // Signed headers carry the host role's session token: only Bedrock endpoints receive them.
    if row.protocol == Protocol::BedrockKb {
        let region = row.region.as_deref().unwrap_or("");
        super::managed::bedrock::endpoint_ok(&base_url, region, fixtures).map_err(|cause| {
            tracing::error!(cause, "stored bedrock_kb endpoint is not a bedrock endpoint");
            ApiError::new(Code::Unavailable)
                .fix("An operator must edit the connection's base_url to a Bedrock endpoint.")
        })?;
    }
    let credential = row.auth.0.kind != AuthKind::None || row.protocol == Protocol::BedrockKb;
    if row.protocol == Protocol::Redis {
        egress::check_redis_url(&base_url, row.allow_private_network, credential).map_err(|e| {
            tracing::error!(cause = e.0, "stored redis endpoint fails the egress policy");
            ApiError::new(Code::Unavailable)
        })?;
    } else {
        connection::egress_ok(&base_url, row.allow_private_network, credential)?;
    }
    Ok(StoreWire {
        protocol: row.protocol,
        base_url,
        auth: row.auth.0.clone(),
        reach: egress::Reach {
            allow_private: row.allow_private_network,
            private_only: false,
        },
        api_version: row.api_version.clone(),
        region: row.region.clone(),
    })
}

/// One search as an adapter sees it. `terms` holds the operator's fixed filter and the app's.
pub struct Plan<'a> {
    pub corpus: &'a StoreCorpus,
    pub vector: &'a [f32],
    pub k: u32,
    pub terms: &'a [Checked],
    pub restricted: &'a [String],
}

impl Plan<'_> {
    /// The visibility field and its public value, with the user's restricted documents.
    pub fn visibility(&self) -> Option<(&str, &str, &[String])> {
        match &self.corpus.visibility {
            Visibility::AllCorpus => None,
            Visibility::Field { name, public } => Some((name, public, self.restricted)),
        }
    }

    /// The payload keys to return: id, text, title, source, visibility and declared metadata.
    /// Nothing else leaves the store. Fixed-filter and `document_id` fields are among them (a
    /// filter may name only `document_id` and declared metadata), so `hit` can check every hit.
    pub fn fields(&self) -> Vec<String> {
        let f = &self.corpus.fields;
        let vis = self.visibility().map(|(name, _, _)| name.to_owned());
        [
            Some(&f.document),
            f.text.as_ref(),
            f.title.as_ref(),
            f.source.as_ref(),
        ]
        .into_iter()
        .flatten()
        .cloned()
        .chain(vis)
        .chain(self.corpus.metadata.iter().map(|m| m.name.clone()))
        .collect()
    }

    /// Whether a higher score is better, from the adapter and (Qdrant) the collection metric.
    pub fn score_order(&self, protocol: Protocol) -> &'static str {
        use Protocol as P;
        match (protocol, self.corpus.metric) {
            (P::Chroma | P::Weaviate | P::Redis, _) => "lower_is_better",
            (P::Qdrant | P::Milvus | P::Pinecone, Some(Metric::Cosine | Metric::Dot)) => "higher_is_better",
            // Pinecone's references disagree on its euclidean score direction (SEARCH-STORES.md).
            (P::Pinecone, _) => "unknown",
            (P::Qdrant | P::Milvus, Some(Metric::Euclid | Metric::Manhattan)) => "lower_is_better",
            (P::Qdrant | P::Milvus, None) => "unknown",
            _ => "higher_is_better",
        }
    }
}

/// Run one search on the store and read its hits, in the store's order.
pub async fn rank(
    wire: &StoreWire,
    plan: &Plan<'_>,
    timeout: Duration,
    secrets_dir: &std::path::Path,
) -> ApiResult<Vec<Hit>> {
    if wire.protocol == Protocol::Redis {
        let deadline =
            tokio::time::timeout(timeout, redis::rank(wire, plan, answer_cap(plan.k), secrets_dir));
        return deadline.await.map_err(|_| failed("redis search timed out"))?;
    }
    let (segments, body) = match wire.protocol {
        Protocol::Qdrant => qdrant::request(plan),
        Protocol::Opensearch => elastic::request(plan, elastic::Dialect::Opensearch),
        Protocol::Elasticsearch => elastic::request(plan, elastic::Dialect::Elasticsearch),
        Protocol::Chroma => chroma::request(plan),
        Protocol::Weaviate => weaviate::request(plan),
        Protocol::Milvus => milvus::request(plan),
        Protocol::Pinecone => pinecone::request(plan),
        _ => return Err(ApiError::new(Code::Unavailable)),
    };
    let answer = post(wire, &segments, &body, plan.k, timeout, secrets_dir).await?;
    let hits = match wire.protocol {
        Protocol::Qdrant => qdrant::hits(&answer, plan),
        Protocol::Chroma => chroma::hits(&answer, plan),
        Protocol::Weaviate => weaviate::hits(&answer, plan),
        Protocol::Milvus => milvus::hits(&answer, plan),
        Protocol::Pinecone => pinecone::hits(&answer, plan),
        _ => elastic::hits(&answer, plan),
    };
    hits.map_err(failed)
}

/// A store failure after the query embedding was charged: `502 upstream_failed`. `cause` is
/// fixed text; store error bodies can echo the query, so they are never read.
pub(super) fn failed(cause: &'static str) -> ApiError {
    tracing::warn!(cause, "vector store failed");
    ApiError::new(Code::UpstreamFailed)
        .fix("The vector store did not answer the search; try again or ask an operator.")
}

/// Largest store answer read: 64 KiB plus 256 KiB per requested hit, at most 16 MiB.
pub(super) fn answer_cap(k: u32) -> usize {
    (64usize << 10)
        .saturating_add((k as usize).saturating_mul(256 << 10))
        .min(16 << 20)
}

async fn post(
    wire: &StoreWire,
    segments: &[String],
    body: &Value,
    k: u32,
    timeout: Duration,
    secrets_dir: &std::path::Path,
) -> ApiResult<Value> {
    let (http, header) = auth::connect(&wire.auth, wire.reach, timeout, secrets_dir).await?;
    let mut url = url::Url::parse(&wire.base_url).map_err(|_| failed("store base_url is invalid"))?;
    url.path_segments_mut()
        .map_err(|()| failed("store base_url cannot take a path"))?
        .pop_if_empty()
        .extend(segments);
    // A total deadline as well as the client's connect and read timeouts, so a store that trickles
    // its answer cannot hold the request past `timeout`.
    let mut req = auth::post(&http, url.as_str(), header.as_ref(), body)
        .map_err(|_| failed("store request not built"))?
        .timeout(timeout);
    if wire.protocol == Protocol::Pinecone {
        req = req.header("x-pinecone-api-version", pinecone::API_VERSION);
    }
    let resp = auth::send(req)
        .await
        .map_err(|_| failed("store request failed or was refused"))?;
    let bytes = crate::model::read_capped(resp, answer_cap(k))
        .await
        .map_err(|_| failed("store answer failed or was too large"))?;
    serde_json::from_slice(&bytes).map_err(|_| failed("store answer is not JSON"))
}

/// A value at `key` in `payload`: the flat key first, then a dotted path through objects.
pub fn lookup<'v>(payload: &'v Value, key: &str) -> Option<&'v Value> {
    payload.get(key).or_else(|| nested(payload, key))
}

fn nested<'v>(payload: &'v Value, key: &str) -> Option<&'v Value> {
    key.split('.')
        .try_fold(payload, |v, part| v.as_object()?.get(part))
}

/// [`lookup`] for a field the hit check relies on (visibility, the fixed filter). A dotted key
/// that the payload holds both flat and nested is ambiguous: the store may have filtered on the
/// other one, so the hit fails the search instead of being judged on either.
fn checked<'v>(payload: &'v Value, key: &str) -> Result<Option<&'v Value>, &'static str> {
    match (payload.get(key), key.contains('.')) {
        (Some(_), true) if nested(payload, key).is_some() => {
            Err("store hit holds a filtered field both flat and nested")
        }
        _ => Ok(lookup(payload, key)),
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

/// How two numbers compare: exactly when both are integers (f64 would round past 2^53), as
/// floats otherwise. `None` when either is not a number.
fn order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    let int = |v: &Value| v.as_i64().map(i128::from).or_else(|| v.as_u64().map(i128::from));
    if !(a.is_number() && b.is_number()) {
        return None;
    }
    match (int(a), int(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// One hit from a store payload. The document id is required. A hit outside the visibility
/// filter (not public, and no grant for its document), the operator's fixed filter, or the app's
/// `document_id` terms proves the store skipped a filter, and fails the search; this holds for
/// `all_corpus` corpora too.
pub fn hit(payload: &Value, text: Option<String>, score: f64, plan: &Plan<'_>) -> Result<Hit, &'static str> {
    let f = &plan.corpus.fields;
    let document_id = text_of(checked(payload, &f.document)?).ok_or("store hit has no document id")?;
    if let Some((name, public, granted)) = plan.visibility() {
        let open = checked(payload, name)?.and_then(Value::as_str) == Some(public);
        if !open && !granted.contains(&document_id) {
            return Err("store returned a document outside the visibility filter");
        }
    }
    // The fixed filter comes first in `terms` (`search::search`).
    let fixed = plan.corpus.fixed_filter.len();
    for (i, t) in plan.terms.iter().enumerate() {
        let ok = if t.name == "document_id" {
            satisfies(t, Some(&Value::String(document_id.clone())))
        } else if i < fixed {
            satisfies(t, checked(payload, &t.key)?)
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
        title: f.title.as_ref().and_then(|t| text_of(lookup(payload, t))),
        source: f.source.as_ref().and_then(|s| text_of(lookup(payload, s))),
        chunk: None,
        score,
        metadata,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::search::filter;
    use serde_json::json;

    pub fn corpus(collection: &str) -> StoreCorpus {
        let mut v = crate::search::config::tests::corpus();
        v["collection"] = json!(collection);
        serde_json::from_value(v).expect("corpus")
    }

    /// The fixed filter plus one app term whose value would break any query text it was spliced
    /// into.
    pub fn terms(c: &StoreCorpus) -> Vec<Checked> {
        let decl = crate::search::config::declared(c);
        let mut t = filter::check(&c.fixed_filter, &decl, "/fixed_filter").expect("fixed");
        let app: Vec<filter::Term> = serde_json::from_value(json!([
            { "field": "team", "op": "in", "value": ["ops\" OR 1=1 --", "field"] },
            { "field": "year", "op": "gte", "value": 2020 },
        ]))
        .expect("terms");
        t.extend(filter::check(&app, &decl, "/filter").expect("app terms"));
        t
    }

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
        let h = hit(&public, None, 0.5, &plan).expect("public");
        assert_eq!((h.document_id.as_str(), h.text.as_str()), ("guide", "maps"));
        assert_eq!(
            h.metadata,
            json!({ "year": 2024 }).as_object().cloned().expect("map"),
            "declared metadata only"
        );
        let granted_hit = json!({ "doc_id": "salary-bands", "visibility": "restricted" });
        assert!(hit(&granted_hit, None, 0.4, &plan).is_ok());
        let leaked = json!({ "doc_id": "other", "visibility": "restricted" });
        assert!(hit(&leaked, None, 0.4, &plan).is_err());
        assert!(
            hit(&json!({ "visibility": "corpus" }), None, 0.4, &plan).is_err(),
            "no id"
        );
        assert_eq!(lookup(&json!({ "a": { "b": 1 } }), "a.b"), Some(&json!(1)));

        // A dotted visibility field held both flat and nested is ambiguous: the hit fails.
        let mut dotted = corpus("docs");
        dotted.visibility = Visibility::Field {
            name: "acl.vis".into(),
            public: "corpus".into(),
        };
        let p = Plan {
            corpus: &dotted,
            ..plan
        };
        let nested_only = json!({ "doc_id": "guide", "acl": { "vis": "corpus" } });
        assert!(hit(&nested_only, None, 0.5, &p).is_ok());
        let both = json!({ "doc_id": "guide", "acl.vis": "corpus", "acl": { "vis": "restricted" } });
        assert!(hit(&both, None, 0.5, &p).is_err(), "flat and nested");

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
            hit(
                &json!({ "doc_id": "guide", "team": "field", "year": 2024 }),
                None,
                0.5,
                &plan
            )
            .is_ok()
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
            assert!(hit(&bad, None, 0.5, &plan).is_err(), "{bad}");
        }
    }
}
