//! Durable control-DB state, atomic embed+settle transitions, revision-coordinated commits,
//! and revision-bound two-phase tombstone deletion for runtime pgvector document ingestion.

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code,
    audit::{self, Event},
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub use super::guard::{
    advance_document_generation, check_mutable_store_owner, check_store_readable, claim_mutable_store,
    current_document_generation, has_pending_deletion, lock_document,
};
pub use super::writer::{StoreIdentity, WriterOp, load_pgvector, read_db_identity, with_writer_preflight};
use super::writer::{acquire_writer_permit, open_verified_writer_tx};
use crate::{
    config::load_revision,
    ledger::{self, Terminal},
    requests,
    search::pgvector::{self, UpsertDocument},
    state::State,
};

#[derive(sqlx::FromRow)]
pub struct JobRow {
    pub request_id: Uuid,
    pub resource_id: String,
    pub resource_revision: i32,
    pub store_system_id: i64,
    pub store_database: String,
    pub store_schema: String,
    pub doc_generation: i64,
    pub app_id: String,
    pub corpus: String,
    pub corpus_title: Option<String>,
    pub embedding_resource: String,
    pub embedding_model: String,
    pub model_version: String,
    pub dimension: i32,
    pub document_id: String,
    pub title: String,
    pub source_ref: String,
    pub visibility: String,
    pub chunks_count: i32,
    pub state: String,
    pub pending_chunks: Option<Value>,
    pub pending_vectors: Option<Value>,
    pub usage_json: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub struct PendingJob<'a> {
    pub request_id: Uuid,
    pub resource_id: &'a str,
    pub resource_revision: i32,
    pub store: &'a StoreIdentity,
    pub app_id: &'a str,
    pub corpus: &'a str,
    pub corpus_title: Option<&'a str>,
    pub embedding_resource: &'a str,
    pub embedding_model: &'a str,
    pub model_version: &'a str,
    pub dimension: i32,
    pub document_id: &'a str,
    pub title: &'a str,
    pub source_ref: &'a str,
    pub visibility: &'a str,
    pub chunks: &'a [String],
}

