//! Operator runtime document ingestion and corpus management endpoints for pgvector resources.

pub mod delete;
pub mod guard;
#[cfg(test)]
#[path = "invalid_usage_tests.rs"]
mod invalid_usage_tests;
pub mod store;
pub mod writer;

use axum::{
    Json,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Body, Code, Params, PathArgs,
    authz::Operation,
    context::{Operator, RequestCtx},
    id::is_valid_id,
    page_limit, sha256_hex,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use store::{has_pending_deletion, lock_document};

use crate::{
    accounting::{cost_micros, text_bound, text_tokens},
    admin_resources::refused,
    config::ResourceConfig,
    ledger::Terminal,
    model::{EmbedPurpose, EmbedRequest},
    paid::{self, Paid, Spec},
    requests::{self, Ask},
    search::{
        chunker::{DEFAULT_CHUNK_CHARS, DEFAULT_OVERLAP_CHARS, chunk_text},
        config::is_corpus_id,
        pgvector::{self, CorpusMeta},
    },
    state::{Client, State},
};

#[derive(Deserialize)]
pub struct ListDocumentsQuery {
    corpus: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpsertDocumentBody {
    app_id: String,
    corpus: String,
    #[serde(default)]
    corpus_title: Option<String>,
    #[serde(default)]
    embedding_resource: Option<String>,
    document_id: String,
    title: String,
    source_ref: String,
    visibility: String,
    content: String,
    #[serde(default)]
    chunk_chars: Option<usize>,
    #[serde(default)]
    overlap_chars: Option<usize>,
}

fn is_valid_document_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
}

fn check_label(value: &str, max: usize, field: &'static str) -> ApiResult<()> {
    let t = value.trim();
    if t.is_empty() || t.chars().count() > max || t.chars().any(char::is_control) {
        return Err(ApiError::validation(format!("Must be 1 to {max} non-control characters.")).field(field));
    }
    Ok(())
}

#[utoipa::path(get, path = "/api/v1/admin/resources/{id}/documents", tag = "resources", params(("id" = String, Path), ("corpus" = String, Query), ("limit" = Option<i64>, Query), ("cursor" = Option<String>, Query)), responses((status = 200, description = "Paged documents in a pgvector corpus", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list_documents(
    AxState(state): AxState<State>,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
    Params(q): Params<ListDocumentsQuery>,
) -> ApiResult<Json<Value>> {
    if !is_corpus_id(&q.corpus) {
        return Err(
            ApiError::validation("corpus must be 1-64 ASCII letters, digits, '-' or '_'").field("/corpus"),
        );
    }
    if q.cursor.as_deref().is_some_and(|c| c.contains('\0')) {
        return Err(ApiError::validation("Invalid cursor.").field("/cursor"));
    }
    let limit = page_limit(q.limit);
    let (rev, _, cfg) = store::load_pgvector(&state, &id).await?;
    let ResourceConfig::Vector(v) = &cfg else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let Some((_, schema)) = v.pgvector() else {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "Document listing is supported for pgvector resources only.",
        ));
    };
    let Client::Pool(pool) = state.client(&id, rev, &cfg).await? else {
        return Err(ApiError::internal("vector resource built a non-pool client"));
    };
    let rows = pgvector::list_documents(&pool, schema, &q.corpus, limit, q.cursor.as_deref()).await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
    Ok(Json(json!({ "items": items, "cursor": next })))
}

#[utoipa::path(post, path = "/api/v1/admin/resources/{id}/documents", tag = "resources", params(("id" = String, Path), ("Idempotency-Key" = Option<String>, Header, description = "Optional v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = UpsertDocumentBody, responses((status = 200, description = "Document ingested with accounted embedding usage", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn upsert_document(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs(id): PathArgs<String>,
    headers: HeaderMap,
    Body(b): Body<UpsertDocumentBody>,
) -> Response {
    let actor = op.principal.id;
    let target = format!("{id}/{}/{}", b.corpus, b.document_id);
    match upsert_inner(&state, &ctx, actor, &id, &headers, b).await {
        Ok(resp) => resp,
        Err(e) => refused(
            &state.kernel.db,
            actor,
            "corpus_document.upsert",
            ("corpus_document", &target),
            &ctx,
            e,
        )
        .await
        .into_response(),
    }
}

