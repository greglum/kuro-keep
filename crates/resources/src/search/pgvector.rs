//! The pgvector store: corpora, documents and chunks in the vector resource's own PostgreSQL
//! schema (deploy/local/seed/02_vector_store.sql), loaded offline by `loader`. Visibility is
//! filtered in the SQL `WHERE` before ranking: corpus-visible documents, plus the restricted
//! documents the user holds document grants for. The only filter field is `document_id`.

use kernel::{ApiError, ApiResult};
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor, PgPool};

use super::{
    Hit,
    filter::{Checked, Declared, Kind},
};
use crate::state::db_kind;

#[derive(sqlx::FromRow)]
pub struct CorpusMeta {
    pub embedding_resource: String,
    pub embedding_model: String,
    pub model_version: String,
    pub dimension: i32,
}

/// The one field a pgvector corpus filters on.
pub fn declared() -> Vec<Declared> {
    vec![Declared {
        name: "document_id".into(),
        kind: Kind::String,
        key: "id".into(),
    }]
}

/// The documents the `document_id` terms allow: each term narrows the set, so the result can
/// only remove matches. `None`: no `document_id` term.
pub fn allowed_documents(terms: &[Checked]) -> Option<Vec<String>> {
    let mut allowed: Option<Vec<String>> = None;
    for t in terms.iter().filter(|t| t.name == "document_id") {
        let ids: Vec<String> = t
            .values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        allowed = Some(match allowed {
            None => ids,
            Some(prev) => prev.into_iter().filter(|d| ids.contains(d)).collect(),
        });
    }
    allowed
}

pub fn vector_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

pub async fn corpus_meta<'e>(
    exec: impl PgExecutor<'e>,
    schema: &str,
    corpus: &str,
) -> ApiResult<Option<CorpusMeta>> {
    let sql = format!(
        "SELECT embedding_resource, embedding_model, model_version, dimension FROM {schema}.corpora WHERE id = $1"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(corpus)
        .fetch_optional(exec)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}

/// What one ranking reads: the corpus, the user's restricted-document grants, the narrowing
/// from `document_id` terms, the query vector and the row cap.
pub struct Rank<'a> {
    pub schema: &'a str,
    pub corpus: &'a str,
    pub restricted: &'a [String],
    pub documents: Option<&'a [String]>,
    pub qvec: &'a [f32],
    pub dimension: i32,
    pub k: u32,
    pub timeout_ms: u64,
}

/// Hits together with the exact PostgreSQL store identity and recovery state observed inside the
/// ranking transaction, plus the IDs of any returned documents whose visibility was `'restricted'`.
pub struct Ranked {
    pub hits: Vec<Hit>,
    pub restricted_doc_ids: Vec<String>,
    pub system_identifier: i64,
    pub database: String,
    pub in_recovery: bool,
}

pub async fn rank(pool: &PgPool, r: Rank<'_>) -> ApiResult<Ranked> {
    let s = r.schema;
    let sql = format!(
        "SELECT d.id, d.title, d.source_ref, d.visibility, c.ord, c.content,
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
        "SET LOCAL statement_timeout = {}",
        r.timeout_ms
    )))
    .execute(&mut *tx)
    .await
    .map_err(store)?;
    let (system_identifier, database, in_recovery): (i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()),
                current_database(), pg_is_in_recovery()",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(store)?;
    let rows: Vec<(String, String, String, String, i32, String, f64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(r.corpus)
            .bind(vector_literal(r.qvec))
            .bind(r.dimension)
            .bind(r.restricted)
            .bind(r.documents)
            .bind(i64::from(r.k))
            .fetch_all(&mut *tx)
            .await
            .map_err(store)?;
    tx.rollback().await.map_err(store)?;
    let mut restricted_doc_ids = Vec::new();
    let hits = rows
        .into_iter()
        .map(|(id, title, source_ref, vis, ord, text, score)| {
            if vis != "corpus" && !restricted_doc_ids.contains(&id) {
                restricted_doc_ids.push(id.clone());
            }
            Hit {
                text,
                document_id: id,
                restricted: vis != "corpus",
                title: Some(title),
                source: Some(source_ref),
                chunk: Some(ord),
                score,
                metadata: serde_json::Map::new(),
            }
        })
        .collect();
    Ok(Ranked {
        hits,
        restricted_doc_ids,
        system_identifier,
        database,
        in_recovery,
    })
}

