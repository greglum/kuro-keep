//! `POST /_mw/api/v1/vector/{resource}/search`. Needs the three `vector.search` grants plus
//! app and user corpus grants. Restricted documents need a user document grant. Visibility is
//! filtered in the SQL `WHERE` before ranking. The query embedding is an accounted
//! `model.embed` operation on the corpus's embedding resource, charged to the app's budget,
//! so the app and user also need `model.embed` grants on that resource.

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
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    config::{ModelConfig, ResourceConfig, VectorConfig},
    embed,
    model::EmbedPurpose,
    paid::{self, Spec},
    requests::{self, Ask},
    state::{Client, State, db_kind},
};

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

pub struct CorpusMeta {
    pub embedding_resource: String,
    pub embedding_model: String,
    pub model_version: String,
    pub dimension: i32,
}

pub fn vector_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

pub async fn corpus_meta(pool: &PgPool, schema: &str, corpus: &str) -> ApiResult<Option<CorpusMeta>> {
    let sql = format!(
        "SELECT embedding_resource, embedding_model, model_version, dimension FROM {schema}.corpora WHERE id = $1"
    );
    let row: Option<(String, String, String, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(corpus)
        .fetch_optional(pool)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))?;
    Ok(row.map(
        |(embedding_resource, embedding_model, model_version, dimension)| CorpusMeta {
            embedding_resource,
            embedding_model,
            model_version,
            dimension,
        },
    ))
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

#[utoipa::path(post, path = "/_mw/api/v1/vector/{resource}/search", tag = "vector", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = SearchBody, responses((status = 200, description = "Matches with usage", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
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
    match search(&state, &ask, &headers, &body).await {
        Ok(r) => r,
        Err(e) => {
            // The request row may already exist (admitted, then failed); close it once.
            requests::finish(&state.kernel.db, ctx.id, e.code.as_str()).await;
            requests::refused(&state.kernel.db, &ask, e).await.into_response()
        }
    }
}

async fn search(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<Response> {
    let limits = &state.kernel.config.limits;
    let b: SearchBody = crate::body::parse(body, &crate::body::Keys::Any, "search")?;
    let chars = b.query.chars().count();
    if b.corpus.is_empty() || b.corpus.len() > 64 {
        return Err(ApiError::validation("corpus and query are required and bounded")
            .field("/corpus")
            .fix("Send a corpus id of 1-64 characters from GET /_mw/api/v1/app."));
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
    tx.commit().await?;

    let rev = admitted.snapshot.resource_revision;
    let Client::Pool(pool) = state.client(ask.resource, rev, &admitted.config).await? else {
        return Err(ApiError::internal("vector resource built a non-pool client"));
    };
    let meta = corpus_meta(&pool, &vcfg.schema, &b.corpus)
        .await?
        .ok_or_else(|| ApiError::new(Code::NotFound))?;
    let max_k = vcfg
        .max_matches
        .unwrap_or(limits.vector_max_matches)
        .min(limits.vector_max_matches);
    if b.k == 0 || b.k > max_k {
        return Err(ApiError::validation(format!("k must be 1-{max_k}"))
            .field("/k")
            .fix(format!("Use a k from 1 to {max_k}.")));
    }

    // The query embedding is authorized as `model.embed` for this app and user, and checked
    // against the corpus before anything is reserved.
    let mut tx = db.begin().await?;
    let spec = Spec {
        resource: &meta.embedding_resource,
        op: Operation::ModelEmbed,
        input_hash: sha256_hex(format!(
            "{}\n{}\n{}\n{:?}\n{}",
            ask.resource, b.corpus, b.k, b.filters.documents, b.query
        )),
        input_chars: chars,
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
        Err(duplicate) => return Ok(duplicate),
    };
    let id = ticket.request_id;
    let embedded = embed::run(state, ticket, vec![b.query.clone()], EmbedPurpose::Query, false).await?;
    let qvec = embedded
        .result
        .vectors
        .first()
        .ok_or_else(|| ApiError::new(Code::UpstreamFailed))?;
    let matches = rank(
        &pool,
        &vcfg,
        &b,
        &restricted,
        qvec,
        meta.dimension,
        limits.sql_timeout_ms,
    )
    .await?;
    requests::finish(db, id, "ok").await;
    Ok(Json(json!({
        "request_id": id,
        "corpus": b.corpus,
        "matches": matches,
        "usage": embedded.terminal.usage(),
    }))
    .into_response())
}

async fn rank(
    pool: &PgPool,
    cfg: &VectorConfig,
    b: &SearchBody,
    restricted: &[String],
    qvec: &[f32],
    dimension: i32,
    timeout_ms: u64,
) -> ApiResult<Vec<Value>> {
    let s = &cfg.schema;
    let sql = format!(
        "SELECT d.id, d.title, d.source_ref, c.ord, c.content,
                (1 - (c.embedding <=> $2::vector))::float8 AS score
           FROM {s}.chunks c
           JOIN {s}.documents d ON d.corpus_id = c.corpus_id AND d.id = c.document_id
          WHERE c.corpus_id = $1
            AND vector_dims(c.embedding) = $3
            AND (d.visibility = 'corpus' OR d.id = ANY($4))
            AND ($5::text[] IS NULL OR d.id = ANY($5))
          ORDER BY c.embedding <=> $2::vector
          LIMIT $6"
    );
    let store = |e: sqlx::Error| ApiError::internal(format!("vector search failed: {}", db_kind(&e)));
    let mut tx = pool.begin().await.map_err(store)?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL statement_timeout = {timeout_ms}"
    )))
    .execute(&mut *tx)
    .await
    .map_err(store)?;
    let rows: Vec<(String, String, String, i32, String, f64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&b.corpus)
        .bind(vector_literal(qvec))
        .bind(dimension)
        .bind(restricted)
        .bind(b.filters.documents.as_deref())
        .bind(i64::from(b.k))
        .fetch_all(&mut *tx)
        .await
        .map_err(store)?;
    tx.rollback().await.map_err(store)?;
    Ok(rows
        .into_iter()
        .map(|(id, title, source_ref, ord, text, score)| {
            json!({ "document_id": id, "title": title, "source_ref": source_ref, "chunk": ord, "text": text, "score": score })
        })
        .collect())
}

/// Corpora loaded in a vector resource, for the admin API.
/// Id and title of the named corpora only: no per-corpus counts, for the app view.
pub async fn corpus_titles(pool: &PgPool, schema: &str, ids: &[String]) -> ApiResult<Vec<(String, String)>> {
    let sql = format!("SELECT id, title FROM {schema}.corpora WHERE id = ANY($1)");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}

pub async fn list_corpora(pool: &PgPool, schema: &str) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT jsonb_build_object(
                  'id', c.id, 'title', c.title, 'embedding_resource', c.embedding_resource,
                  'embedding_model', c.embedding_model, 'model_version', c.model_version, 'dimension', c.dimension,
                  'documents', (SELECT count(*) FROM {schema}.documents d WHERE d.corpus_id = c.id),
                  'chunks', (SELECT count(*) FROM {schema}.chunks k WHERE k.corpus_id = c.id))
           FROM {schema}.corpora c ORDER BY c.id"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}