async fn upsert_inner(
    state: &State,
    ctx: &RequestCtx,
    actor: Uuid,
    resource_id: &str,
    headers: &HeaderMap,
    b: UpsertDocumentBody,
) -> ApiResult<Response> {
    if !is_valid_id(&b.app_id) {
        return Err(kernel::id::invalid_id().field("/app_id"));
    }
    if !is_corpus_id(&b.corpus) {
        return Err(
            ApiError::validation("corpus must be 1-64 ASCII letters, digits, '-' or '_'").field("/corpus"),
        );
    }
    if !is_valid_document_id(&b.document_id) {
        return Err(ApiError::validation(
            "document_id must be 1-128 printable ASCII characters without spaces or '/'.",
        )
        .field("/document_id"));
    }
    check_label(&b.title, 200, "/title")?;
    check_label(&b.source_ref, 512, "/source_ref")?;
    if !matches!(b.visibility.as_str(), "corpus" | "restricted") {
        return Err(
            ApiError::validation("visibility must be 'corpus' or 'restricted'.").field("/visibility"),
        );
    }
    if let Some(ref ct) = b.corpus_title {
        check_label(ct, 200, "/corpus_title")?;
    }
    if let Some(ref er) = b.embedding_resource
        && !is_valid_id(er)
    {
        return Err(kernel::id::invalid_id().field("/embedding_resource"));
    }

    let chunk_chars = b.chunk_chars.unwrap_or(DEFAULT_CHUNK_CHARS);
    let overlap_chars = b.overlap_chars.unwrap_or(DEFAULT_OVERLAP_CHARS);
    let max_total_chars = state.kernel.config.limits.model_max_input_chars;
    let chunks = chunk_text(&b.content, chunk_chars, overlap_chars, max_total_chars)?;

    let (vec_rev, enabled, cfg) = store::load_pgvector(state, resource_id).await?;
    if !enabled {
        return Err(ApiError::with_message(
            Code::Unavailable,
            "This vector resource is disabled.",
        ));
    }

    let mut ctrl = state.kernel.db.acquire().await?;
    if store::has_pending_deletion(&mut ctrl, resource_id, &b.corpus, &b.document_id).await? {
        return Err(ApiError::with_message(
            Code::Conflict,
            "This document is being deleted; finish deletion before ingesting it again.",
        ));
    }
    let ctrl_id = store::read_db_identity(&mut ctrl).await?;
    drop(ctrl);

    // Bounded preflight inside one verified writer tx BEFORE spending tokens; pool closes and
    // permit drops before embedding. Ownership check is read-only here (never claims a store on
    // a request that later fails validation, grants, or idempotency replay).
    let (existing, store_id): (Option<CorpusMeta>, store::StoreIdentity) =
        store::with_writer_preflight(state, resource_id, vec_rev, &cfg, &ctrl_id, &b.corpus).await?;
    store::check_mutable_store_owner(&state.kernel.db, &store_id, resource_id).await?;

    let (embedding_resource, create_title) = match &existing {
        Some(meta) => {
            if let Some(supplied) = &b.embedding_resource
                && supplied != &meta.embedding_resource
            {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    format!(
                        "Corpus '{}' already uses embedding resource '{}'.",
                        b.corpus, meta.embedding_resource
                    ),
                )
                .field("/embedding_resource"));
            }
            (meta.embedding_resource.clone(), None)
        }
        None => {
            let er = b.embedding_resource.clone().ok_or_else(|| {
                ApiError::validation("embedding_resource is required when creating a new corpus.")
                    .field("/embedding_resource")
            })?;
            let ct = b.corpus_title.as_deref().map(str::trim).ok_or_else(|| {
                ApiError::validation("corpus_title is required when creating a new corpus.")
                    .field("/corpus_title")
            })?;
            (er, Some(ct.to_owned()))
        }
    };

    let hash_bytes = serde_json::to_vec(&(
        "corpus_ingest",
        resource_id,
        vec_rev,
        &b.corpus,
        b.corpus_title.as_deref().map(str::trim),
        &embedding_resource,
        &b.document_id,
        b.title.trim(),
        b.source_ref.trim(),
        &b.visibility,
        &chunks,
    ))
    .map_err(ApiError::internal)?;

    let ask = Ask {
        ctx,
        app: &b.app_id,
        principal: actor,
        resource: &embedding_resource,
        op: Operation::ModelEmbed,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
    };
    let spec = Spec {
        resource: &embedding_resource,
        op: Operation::ModelEmbed,
        input_hash: sha256_hex(hash_bytes),
        input_tokens: text_tokens(chunks.iter().map(String::as_str)),
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
        pending_hits: None,
    };
    let existing_ref = existing.as_ref();
    let (paid, _) = paid::admit_with_optional_key(state, &ask, headers, spec, |m, _| {
        let Some(e) = &m.embed else {
            return Err(ApiError::new(Code::UnsupportedCapability));
        };
        if let Some(meta) = existing_ref
            && (e.model != meta.embedding_model
                || e.version != meta.model_version
                || i64::from(e.dimensions) != i64::from(meta.dimension))
        {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "The corpus embeddings do not match the embedding resource's model, version or dimension.",
            ));
        }
        Ok(())
    })
    .await?;

    let ticket = match paid {
        Paid::Go(t) => *t,
        Paid::Duplicate {
            request_id: orig_id,
            state: billing_state,
        } => {
            return store::handle_duplicate(state, actor, ctx.id, orig_id, &billing_state).await;
        }
    };

    // Create durable `'pending'` job BEFORE dispatch; release without charge if insert fails.
    let embed_spec = ticket
        .model
        .embed
        .clone()
        .ok_or_else(|| ApiError::new(Code::UnsupportedCapability))?;
    let dim = i32::try_from(embed_spec.dimensions).map_err(|_| ApiError::internal("invalid dimension"))?;
    if let Err(e) = store::create_pending_job(
        &state.kernel.db,
        &store::PendingJob {
            request_id: ticket.request_id,
            resource_id,
            resource_revision: vec_rev,
            store: &store_id,
            app_id: &b.app_id,
            corpus: &b.corpus,
            corpus_title: create_title.as_deref(),
            embedding_resource: &embedding_resource,
            embedding_model: &embed_spec.model,
            model_version: &embed_spec.version,
            dimension: dim,
            document_id: &b.document_id,
            title: b.title.trim(),
            source_ref: b.source_ref.trim(),
            visibility: &b.visibility,
            chunks: &chunks,
        },
    )
    .await
    {
        paid::release(
            &state.kernel.db,
            ticket.request_id,
            Code::Unavailable,
            "unavailable",
        )
        .await;
        return Err(e);
    }

    // Tracked owner task: cancellation before dispatch releases with no charge; once dispatched,
    // settles billing + saves vectors atomically in one transaction and commits to pgvector.
    let gone = CancellationToken::new();
    let _caller = gone.clone().drop_guard();
    let st = state.clone();
    let ctx_id = ctx.id;
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.tracker.spawn(async move {
        let out = own_ingest(&st, actor, ctx_id, ticket, chunks, gone).await;
        let _ = tx.send(out);
    });
    rx.await.map_err(|_| ApiError::new(Code::Unavailable))?
}

