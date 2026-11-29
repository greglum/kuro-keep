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
    sha256_hex,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    config::ResourceConfig,
    paid,
    requests::{self, Ask},
    state::{Client, State},
};
use filter::{Checked, Op, Term};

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

/// Where one corpus lives once the grants passed.
enum Target {
    Pgvector {
        pool: sqlx::PgPool,
        schema: String,
    },
    Store {
        wire: store::StoreWire,
        corpus: Box<config::StoreCorpus>,
    },
}

/// `Ok(Err(response))` is an idempotent replay of an earlier answer.
async fn search(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    b: Request,
) -> ApiResult<Result<Found, Response>> {
    let limits = &state.kernel.config.limits;
    let chars = b.query.chars().count();
    if b.corpus.is_empty() || b.corpus.len() > 64 {
        return Err(ApiError::validation("corpus and query are required and bounded")
            .field("/corpus")
            .fix("Send a corpus id from GET /_mw/api/v1/app."));
    }
    if chars == 0 || chars > limits.model_max_input_chars {
        return Err(ApiError::validation("corpus and query are required and bounded")
            .field("/query")
            .fix(format!(
                "Send a query of 1-{} characters.",
                limits.model_max_input_chars
            )));
    }
    let queue = paid::gate(state)?;
    let key = paid::key(state, headers)?;

    let db = &state.kernel.db;
    let mut tx = db.begin().await?;
    let admitted = requests::admit_in(&mut tx, ask).await?;
    let ResourceConfig::Vector(vcfg) = admitted.config.clone() else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let granted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_corpus_grants WHERE app_id = $1 AND resource_id = $3 AND corpus = $4)
            AND (EXISTS (SELECT 1 FROM user_corpus_grants WHERE principal_id = $2 AND resource_id = $3 AND corpus = $4)
                 OR EXISTS (SELECT 1 FROM group_members gm
                              JOIN group_corpus_grants gc ON gc.group_id = gm.group_id
                             WHERE gm.principal_id = $2 AND gc.resource_id = $3 AND gc.corpus = $4))",
    )
    .bind(ask.app)
    .bind(ask.principal)
    .bind(ask.resource)
    .bind(&b.corpus)
    .fetch_one(&mut *tx)
    .await?;
    if !granted {
        return Err(ApiError::new(Code::Forbidden)
            .field("/corpus")
            .fix("Ask an operator for app and user corpus grants on this corpus."));
    }
    let restricted: Vec<String> = sqlx::query_scalar(
        "SELECT document_id FROM document_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3",
    )
    .bind(ask.principal)
    .bind(ask.resource)
    .bind(&b.corpus)
    .fetch_all(&mut *tx)
    .await?;
    // A store connection is read here, before anything is reserved: disabled is `503`.
    let store_wire = match &vcfg.connection {
        Some(id) => Some(store::resolve(&mut tx, id, state.kernel.config.dev_fixture_providers).await?),
        None => None,
    };
    tx.commit().await?;
    // The request row is committed `started`: from here `row` is its one owner. It closes the row
    // if this future is dropped (the client gone, or the request timeout) while the route, the
    // reservation, the embedding or the ranking runs, and otherwise once with the result below.
    // Managed search hands it to its owner task.
    let mut row = requests::OpenRow::new(state, ask.ctx.id);
    let start_ns = crate::telemetry::Telemetry::now_unix_nano();
    let search_trace = ask.ctx.trace.child();
    let inner_ctx = kernel::context::RequestCtx {
        trace: search_trace.clone(),
        ..ask.ctx.clone()
    };
    let inner_ask = Ask {
        ctx: &inner_ctx,
        ..*ask
    };
    let corpus_name = b.corpus.clone();
    let mut telemetry_owned = false;
    let result: ApiResult<Result<Found, Response>> = async {
        let ask = &inner_ask;
        let rev = admitted.snapshot.resource_revision;
        let (target, meta, declared) = match (vcfg.pgvector(), store_wire) {
            (Some((_, schema)), None) => {
                let Client::Pool(pool) = state.client(ask.resource, rev, &admitted.config).await? else {
                    return Err(ApiError::internal("vector resource built a non-pool client"));
                };
                crate::ingest::store::check_store_readable(
                    &state.kernel.db,
                    &pool,
                    schema,
                    ask.resource,
                )
                .await?;
                let meta = pgvector::corpus_meta(&pool, schema, &b.corpus)
                    .await?
                    .ok_or_else(|| ApiError::new(Code::NotFound))?;
                let schema = schema.to_owned();
                (
                    Target::Pgvector { pool, schema },
                    Some(meta),
                    pgvector::declared(),
                )
            }
            (None, Some(wire)) => {
                if ask.op == Operation::VectorSearch {
                    return Err(ApiError::new(Code::UnsupportedCapability)
                        .fix("Search this store with POST /_mw/api/v1/search/{resource}/query."));
                }
                let corpus = vcfg
                    .corpora
                    .iter()
                    .find(|c| c.id == b.corpus)
                    .cloned()
                    .ok_or_else(|| ApiError::new(Code::NotFound))?;
                let declared = config::declared(&corpus);
                // A managed service embeds (or not) itself: no query embedding, no meta.
                let meta = match wire.protocol.is_managed() {
                    true => None,
                    false => Some(vector_tier::store_meta(&corpus)?),
                };
                let corpus = Box::new(corpus);
                (Target::Store { wire, corpus }, meta, declared)
            }
            _ => return Err(ApiError::internal("vector resource has neither form")),
        };
        let max_k = vcfg
            .max_matches
            .unwrap_or(limits.vector_max_matches)
            .min(limits.vector_max_matches)
            .min(if meta.is_none() { managed::MAX_K } else { u32::MAX });
        if b.k == 0 || b.k > max_k {
            return Err(ApiError::validation(format!("k must be 1-{max_k}"))
                .field("/k")
                .fix(format!("Use a k from 1 to {max_k}.")));
        }
        let mut terms = filter::check(&b.filter, &declared, "/filter")?;
        if let Some(docs) = &b.documents {
            // The filter language's caps; an empty list stays allowed (it matches nothing).
            if docs.len() > filter::MAX_IN || docs.iter().any(|d| d.chars().count() > filter::MAX_STRING) {
                return Err(ApiError::validation("filters.documents is too large")
                    .field("/filters/documents")
                    .fix(format!(
                        "Send at most {} document ids of at most {} characters each.",
                        filter::MAX_IN,
                        filter::MAX_STRING
                    )));
            }
            terms.push(Checked {
                name: "document_id".into(),
                key: "id".into(),
                op: Op::In,
                values: docs.iter().map(|d| json!(d)).collect(),
            });
        }
        // The idempotency hash covers the request's own terms, not the operator's fixed filter.
        let filter_key: Vec<_> = terms.iter().map(|t| (&t.name, t.op.as_str(), &t.values)).collect();
        let input_hash = sha256_hex(format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            ask.op.as_str(),
            ask.resource,
            b.corpus,
            b.k,
            json!(filter_key),
            b.query
        ));
        if let Target::Store { corpus, .. } = &target {
            let all_corpus = corpus.visibility == config::Visibility::AllCorpus;
            if !all_corpus && restricted.len() > store::MAX_RESTRICTED {
                return Err(ApiError::new(Code::Unavailable).fix(
                    "You hold more restricted-document grants on this corpus than a store search can send; ask an operator.",
                ));
            }
            // Checked on save; checked again so a stored revision cannot widen what it sends.
            let fixed = filter::check(&corpus.fixed_filter, &declared, "/fixed_filter")
                .map_err(|_| ApiError::internal("stored fixed filter fails its rules"))?;
            terms.splice(0..0, fixed);
        }

        match (target, meta) {
            (Target::Store { wire, corpus }, None) => {
                let price = vcfg
                    .micros_per_query
                    .ok_or_else(|| ApiError::internal("managed search resource has no price"))?;
                let otel = crate::telemetry::record::SearchSpanCtx::new(
                    ask,
                    &search_trace,
                    view::adapter(wire.protocol),
                    &corpus_name,
                    start_ns,
                );
                let ready = managed::Ready {
                    key,
                    queue,
                    revision: rev,
                    price,
                    query: b.query,
                    k: b.k,
                    terms,
                    input_hash,
                    restricted,
                    otel,
                    wire,
                    corpus,
                };
                managed::run(state, ask, ready, &mut row, &mut telemetry_owned).await
            }
            (target, Some(meta)) => {
                let ready = vector_tier::Ready {
                    key,
                    queue,
                    corpus: b.corpus,
                    query: b.query,
                    k: b.k,
                    terms,
                    input_hash,
                    restricted,
                    target,
                    meta,
                };
                vector_tier::run(state, ask, ready).await
            }
            _ => Err(ApiError::internal("a pgvector corpus has no embedding metadata")),
        }
    }
    .await;
    if !telemetry_owned {
        let (provider, hits, err) = match &result {
            Ok(Ok(f)) => (f.adapter, Some(f.hits.len()), None),
            Ok(Err(_)) => ("duplicate", None, None),
            Err(e) => ("unknown", None, Some(e.code.as_str())),
        };
        state.telemetry.record_search(
            &search_trace,
            ask.op.as_str(),
            provider,
            ask.app,
            ask.resource,
            &corpus_name,
            ask.ctx.id,
            start_ns,
            hits,
            None,
            err,
        );
    }
    row.finish(match &result {
        Ok(Ok(_)) => "ok",
        Ok(Err(_)) => "duplicate",
        Err(e) => e.code.as_str(),
    })
    .await;
    result
}
