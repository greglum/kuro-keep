//! `search.query`: one operation for every search store. `POST /_mw/api/v1/search/{resource}/query`
//! takes `{corpus, query, k, filter}` and answers `{results: [{text, source, score, metadata}],
//! trace}`. `POST /_mw/api/v1/vector/{resource}/search` keeps its original body and answer on
//! pgvector (`vector.search`). Contract: docs/SEARCH.md.
//!
//! Both need the operation's three grants plus app and user corpus grants; restricted documents
//! need a user document grant, enforced by the store before ranking (pgvector's SQL `WHERE`, a
//! store's query filter: `store`). The query embedding is an accounted `model.embed` on the
//! corpus's embedding resource, charged to the app's budget, so the app and user also need
//! `model.embed` grants on that resource. Queries, vectors and document text are never logged.

pub mod chroma;
pub mod config;
pub mod elastic;
pub mod filter;
pub mod milvus;
pub mod pgvector;
pub mod pinecone;
pub mod qdrant;
mod redis;
mod resp;
pub mod store;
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
    accounting::text_tokens,
    body::Keys,
    config::{ModelConfig, ResourceConfig},
    embed,
    model::EmbedPurpose,
    paid::{self, Spec},
    requests::{self, Ask},
    state::{Client, State},
};
use filter::{Checked, Op, Term};
use pgvector::CorpusMeta;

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
struct QueryBody {
    corpus: String,
    query: String,
    k: u32,
    /// Terms, ANDed, on the fields the corpus declares (docs/SEARCH.md).
    #[serde(default)]
    filter: Vec<Term>,
}

const QUERY_KEYS: Keys = Keys::Obj(&[
    ("corpus", Keys::Any),
    ("query", Keys::Any),
    ("k", Keys::Any),
    ("filter", Keys::Any),
]);

/// The original `vector.search` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SearchBody {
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
    };
    let parsed = crate::body::parse::<QueryBody>(&body, &QUERY_KEYS, "search").map(|b| Request {
        corpus: b.corpus,
        query: b.query,
        k: b.k,
        filter: b.filter,
        documents: None,
    });
    respond(&state, &ask, &headers, parsed, |f| {
        let results: Vec<Value> = f.hits.iter().map(result_view).collect();
        json!({
            "request_id": f.request_id,
            "corpus": f.corpus,
            "results": results,
            "trace": {
                "tier": "vector",
                "adapter": f.adapter,
                "score_order": f.score_order,
                "visibility": if f.all_corpus { "all_corpus" } else { "filtered_before_ranking" },
                "k_requested": f.k,
                "k_returned": f.hits.len(),
            },
            "usage": f.usage,
        })
    })
    .await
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
    };
    let parsed = crate::body::parse::<SearchBody>(&body, &Keys::Any, "search").map(|b| Request {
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
        Err(e) => {
            // The request row may already exist (admitted, then failed); close it once.
            requests::finish(&state.kernel.db, ask.ctx.id, e.code.as_str()).await;
            requests::refused(&state.kernel.db, ask, e).await.into_response()
        }
    }
}

