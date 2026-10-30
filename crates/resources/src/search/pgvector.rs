//! The pgvector store: corpora, documents and chunks in the vector resource's own PostgreSQL
//! schema (deploy/local/seed/02_vector_store.sql), loaded offline by `loader`. Visibility is
//! filtered in the SQL `WHERE` before ranking: corpus-visible documents, plus the restricted
//! documents the user holds document grants for. The only filter field is `document_id`.

use kernel::{ApiError, ApiResult};
use serde_json::Value;
use sqlx::PgPool;

use super::{
    Hit,
    filter::{Checked, Declared, Kind},
};
use crate::state::db_kind;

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

pub async fn rank(pool: &PgPool, r: Rank<'_>) -> ApiResult<Vec<Hit>> {
    let s = r.schema;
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
        "SET LOCAL statement_timeout = {}",
        r.timeout_ms
    )))
    .execute(&mut *tx)
    .await
    .map_err(store)?;
    let rows: Vec<(String, String, String, i32, String, f64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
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
    Ok(rows
        .into_iter()
        .map(|(id, title, source_ref, ord, text, score)| Hit {
            text,
            document_id: id,
            title: Some(title),
            source: Some(source_ref),
            chunk: Some(ord),
            score,
            metadata: serde_json::Map::new(),
        })
        .collect())
}

/// Id and title of the named corpora only: no per-corpus counts, for the app view.
pub async fn corpus_titles(pool: &PgPool, schema: &str, ids: &[String]) -> ApiResult<Vec<(String, String)>> {
    let sql = format!("SELECT id, title FROM {schema}.corpora WHERE id = ANY($1)");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("vector store read failed: {}", db_kind(&e))))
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