async fn own_ingest(
    state: &State,
    actor: Uuid,
    ctx_id: Uuid,
    ticket: paid::Ticket,
    chunks: Vec<String>,
    gone: CancellationToken,
) -> ApiResult<Response> {
    let db = &state.kernel.db;
    let request_id = ticket.request_id;
    let spec = ticket
        .model
        .embed
        .clone()
        .ok_or_else(|| ApiError::new(Code::UnsupportedCapability))?;

    let _slot = match paid::dispatch(state, &ticket, gone.cancelled()).await {
        Ok(s) => s,
        Err(code) => {
            store::mark_dispatch_failed(db, request_id, code).await;
            return Err(ApiError::new(code));
        }
    };

    let bound = (text_bound(chunks.iter().map(String::as_str)), 0);
    let req = EmbedRequest {
        model: spec.model.clone(),
        inputs: chunks.clone(),
        dimensions: spec.dimensions,
        request_hash: ticket.request_hash.clone(),
        purpose: EmbedPurpose::Document,
    };
    let result = tokio::select! {
        r = ticket.provider.embed(req) => r.map_err(|e| (e.no_charge_proof, "provider_error")),
        _ = sleep_until(ticket.deadline) => Err((false, "deadline")),
        _ = state.shutdown.cancelled() => Err((false, "shutdown")),
    };

    settle_embed_outcome(
        db,
        request_id,
        bound,
        ticket.model.pricing,
        chunks.len(),
        spec.dimensions as usize,
        result,
    )
    .await?;
    match store::commit_job(state, actor, ctx_id, request_id, false).await {
        Ok(resp) => Ok(resp),
        Err(e) => {
            requests::finish(db, request_id, e.code.as_str()).await;
            Err(e)
        }
    }
}