/// Id and title of the named corpora together with the exact store identity and recovery state
/// read inside one transaction (no per-corpus counts, for the app and MCP discovery views).
pub async fn corpus_titles(
    pool: &PgPool,
    schema: &str,
    ids: &[String],
) -> ApiResult<(i64, String, bool, Vec<(String, String)>)> {
    let store = |e: sqlx::Error| ApiError::internal(format!("vector store read failed: {}", db_kind(&e)));
    let mut tx = pool.begin().await.map_err(store)?;
    let (sys_id, db_name, in_recovery): (i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()),
                current_database(), pg_is_in_recovery()",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(store)?;
    let sql = format!("SELECT id, title FROM {schema}.corpora WHERE id = ANY($1)");
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(store)?;
    tx.rollback().await.map_err(store)?;
    Ok((sys_id, db_name, in_recovery, rows))
}

/// Corpora loaded in a vector resource, for the admin API.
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

/// Paged documents inside one pgvector corpus, for the admin API.
pub async fn list_documents(
    pool: &PgPool,
    schema: &str,
    corpus: &str,
    limit: i64,
    cursor: Option<&str>,
) -> ApiResult<Vec<(String, Value)>> {
    let sql = format!(
        "SELECT d.id, jsonb_build_object(
                  'id', d.id, 'corpus', d.corpus_id, 'title', d.title,
                  'source_ref', d.source_ref, 'visibility', d.visibility,
                  'chunks', (SELECT count(*) FROM {schema}.chunks k
                              WHERE k.corpus_id = d.corpus_id AND k.document_id = d.id))
           FROM {schema}.documents d
          WHERE d.corpus_id = $1 AND ($2::text IS NULL OR d.id > $2)
          ORDER BY d.id
          LIMIT $3"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(corpus)
        .bind(cursor)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}

/// One document with pre-embedded chunks to upsert atomically inside an already-verified writer tx.
pub struct UpsertDocument<'a> {
    pub request_id: uuid::Uuid,
    pub schema: &'a str,
    pub corpus_id: &'a str,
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
    pub vectors: &'a [Vec<f32>],
}

