//! `search.query`: one operation for every search store. `POST /_mw/api/v1/search/{resource}/query`
//! takes `{corpus, query, k, filter}` and answers `{results: [{text, source, score, metadata}],
//! trace}`. `POST /_mw/api/v1/vector/{resource}/search` keeps its original body and answer on
//! pgvector (`vector.search`). Contract: docs/SEARCH.md.
//!
//! Both need the operation's three grants plus app and user corpus grants; restricted documents
//! need a user document grant, enforced by the store before ranking (pgvector's SQL `WHERE`, a
//! store's query filter: `store`, a managed service's filter: `managed`). On the vector tier
//! (`vector_tier`) the query embedding is an accounted `model.embed` on the corpus's embedding
//! resource, charged to the app's budget, so the app and user also need `model.embed` grants on
//! that resource. On the managed tier the service gets the query text, and the resource's
//! per-query price is reserved and settled instead. Queries, vectors and document text are never
//! logged.

pub mod chroma;
pub mod chunker;
pub mod config;
pub mod elastic;
mod execute;
pub mod filter;
pub mod hit_check;
pub mod managed;
pub mod milvus;
pub mod pgvector;
pub mod pinecone;
pub mod qdrant;
mod redis;
mod resp;
pub mod store;
mod vector_tier;
pub mod view;
pub mod weaviate;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    requests::{self, Ask},
    state::State,
};
use execute::{Target, search};
use filter::Term;

/// One ranked chunk, in the store's order.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub text: String,
    pub document_id: String,
    pub title: Option<String>,
    pub source: Option<String>,
    /// pgvector's chunk number; stores keep chunks as their own records.
    pub chunk: Option<i32>,
    pub score: f64,
    pub metadata: Map<String, Value>,
}

/// `search.query` request body.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryBody {
    corpus: String,
    query: String,
    k: u32,
    /// Terms, ANDed, on the fields the corpus declares (docs/SEARCH.md).
    #[serde(default)]
    filter: Vec<Term>,
}

/// The original `vector.search` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchBody {
    corpus: String,
    query: String,
    k: u32,
    #[serde(default)]
    filters: Filters,
}

#[derive(Deserialize, Default, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct Filters {
    /// Optional narrowing to these document ids. It can only remove matches.
    documents: Option<Vec<String>>,
}

/// What both routes ask for once their bodies are read.
struct Request {
    corpus: String,
    query: String,
    k: u32,
    filter: Vec<Term>,
    /// The original route's `filters.documents`, kept exactly (an empty list matches nothing).
    documents: Option<Vec<String>>,
}

/// A finished search: the hits and how they were ranked.
struct Found {
    request_id: uuid::Uuid,
    corpus: String,
    k: u32,
    hits: Vec<Hit>,
    /// `vector` (the middleware embeds the query) or `managed` (the service ranks the text).
    tier: &'static str,
    adapter: &'static str,
    score_order: &'static str,
    all_corpus: bool,
    usage: Value,
}

#[utoipa::path(post, path = "/_mw/api/v1/search/{resource}/query", tag = "search", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = QueryBody, responses((status = 200, description = "Results with sources, the trace and usage", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable, store failure or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn query(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(resource): PathArgs<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ask = Ask {
        ctx: &ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &resource,
        op: Operation::SearchQuery,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
    let parsed = crate::body::parse::<QueryBody>(&body, "search").map(|b| Request {
        corpus: b.corpus,
        query: b.query,
        k: b.k,
        filter: b.filter,
        documents: None,
    });
    respond(&state, &ask, &headers, parsed, found_view).await
}

fn found_view(f: Found) -> Value {
    let results: Vec<Value> = f.hits.iter().map(result_view).collect();
    json!({
        "request_id": f.request_id,
        "corpus": f.corpus,
        "results": results,
        "trace": {
            "tier": f.tier,
            "adapter": f.adapter,
            "score_order": f.score_order,
            "visibility": if f.all_corpus { "all_corpus" } else { "filtered_before_ranking" },
            "k_requested": f.k,
            "k_returned": f.hits.len(),
        },
        "usage": f.usage,
    })
}

/// Execute a governed search query on behalf of an MCP `tools/call` invocation.
pub(crate) async fn run_mcp_query(
    state: &State,
    ask: &Ask<'_>,
    corpus: String,
    query: String,
    k: u32,
    filter: Vec<Term>,
) -> ApiResult<Value> {
    let mut headers = HeaderMap::new();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let idem = format!("v1.{now}.{}", ask.ctx.id.simple());
    if let Ok(val) = idem.parse() {
        headers.insert("idempotency-key", val);
    }
    let req = Request {
        corpus,
        query,
        k,
        filter,
        documents: None,
    };
    match search(state, ask, &headers, req).await {
        Ok(Ok(found)) => Ok(found_view(found)),
        Ok(Err(_duplicate)) => Err(ApiError::new(Code::Conflict)),
        Err(e) => Err(requests::refused(&state.kernel.db, &state.metrics, ask, e).await),
    }
}

#[utoipa::path(post, path = "/_mw/api/v1/vector/{resource}/search", tag = "vector", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = SearchBody, responses((status = 200, description = "Matches with usage (pgvector; the original answer)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn handler(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(resource): PathArgs<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ask = Ask {
        ctx: &ctx,
        app: &app.app_id,
        principal: app.session.principal.id,
        resource: &resource,
        op: Operation::VectorSearch,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
    let parsed = crate::body::parse_plain::<SearchBody>(&body, "search").map(|b| Request {
        corpus: b.corpus,
        query: b.query,
        k: b.k,
        filter: vec![],
        documents: b.filters.documents,
    });
    respond(&state, &ask, &headers, parsed, |f| {
        let matches: Vec<Value> = f
            .hits
            .iter()
            .map(|h| {
                json!({ "document_id": h.document_id, "title": h.title, "source_ref": h.source,
                        "chunk": h.chunk, "text": h.text, "score": h.score })
            })
            .collect();
        json!({ "request_id": f.request_id, "corpus": f.corpus, "matches": matches, "usage": f.usage })
    })
    .await
}

fn result_view(h: &Hit) -> Value {
    json!({
        "text": h.text,
        "source": { "document_id": h.document_id, "title": h.title, "uri": h.source, "chunk": h.chunk },
        "score": h.score,
        "metadata": h.metadata,
    })
}

async fn respond(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    parsed: ApiResult<Request>,
    view: impl FnOnce(Found) -> Value,
) -> Response {
    let result = match parsed {
        Ok(r) => search(state, ask, headers, r).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(Ok(found)) => Json(view(found)).into_response(),
        Ok(Err(duplicate)) => duplicate,
        // An admitted row was closed by `search`; a refusal before admission is recorded here.
        Err(e) => requests::refused(&state.kernel.db, &state.metrics, ask, e)
            .await
            .into_response(),
    }
}
