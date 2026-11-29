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
//! them, and fails the request instead (`hit_check::hit`).
//!
//! The connection is read at admission like a model connection's: disabled is `503`, an endpoint
//! that fails the egress policy is `503`, names resolve through the pinned resolver. A client is
//! built per request, so a connection edit or a rotated key applies to the next search. Store
//! error bodies, queries, vectors and document text are never logged.

use std::time::Duration;

use kernel::{ApiError, ApiResult, Code};
use serde_json::Value;

use super::{
    Hit, chroma,
    config::{Metric, StoreCorpus, Visibility},
    elastic,
    filter::Checked,
    hit_check, milvus, pinecone, qdrant, redis, weaviate,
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
#[derive(PartialEq, Eq)]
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
    /// filter may name only `document_id` and declared metadata), so `hit_check::hit` can check every hit.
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

/// Hits from an answer that holds them as an array at `list`, each with its score at `score` and
/// its record at `record` (JSON pointers; `""` is the hit itself), checked by `hit_check::hit`.
pub(super) fn hits_at(
    v: &Value,
    (list, score, record): (&str, &str, &str),
    keys: hit_check::Keys,
    p: &Plan<'_>,
) -> Result<Vec<Hit>, &'static str> {
    let items = v
        .pointer(list)
        .and_then(Value::as_array)
        .ok_or("store answer has no hit list")?;
    items
        .iter()
        .take(p.k as usize)
        .map(|h| {
            let s = h
                .pointer(score)
                .and_then(Value::as_f64)
                .ok_or("store hit has no score")?;
            hit_check::hit(h.pointer(record).unwrap_or(&Value::Null), None, s, p, keys)
        })
        .collect()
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
}