/// Atomically create the corpus if absent (locking `FOR NO KEY UPDATE` to prevent concurrent-create
/// drift and upload deadlocks), upsert the document, replace its chunks, and record the receipt
/// inside the caller's already-verified writer transaction.
pub async fn upsert_document_in(tx: &mut PgConnection, u: &UpsertDocument<'_>) -> ApiResult<()> {
    let s = u.schema;
    if !crate::config::is_ident(s) {
        return Err(ApiError::internal("invalid pgvector schema identifier"));
    }
    let store = |e: sqlx::Error| ApiError::internal(format!("vector store write failed: {}", db_kind(&e)));

    // Idempotent receipt check inside the same transaction: if this exact operation already
    // committed in pgvector before a control-DB failure, return Ok without mutating.
    let receipt_check = format!("SELECT EXISTS(SELECT 1 FROM {s}.ingest_receipts WHERE request_id = $1)");
    let already_applied: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(receipt_check))
        .bind(u.request_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(store)?;
    if already_applied {
        return Ok(());
    }

    if let Some(ctitle) = u.corpus_title {
        let ins_corpus = format!(
            "INSERT INTO {s}.corpora (id, title, embedding_resource, embedding_model, model_version, dimension)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO NOTHING"
        );
        sqlx::query(sqlx::AssertSqlSafe(ins_corpus))
            .bind(u.corpus_id)
            .bind(ctitle)
            .bind(u.embedding_resource)
            .bind(u.embedding_model)
            .bind(u.model_version)
            .bind(u.dimension)
            .execute(&mut *tx)
            .await
            .map_err(store)?;
    }

    let lock_corpus = format!(
        "SELECT embedding_resource, embedding_model, model_version, dimension
           FROM {s}.corpora WHERE id = $1 FOR NO KEY UPDATE"
    );
    let existing: Option<CorpusMeta> = sqlx::query_as(sqlx::AssertSqlSafe(lock_corpus))
        .bind(u.corpus_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store)?;
    let Some(meta) = existing else {
        return Err(ApiError::new(kernel::Code::NotFound));
    };
    if meta.embedding_resource != u.embedding_resource
        || meta.embedding_model != u.embedding_model
        || meta.model_version != u.model_version
        || meta.dimension != u.dimension
    {
        return Err(ApiError::with_message(
            kernel::Code::Conflict,
            "Corpus embedding metadata changed concurrently and no longer matches this embedding.",
        ));
    }

    let upsert_doc = format!(
        "INSERT INTO {s}.documents (corpus_id, id, title, source_ref, visibility)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (corpus_id, id) DO UPDATE
           SET title = EXCLUDED.title,
               source_ref = EXCLUDED.source_ref,
               visibility = EXCLUDED.visibility"
    );
    sqlx::query(sqlx::AssertSqlSafe(upsert_doc))
        .bind(u.corpus_id)
        .bind(u.document_id)
        .bind(u.title)
        .bind(u.source_ref)
        .bind(u.visibility)
        .execute(&mut *tx)
        .await
        .map_err(store)?;

    let del_chunks = format!("DELETE FROM {s}.chunks WHERE corpus_id = $1 AND document_id = $2");
    sqlx::query(sqlx::AssertSqlSafe(del_chunks))
        .bind(u.corpus_id)
        .bind(u.document_id)
        .execute(&mut *tx)
        .await
        .map_err(store)?;

    let ins_chunk = format!(
        "INSERT INTO {s}.chunks (corpus_id, document_id, ord, content, embedding)
         VALUES ($1, $2, $3, $4, $5::vector)"
    );
    for (ord, (text, vec)) in u.chunks.iter().zip(u.vectors.iter()).enumerate() {
        sqlx::query(sqlx::AssertSqlSafe(ins_chunk.clone()))
            .bind(u.corpus_id)
            .bind(u.document_id)
            .bind(i32::try_from(ord).unwrap_or(i32::MAX))
            .bind(text)
            .bind(vector_literal(vec))
            .execute(&mut *tx)
            .await
            .map_err(store)?;
    }

    let touch = format!("UPDATE {s}.corpora SET loaded_at = now() WHERE id = $1");
    sqlx::query(sqlx::AssertSqlSafe(touch))
        .bind(u.corpus_id)
        .execute(&mut *tx)
        .await
        .map_err(store)?;

    let ins_receipt =
        format!("INSERT INTO {s}.ingest_receipts (request_id, corpus_id, document_id) VALUES ($1, $2, $3)");
    sqlx::query(sqlx::AssertSqlSafe(ins_receipt))
        .bind(u.request_id)
        .bind(u.corpus_id)
        .bind(u.document_id)
        .execute(&mut *tx)
        .await
        .map_err(store)?;

    Ok(())
}

/// Check whether a specific ingestion `request_id` already committed in `ingest_receipts` inside
/// the caller's verified writer transaction.
pub async fn receipt_exists_in(
    conn: &mut PgConnection,
    schema: &str,
    request_id: uuid::Uuid,
) -> ApiResult<bool> {
    if !crate::config::is_ident(schema) {
        return Err(ApiError::internal("invalid pgvector schema identifier"));
    }
    let sql = format!("SELECT EXISTS(SELECT 1 FROM {schema}.ingest_receipts WHERE request_id = $1)");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(request_id)
        .fetch_one(conn)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}

/// Check whether a document exists in a pgvector corpus inside the caller's verified transaction.
pub async fn document_exists_in(
    conn: &mut PgConnection,
    schema: &str,
    corpus_id: &str,
    document_id: &str,
) -> ApiResult<bool> {
    if !crate::config::is_ident(schema) {
        return Err(ApiError::internal("invalid pgvector schema identifier"));
    }
    let sql = format!("SELECT EXISTS(SELECT 1 FROM {schema}.documents WHERE corpus_id = $1 AND id = $2)");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(corpus_id)
        .bind(document_id)
        .fetch_one(conn)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
}

/// Delete one document (and its cascaded chunks) inside the caller's verified writer transaction.
pub async fn delete_document_in(
    tx: &mut PgConnection,
    schema: &str,
    corpus_id: &str,
    document_id: &str,
) -> ApiResult<u64> {
    if !crate::config::is_ident(schema) {
        return Err(ApiError::internal("invalid pgvector schema identifier"));
    }
    let store = |e: sqlx::Error| ApiError::internal(format!("vector store write failed: {}", db_kind(&e)));
    let sql = format!("DELETE FROM {schema}.documents WHERE corpus_id = $1 AND id = $2");
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(corpus_id)
        .bind(document_id)
        .execute(tx)
        .await
        .map_err(store)?;
    Ok(done.rows_affected())
}