/// The embedding resource's revision must match what the corpus was embedded with.
fn compatible(meta: &CorpusMeta, m: &ModelConfig) -> ApiResult<()> {
    let ok = m.embed.as_ref().is_some_and(|e| {
        e.model == meta.embedding_model
            && e.version == meta.model_version
            && i64::from(e.dimensions) == i64::from(meta.dimension)
    });
    if ok {
        Ok(())
    } else {
        Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "The corpus embeddings do not match the embedding resource's model, version or dimension.",
        ))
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
            AND EXISTS (SELECT 1 FROM user_corpus_grants WHERE principal_id = $2 AND resource_id = $3 AND corpus = $4)",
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
        Some(id) => Some(store::resolve(&mut tx, id).await?),
        None => None,
    };
    tx.commit().await?;

    let rev = admitted.snapshot.resource_revision;
    let (target, meta, declared) = match (vcfg.pgvector(), store_wire) {
        (Some((_, schema)), None) => {
            let Client::Pool(pool) = state.client(ask.resource, rev, &admitted.config).await? else {
                return Err(ApiError::internal("vector resource built a non-pool client"));
            };
            let meta = pgvector::corpus_meta(&pool, schema, &b.corpus)
                .await?
                .ok_or_else(|| ApiError::new(Code::NotFound))?;
            let schema = schema.to_owned();
            (Target::Pgvector { pool, schema }, meta, pgvector::declared())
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
            let meta = CorpusMeta {
                embedding_resource: corpus.embedding_resource.clone(),
                embedding_model: corpus.embedding_model.clone(),
                model_version: corpus.model_version.clone(),
                dimension: i32::try_from(corpus.dimension).unwrap_or(i32::MAX),
            };
            let declared = config::declared(&corpus);
            let corpus = Box::new(corpus);
            (Target::Store { wire, corpus }, meta, declared)
        }
        _ => return Err(ApiError::internal("vector resource has neither form")),
    };
    let max_k = vcfg
        .max_matches
        .unwrap_or(limits.vector_max_matches)
        .min(limits.vector_max_matches);
    if b.k == 0 || b.k > max_k {
        return Err(ApiError::validation(format!("k must be 1-{max_k}"))
            .field("/k")
            .fix(format!("Use a k from 1 to {max_k}.")));
    }
    let mut terms = filter::check(&b.filter, &declared, "/filter")?;
    if let Some(docs) = &b.documents {
        terms.push(Checked {
            name: "document_id".into(),
            key: "id".into(),
            op: Op::In,
            values: docs.iter().map(|d| json!(d)).collect(),
        });
    }
    // The idempotency hash covers the request's own terms, not the operator's fixed filter.
    let filter_key: Vec<(String, &str, Vec<Value>)> = terms
        .iter()
        .map(|t| (t.name.clone(), t.op.as_str(), t.values.clone()))
        .collect();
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

    // The query embedding is authorized as `model.embed` for this app and user, and checked
    // against the corpus before anything is reserved.
    let mut tx = db.begin().await?;
    let spec = Spec {
        resource: &meta.embedding_resource,
        op: Operation::ModelEmbed,
        input_hash: sha256_hex(format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            ask.op.as_str(),
            ask.resource,
            b.corpus,
            b.k,
            json!(filter_key),
            b.query
        )),
        input_tokens: text_tokens([b.query.as_str()]),
        max_tokens: 0,
    };
    let paid = paid::reserve_in(
        &mut tx,
        state,
        ask,
        &key,
        spec,
        |m, _| compatible(&meta, m),
        queue,
    )
    .await?;
    tx.commit().await?;
    let ticket = match paid.ticket(db, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(Err(duplicate)),
    };
    let id = ticket.request_id;
    let embedded = embed::run(state, ticket, vec![b.query.clone()], EmbedPurpose::Query, false).await?;
    let qvec = embedded
        .result
        .vectors
        .first()
        .ok_or_else(|| ApiError::new(Code::UpstreamFailed))?;
    let (hits, adapter, score_order, all_corpus) = match &target {
        Target::Pgvector { pool, schema } => {
            let documents = pgvector::allowed_documents(&terms);
            let rank = pgvector::Rank {
                schema,
                corpus: &b.corpus,
                restricted: &restricted,
                documents: documents.as_deref(),
                qvec,
                dimension: meta.dimension,
                k: b.k,
                timeout_ms: limits.sql_timeout_ms,
            };
            (
                pgvector::rank(pool, rank).await?,
                "pgvector",
                "higher_is_better",
                false,
            )
        }
        Target::Store { wire, corpus } => {
            let plan = store::Plan {
                corpus,
                vector: qvec,
                k: b.k,
                terms: &terms,
                restricted: &restricted,
            };
            let timeout = std::time::Duration::from_millis(limits.sql_timeout_ms);
            let secrets = &state.kernel.config.connection_secrets_dir;
            let hits = store::rank(wire, &plan, timeout, secrets).await?;
            let all = corpus.visibility == config::Visibility::AllCorpus;
            (
                hits,
                view::adapter(wire.protocol),
                plan.score_order(wire.protocol),
                all,
            )
        }
    };
    requests::finish(db, id, "ok").await;
    Ok(Ok(Found {
        request_id: id,
        corpus: b.corpus,
        k: b.k,
        hits,
        adapter,
        score_order,
        all_corpus,
        usage: embedded.terminal.usage(),
    }))
}