pub(super) async fn settle_embed_outcome(
    db: &sqlx::PgPool,
    request_id: Uuid,
    bound: (i64, i64),
    pricing: Option<crate::config::Pricing>,
    chunks_len: usize,
    expected_dims: usize,
    result: Result<crate::model::EmbedResult, (bool, &'static str)>,
) -> ApiResult<()> {
    match result {
        Ok(embedded) => {
            if embedded.input_tokens < 0 {
                return Err(store::fail_invalid_usage(db, request_id, bound, pricing).await?);
            }
            let terminal = Terminal::Settled {
                input: embedded.input_tokens,
                output: 0,
                cost: pricing.map(|p| cost_micros(&p, embedded.input_tokens, 0)),
            };
            let mut usage = terminal.usage();
            if let Some(n) = embedded.native.to_json() {
                usage["native"] = n;
            }
            let valid = embedded.vectors.len() == chunks_len
                && embedded
                    .vectors
                    .iter()
                    .all(|v| v.len() == expected_dims && v.iter().all(|x| x.is_finite()));
            if !valid {
                store::settle_and_record_embed(
                    db,
                    request_id,
                    terminal,
                    None,
                    Some(&usage),
                    Some((
                        "upstream_failed",
                        "Embedding provider returned invalid vector shape.",
                    )),
                )
                .await?;
                requests::finish(db, request_id, Code::UpstreamFailed.as_str()).await;
                return Err(ApiError::new(Code::UpstreamFailed));
            }
            if let Err(e) = store::settle_and_record_embed(
                db,
                request_id,
                terminal,
                Some(&embedded.vectors),
                Some(&usage),
                None,
            )
            .await
            {
                tracing::error!(request_id = %request_id, "failed atomic embed settlement");
                return Err(e);
            }
            Ok(())
        }
        Err((no_charge, reason)) => {
            let terminal = if no_charge {
                Terminal::NoCharge
            } else {
                Terminal::unresolved(reason, None, bound, pricing)
            };
            let failure = if no_charge {
                (
                    "released_no_charge",
                    "Embedding failed without charge; retry with a new Idempotency-Key.",
                )
            } else {
                (
                    "upstream_failed",
                    "Embedding provider failed after dispatch; check Operations ledger before retrying.",
                )
            };
            store::settle_and_record_embed(db, request_id, terminal, None, None, Some(failure)).await?;
            requests::finish(db, request_id, Code::UpstreamFailed.as_str()).await;
            Err(ApiError::new(Code::UpstreamFailed))
        }
    }
}

#[utoipa::path(delete, path = "/api/v1/admin/resources/{id}/documents/{corpus}/{document_id}", tag = "resources", params(("id" = String, Path), ("corpus" = String, Path), ("document_id" = String, Path)), responses((status = 200, description = "Document deleted and document grants cleaned up", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn delete_document(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    PathArgs((id, corpus, document_id)): PathArgs<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let actor = op.principal.id;
    let target = format!("{id}/{corpus}/{document_id}");
    let res = async {
        if corpus.is_empty() || corpus.contains('\0') {
            return Err(ApiError::validation("corpus must not be empty").field("/corpus"));
        }
        if document_id.is_empty() || document_id.contains('\0') {
            return Err(ApiError::validation("document_id must not be empty").field("/document_id"));
        }
        delete::execute_delete(&state, actor, ctx.id, &id, &corpus, &document_id).await
    }
    .await;
    match res {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(refused(
            &state.kernel.db,
            actor,
            "corpus_document.delete",
            ("corpus_document", &target),
            &ctx,
            e,
        )
        .await),
    }
}