/// Persist the job in `'pending'` state BEFORE provider dispatch, locking the resource row
/// `FOR SHARE` to confirm `enabled` and `current_revision` still match before claiming exclusive
/// mutable-store ownership and advancing per-document generation under `lock_document`.
pub async fn create_pending_job(db: &PgPool, j: &PendingJob<'_>) -> ApiResult<()> {
    let pending_chunks = serde_json::to_value(j.chunks).map_err(ApiError::internal)?;
    let count = i32::try_from(j.chunks.len()).map_err(|_| ApiError::internal("chunk count"))?;
    let mut tx = db.begin().await?;
    lock_document(&mut tx, j.resource_id, j.corpus, j.document_id).await?;
    let current: Option<(i32, bool)> =
        sqlx::query_as("SELECT current_revision, enabled FROM resources WHERE id = $1 FOR SHARE")
            .bind(j.resource_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((cur_rev, enabled)) = current else {
        return Err(ApiError::with_message(
            Code::Conflict,
            "Vector resource was removed during admission; retry with a new Idempotency-Key.",
        ));
    };
    if !enabled || cur_rev != j.resource_revision {
        return Err(ApiError::with_message(
            Code::Conflict,
            "Vector resource was disabled or revised during admission; retry with a new Idempotency-Key.",
        ));
    }
    claim_mutable_store(&mut tx, j.store, j.resource_id).await?;
    let doc_gen = advance_document_generation(&mut tx, j.resource_id, j.corpus, j.document_id).await?;
    sqlx::query(
        "INSERT INTO corpus_ingest_jobs (
            request_id, resource_id, resource_revision, store_system_id, store_database, store_schema,
            doc_generation, app_id, corpus, corpus_title,
            embedding_resource, embedding_model, model_version, dimension,
            document_id, title, source_ref, visibility, chunks_count,
            state, pending_chunks
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,'pending',$20)",
    )
    .bind(j.request_id)
    .bind(j.resource_id)
    .bind(j.resource_revision)
    .bind(j.store.system_identifier)
    .bind(&j.store.database)
    .bind(&j.store.schema)
    .bind(doc_gen)
    .bind(j.app_id)
    .bind(j.corpus)
    .bind(j.corpus_title)
    .bind(j.embedding_resource)
    .bind(j.embedding_model)
    .bind(j.model_version)
    .bind(j.dimension)
    .bind(j.document_id)
    .bind(j.title)
    .bind(j.source_ref)
    .bind(j.visibility)
    .bind(count)
    .bind(pending_chunks)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Atomically settle/finalize `paid_operations` AND update `corpus_ingest_jobs` in ONE control-DB
/// transaction, eliminating any window where embedding spend is settled without saved vectors.
pub async fn settle_and_record_embed(
    db: &PgPool,
    request_id: Uuid,
    terminal: Terminal,
    vectors: Option<&[Vec<f32>]>,
    usage_json: Option<&Value>,
    failure: Option<(&str, &str)>,
) -> ApiResult<()> {
    let mut tx = db.begin().await?;
    ledger::finish(&mut *tx, request_id, terminal).await?;
    match (vectors, usage_json, failure) {
        (Some(vecs), Some(usage), None) => {
            let pending_vectors = serde_json::to_value(vecs).map_err(ApiError::internal)?;
            sqlx::query(
                "UPDATE corpus_ingest_jobs
                    SET state = 'embedded', pending_vectors = $2, usage_json = $3, updated_at = now()
                  WHERE request_id = $1 AND state = 'pending'",
            )
            .bind(request_id)
            .bind(pending_vectors)
            .bind(usage)
            .execute(&mut *tx)
            .await?;
        }
        _ => {
            let (code, msg) =
                failure.unwrap_or(("upstream_failed", "Embedding failed before vector persistence."));
            mark_job_failed(&mut tx, request_id, code, msg).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn mark_dispatch_failed(db: &PgPool, request_id: Uuid, code: Code) {
    let _ = sqlx::query(
        "UPDATE corpus_ingest_jobs
            SET state = 'failed', pending_chunks = NULL, pending_vectors = NULL,
                error_code = $2, error_message = $3, updated_at = now()
          WHERE request_id = $1 AND state = 'pending'",
    )
    .bind(request_id)
    .bind(code.as_str())
    .bind("Embedding was not dispatched and incurred no charge; retry with a new Idempotency-Key.")
    .execute(db)
    .await;
}

pub async fn fail_invalid_usage(
    db: &PgPool,
    request_id: Uuid,
    bound: (i64, i64),
    pricing: Option<crate::config::Pricing>,
) -> ApiResult<ApiError> {
    let terminal = Terminal::unresolved("invalid_usage", None, bound, pricing);
    settle_and_record_embed(
        db,
        request_id,
        terminal,
        None,
        None,
        Some((
            "upstream_failed",
            "Embedding provider returned negative input_tokens usage.",
        )),
    )
    .await?;
    requests::finish(db, request_id, Code::UpstreamFailed.as_str()).await;
    Ok(ApiError::new(Code::UpstreamFailed))
}

fn job_response(j: &JobRow, duplicate: bool, resumed: bool) -> Response {
    let mut body = json!({
        "request_id": j.request_id,
        "ingest_state": "committed",
        "resource": j.resource_id,
        "resource_revision": j.resource_revision,
        "corpus": j.corpus,
        "document_id": j.document_id,
        "visibility": j.visibility,
        "chunks": j.chunks_count,
        "embedding_resource": j.embedding_resource,
        "embedding_model": j.embedding_model,
        "model_version": j.model_version,
        "dimension": j.dimension,
        "usage": j.usage_json.clone().unwrap_or(Value::Null),
    });
    if duplicate {
        body["duplicate"] = json!(true);
    }
    if resumed {
        body["resumed"] = json!(true);
    }
    Json(body).into_response()
}

fn recorded_failure(j: &JobRow) -> ApiError {
    let code = match j.error_code.as_deref() {
        Some("conflict") => Code::Conflict,
        Some("validation_failed") => Code::ValidationFailed,
        Some("unsupported_capability") => Code::UnsupportedCapability,
        Some("upstream_failed") => Code::UpstreamFailed,
        Some("overloaded") => Code::Overloaded,
        _ => Code::Unavailable,
    };
    ApiError::with_message(
        code,
        j.error_message
            .clone()
            .unwrap_or_else(|| "Document ingestion failed before vector commit.".to_owned()),
    )
}

async fn mark_job_failed(tx: &mut PgConnection, request_id: Uuid, code: &str, msg: &str) -> ApiResult<()> {
    sqlx::query(
        "UPDATE corpus_ingest_jobs
            SET state = 'failed', pending_chunks = NULL, pending_vectors = NULL,
                error_code = $2, error_message = $3, updated_at = now()
          WHERE request_id = $1",
    )
    .bind(request_id)
    .bind(code)
    .bind(msg)
    .execute(tx)
    .await?;
    Ok(())
}

/// Commit (or resume) a persisted `corpus_ingest_jobs` row while holding `resources FOR SHARE`.
/// Reads the control DB identity on the already-held transaction to avoid nested pool acquisitions.
pub async fn commit_job(
    state: &State,
    actor: Uuid,
    ctx_id: Uuid,
    orig_request_id: Uuid,
    is_duplicate: bool,
) -> ApiResult<Response> {
    let _permit = acquire_writer_permit(state).await?;
    let mut tx = state.kernel.db.begin().await?;
    let job: Option<JobRow> = sqlx::query_as(
        "SELECT request_id, resource_id, resource_revision, store_system_id, store_database, store_schema,
                doc_generation, app_id, corpus, corpus_title,
                embedding_resource, embedding_model, model_version, dimension,
                document_id, title, source_ref, visibility, chunks_count,
                state, pending_chunks, pending_vectors, usage_json, error_code, error_message
           FROM corpus_ingest_jobs WHERE request_id = $1 FOR UPDATE",
    )
    .bind(orig_request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(job) = job else {
        return Err(ApiError::with_message(
            Code::Unavailable,
            "Embedding finished without a persisted document job; check Operations ledger before retrying.",
        ));
    };
    if job.state == "committed" {
        tx.commit().await?;
        return Ok(job_response(&job, is_duplicate, false));
    }
    if job.state == "failed" {
        tx.commit().await?;
        return Err(recorded_failure(&job));
    }
    if job.state == "pending" {
        return Err(ApiError::with_message(
            Code::Conflict,
            "An identical document ingestion is still in progress; retry shortly with the same Idempotency-Key.",
        ));
    }

    lock_document(&mut tx, &job.resource_id, &job.corpus, &job.document_id).await?;
    if has_pending_deletion(&mut tx, &job.resource_id, &job.corpus, &job.document_id).await? {
        return Err(ApiError::with_message(
            Code::Conflict,
            "This document is being deleted; finish deletion before ingesting it again.",
        ));
    }

    let current: Option<(i32, bool)> =
        sqlx::query_as("SELECT current_revision, enabled FROM resources WHERE id = $1 FOR SHARE")
            .bind(&job.resource_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((cur_rev, enabled)) = current else {
        let msg = "Vector resource was removed before document commit.";
        mark_job_failed(&mut tx, orig_request_id, "conflict", msg).await?;
        tx.commit().await?;
        requests::finish(&state.kernel.db, orig_request_id, "conflict").await;
        return Err(ApiError::with_message(Code::Conflict, msg));
    };
    if !enabled || cur_rev != job.resource_revision {
        let msg =
            "Vector resource was disabled or revised during ingestion; retry with a new Idempotency-Key.";
        mark_job_failed(&mut tx, orig_request_id, "conflict", msg).await?;
        tx.commit().await?;
        requests::finish(&state.kernel.db, orig_request_id, "conflict").await;
        return Err(ApiError::with_message(Code::Conflict, msg));
    }

    let ctrl_id = read_db_identity(&mut tx).await?;
    let (_, cfg, _) = load_revision(&mut tx, &job.resource_id, job.resource_revision).await?;
    let chunks: Vec<String> = job
        .pending_chunks
        .clone()
        .ok_or_else(|| ApiError::internal("missing pending chunks"))
        .and_then(|v| serde_json::from_value(v).map_err(ApiError::internal))?;
    let vectors: Vec<Vec<f32>> = job
        .pending_vectors
        .clone()
        .ok_or_else(|| ApiError::internal("missing pending vectors"))
        .and_then(|v| serde_json::from_value(v).map_err(ApiError::internal))?;

    let (writer_pool, mut wtx, store_id) = open_verified_writer_tx(
        state,
        &job.resource_id,
        job.resource_revision,
        &cfg,
        &ctrl_id,
        WriterOp::Upsert,
        state.kernel.config.limits.sql_timeout_ms,
    )
    .await?;
    // Require exact physical store match against the destination verified at preflight BEFORE
    // claiming the store, checking receipts, or writing vectors (guards against secret-ref swaps).
    if store_id.system_identifier != job.store_system_id
        || store_id.database != job.store_database
        || store_id.schema != job.store_schema
    {
        drop(wtx);
        writer_pool.close().await;
        let msg = "Verified vector store destination no longer matches the store admitted for this job.";
        mark_job_failed(&mut tx, orig_request_id, "conflict", msg).await?;
        tx.commit().await?;
        requests::finish(&state.kernel.db, orig_request_id, "conflict").await;
        return Err(ApiError::with_message(Code::Conflict, msg));
    }
    if let Err(e) = claim_mutable_store(&mut tx, &store_id, &job.resource_id).await {
        drop(wtx);
        writer_pool.close().await;
        return Err(e);
    }

    // Generation guard + receipt check + mutation ALL run inside the exact verified `wtx`.
    let cur_gen =
        current_document_generation(&mut tx, &job.resource_id, &job.corpus, &job.document_id).await?;
    let write_res = if cur_gen != job.doc_generation {
        let applied = pgvector::receipt_exists_in(&mut wtx, &store_id.schema, orig_request_id).await;
        drop(wtx);
        match applied {
            Ok(true) => Ok(()),
            Ok(false) => Err(ApiError::with_message(
                Code::Conflict,
                "A newer upload or deletion superseded this document before vector commit.",
            )),
            Err(e) => Err(e),
        }
    } else {
        let upsert = UpsertDocument {
            request_id: orig_request_id,
            schema: &store_id.schema,
            corpus_id: &job.corpus,
            corpus_title: job.corpus_title.as_deref(),
            embedding_resource: &job.embedding_resource,
            embedding_model: &job.embedding_model,
            model_version: &job.model_version,
            dimension: job.dimension,
            document_id: &job.document_id,
            title: &job.title,
            source_ref: &job.source_ref,
            visibility: &job.visibility,
            chunks: &chunks,
            vectors: &vectors,
        };
        match pgvector::upsert_document_in(&mut wtx, &upsert).await {
            Ok(()) => wtx.commit().await.map_err(|e| {
                ApiError::internal(format!(
                    "vector store commit failed: {}",
                    crate::state::db_kind(&e)
                ))
            }),
            Err(e) => {
                drop(wtx);
                Err(e)
            }
        }
    };
    writer_pool.close().await;

    if let Err(e) = write_res {
        if e.code == Code::Conflict {
            let msg = e
                .message
                .as_deref()
                .unwrap_or("Corpus embedding metadata conflicted during commit.");
            mark_job_failed(&mut tx, orig_request_id, "conflict", msg).await?;
            tx.commit().await?;
            requests::finish(&state.kernel.db, orig_request_id, "conflict").await;
        }
        return Err(e);
    }

    sqlx::query(
        "UPDATE corpus_ingest_jobs
            SET state = 'committed', pending_chunks = NULL, pending_vectors = NULL,
                error_code = NULL, error_message = NULL, updated_at = now()
          WHERE request_id = $1",
    )
    .bind(orig_request_id)
    .execute(&mut *tx)
    .await?;

    let target = format!("{}/{}/{}", job.resource_id, job.corpus, job.document_id);
    let detail = json!({
        "resource": job.resource_id,
        "resource_revision": job.resource_revision,
        "corpus": job.corpus,
        "document_id": job.document_id,
        "visibility": job.visibility,
        "chunks": job.chunks_count,
        "app_id": job.app_id,
        "embedding_resource": job.embedding_resource,
        "request_id": orig_request_id,
        "resumed": is_duplicate,
    });
    audit::record(
        &mut *tx,
        Event::success(
            actor,
            ctx_id,
            "corpus_document.upsert",
            ("corpus_document", &target),
            detail,
        ),
    )
    .await?;
    tx.commit().await?;
    requests::finish(&state.kernel.db, orig_request_id, "ok").await;
    Ok(job_response(&job, is_duplicate, is_duplicate))
}

/// Handle a duplicate `Idempotency-Key` retry by consulting `corpus_ingest_jobs`.
pub async fn handle_duplicate(
    state: &State,
    actor: Uuid,
    this_request: Uuid,
    orig_request_id: Uuid,
    billing_state: &str,
) -> ApiResult<Response> {
    let job_state: Option<String> =
        sqlx::query_scalar("SELECT state FROM corpus_ingest_jobs WHERE request_id = $1")
            .bind(orig_request_id)
            .fetch_optional(&state.kernel.db)
            .await?;
    match job_state.as_deref() {
        Some("committed") | Some("embedded") | Some("failed") => {
            let resp = commit_job(state, actor, this_request, orig_request_id, true).await?;
            requests::finish(&state.kernel.db, this_request, "duplicate").await;
            Ok(resp)
        }
        Some("pending") if matches!(billing_state, "reserved" | "dispatched") => {
            requests::finish(&state.kernel.db, this_request, "conflict").await;
            Err(ApiError::with_message(
                Code::Conflict,
                "An identical document ingestion is still in progress; retry shortly with the same Idempotency-Key.",
            ))
        }
        None if matches!(billing_state, "reserved" | "dispatched") => {
            requests::finish(&state.kernel.db, this_request, "conflict").await;
            Err(ApiError::with_message(
                Code::Conflict,
                "An identical document ingestion is still in progress; retry shortly with the same Idempotency-Key.",
            ))
        }
        _ if billing_state == "released_no_charge" => {
            requests::finish(&state.kernel.db, this_request, "conflict").await;
            Err(ApiError::with_message(
                Code::Conflict,
                "Previous ingestion failed without charge; retry with a new Idempotency-Key.",
            ))
        }
        _ => {
            requests::finish(&state.kernel.db, this_request, "unavailable").await;
            Err(ApiError::with_message(
                Code::Unavailable,
                "Embedding did not reach a recoverable state; check Operations ledger before retrying.",
            ))
        }
    }
}
