//! Control-database coordination guards for runtime pgvector ingestion:
//! per-document advisory locks, pending-deletion checks, monotonic per-document generations,
//! and exclusive mutable `(store_system_id, store_database, store_schema)` ownership.

use std::collections::HashMap;

use kernel::{ApiError, ApiResult, Code};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::writer::StoreIdentity;
use crate::state::db_kind;

pub async fn lock_document(
    conn: &mut PgConnection,
    resource_id: &str,
    corpus: &str,
    document_id: &str,
) -> ApiResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(format('doc:%s:%s:%s', $1, $2, $3), 0))")
        .bind(resource_id)
        .bind(corpus)
        .bind(document_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn has_pending_deletion(
    conn: &mut PgConnection,
    resource_id: &str,
    corpus: &str,
    document_id: &str,
) -> ApiResult<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM corpus_document_deletions WHERE resource_id = $1 AND corpus = $2 AND document_id = $3)",
    )
    .bind(resource_id)
    .bind(corpus)
    .bind(document_id)
    .fetch_one(conn)
    .await?;
    Ok(exists)
}

pub async fn advance_document_generation(
    conn: &mut PgConnection,
    resource_id: &str,
    corpus: &str,
    document_id: &str,
) -> ApiResult<i64> {
    let generation: i64 = sqlx::query_scalar(
        "INSERT INTO corpus_document_generations (resource_id, corpus, document_id, generation)
         VALUES ($1, $2, $3, 1)
         ON CONFLICT (resource_id, corpus, document_id) DO UPDATE
           SET generation = corpus_document_generations.generation + 1
         RETURNING generation",
    )
    .bind(resource_id)
    .bind(corpus)
    .bind(document_id)
    .fetch_one(conn)
    .await?;
    Ok(generation)
}

pub async fn current_document_generation(
    conn: &mut PgConnection,
    resource_id: &str,
    corpus: &str,
    document_id: &str,
) -> ApiResult<i64> {
    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM corpus_document_generations
          WHERE resource_id = $1 AND corpus = $2 AND document_id = $3",
    )
    .bind(resource_id)
    .bind(corpus)
    .bind(document_id)
    .fetch_optional(conn)
    .await?;
    Ok(generation.unwrap_or(0))
}

/// Read-only ownership check for preflight: refuses with 409 Conflict if another resource already
/// owns `(store_system_id, store_database, store_schema)`, without inserting or claiming a row.
pub async fn check_mutable_store_owner(
    db: &PgPool,
    store: &StoreIdentity,
    resource_id: &str,
) -> ApiResult<()> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT resource_id FROM corpus_mutable_stores
          WHERE store_system_id = $1 AND store_database = $2 AND store_schema = $3",
    )
    .bind(store.system_identifier)
    .bind(&store.database)
    .bind(&store.schema)
    .fetch_optional(db)
    .await?;
    if let Some(owner) = owner
        && owner != resource_id
    {
        return Err(ApiError::with_message(
            Code::Conflict,
            "This pgvector store and schema are exclusively owned for runtime mutations by another resource.",
        ));
    }
    Ok(())
}

/// Claim exclusive runtime-mutation ownership of `(store_system_id, store_database, store_schema)`
/// for `resource_id`, refusing if another resource already owns it.
pub async fn claim_mutable_store(
    conn: &mut PgConnection,
    store: &StoreIdentity,
    resource_id: &str,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO corpus_mutable_stores (store_system_id, store_database, store_schema, resource_id)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (store_system_id, store_database, store_schema) DO NOTHING",
    )
    .bind(store.system_identifier)
    .bind(&store.database)
    .bind(&store.schema)
    .bind(resource_id)
    .execute(&mut *conn)
    .await?;
    let owner: String = sqlx::query_scalar(
        "SELECT resource_id FROM corpus_mutable_stores
          WHERE store_system_id = $1 AND store_database = $2 AND store_schema = $3 FOR SHARE",
    )
    .bind(store.system_identifier)
    .bind(&store.database)
    .bind(&store.schema)
    .fetch_one(&mut *conn)
    .await?;
    if owner != resource_id {
        return Err(ApiError::with_message(
            Code::Conflict,
            "This pgvector store and schema are exclusively owned for runtime mutations by another resource.",
        ));
    }
    Ok(())
}

/// Verify a store identity `(sys_id, db_name, in_recovery, schema)` may be read by `resource_id`:
/// if registered as mutable in `corpus_mutable_stores`, only its owning resource may read it, and
/// reads must hit the primary database (`!in_recovery`).
pub async fn check_store_identity_readable(
    db: &PgPool,
    sys_id: i64,
    db_name: &str,
    in_recovery: bool,
    schema: &str,
    resource_id: &str,
) -> ApiResult<()> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT resource_id FROM corpus_mutable_stores
          WHERE store_system_id = $1 AND store_database = $2 AND store_schema = $3",
    )
    .bind(sys_id)
    .bind(db_name)
    .bind(schema)
    .fetch_optional(db)
    .await?;
    if let Some(owner) = owner {
        if owner != resource_id {
            return Err(ApiError::with_message(
                Code::Conflict,
                "This pgvector store and schema are exclusively owned for runtime mutations by another resource.",
            ));
        }
        if in_recovery {
            return Err(ApiError::with_message(
                Code::Unavailable,
                "Mutable pgvector corpora must be searched on the primary database, not a read replica.",
            ));
        }
    }
    Ok(())
}

/// Verify a pgvector resource may serve searches from `(pool, schema)`.
pub async fn check_store_readable(
    db: &PgPool,
    pool: &PgPool,
    schema: &str,
    resource_id: &str,
) -> ApiResult<()> {
    let (sys_id, db_name, in_recovery): (i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()),
                current_database(), pg_is_in_recovery()",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| {
        ApiError::with_message(
            Code::Unavailable,
            format!("Cannot inspect pgvector reader database ({}).", db_kind(&e)),
        )
    })?;
    check_store_identity_readable(db, sys_id, &db_name, in_recovery, schema, resource_id).await
}

/// Snapshot a user's live `document_grants` and each granted document's current generation
/// immediately before `pgvector::rank` runs (after the query embedding call).
pub async fn snapshot_restricted_grants(
    db: &PgPool,
    principal: Uuid,
    resource_id: &str,
    corpus: &str,
) -> ApiResult<(Vec<String>, HashMap<String, i64>)> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT g.document_id, COALESCE(gen.generation, 0)
           FROM document_grants g
           LEFT JOIN corpus_document_generations gen
             ON gen.resource_id = g.resource_id
            AND gen.corpus = g.corpus
            AND gen.document_id = g.document_id
          WHERE g.principal_id = $1 AND g.resource_id = $2 AND g.corpus = $3
            AND NOT EXISTS (
                SELECT 1 FROM corpus_document_deletions d
                 WHERE d.resource_id = g.resource_id
                   AND d.corpus = g.corpus
                   AND d.document_id = g.document_id
            )",
    )
    .bind(principal)
    .bind(resource_id)
    .bind(corpus)
    .fetch_all(db)
    .await?;
    let mut ids = Vec::with_capacity(rows.len());
    let mut gens = HashMap::with_capacity(rows.len());
    for (doc_id, generation) in rows {
        ids.push(doc_id.clone());
        gens.insert(doc_id, generation);
    }
    Ok((ids, gens))
}

/// Post-rank authorization verification against the EXACT `(system_identifier, database, in_recovery)`
/// observed inside the ranking transaction, plus grant & generation revalidation for every
/// restricted document returned by ranking.
#[allow(clippy::too_many_arguments)]
pub async fn verify_rank_authorization(
    db: &PgPool,
    principal: Uuid,
    resource_id: &str,
    schema: &str,
    corpus: &str,
    system_identifier: i64,
    database: &str,
    in_recovery: bool,
    restricted_doc_ids: &[String],
    before_gens: &HashMap<String, i64>,
) -> ApiResult<()> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT resource_id FROM corpus_mutable_stores
          WHERE store_system_id = $1 AND store_database = $2 AND store_schema = $3",
    )
    .bind(system_identifier)
    .bind(database)
    .bind(schema)
    .fetch_optional(db)
    .await?;
    if let Some(owner) = owner {
        if owner != resource_id {
            return Err(ApiError::with_message(
                Code::Conflict,
                "This pgvector store and schema are exclusively owned for runtime mutations by another resource.",
            ));
        }
        if in_recovery {
            return Err(ApiError::with_message(
                Code::Unavailable,
                "Mutable pgvector corpora must be searched on the primary database, not a read replica.",
            ));
        }
    }
    if restricted_doc_ids.is_empty() {
        return Ok(());
    }
    let live: Vec<(String, i64)> = sqlx::query_as(
        "SELECT g.document_id, COALESCE(gen.generation, 0)
           FROM document_grants g
           LEFT JOIN corpus_document_generations gen
             ON gen.resource_id = g.resource_id
            AND gen.corpus = g.corpus
            AND gen.document_id = g.document_id
          WHERE g.principal_id = $1 AND g.resource_id = $2 AND g.corpus = $3
            AND g.document_id = ANY($4)
            AND NOT EXISTS (
                SELECT 1 FROM corpus_document_deletions d
                 WHERE d.resource_id = g.resource_id
                   AND d.corpus = g.corpus
                   AND d.document_id = g.document_id
            )",
    )
    .bind(principal)
    .bind(resource_id)
    .bind(corpus)
    .bind(restricted_doc_ids)
    .fetch_all(db)
    .await?;
    let live_map: HashMap<&str, i64> = live.iter().map(|(d, g)| (d.as_str(), *g)).collect();
    for doc_id in restricted_doc_ids {
        let Some(&after_gen) = live_map.get(doc_id.as_str()) else {
            return Err(ApiError::with_message(
                Code::Conflict,
                "Document authorization changed during search; retry the query.",
            ));
        };
        let before_gen = before_gens.get(doc_id).copied().unwrap_or(0);
        if after_gen != before_gen {
            return Err(ApiError::with_message(
                Code::Conflict,
                "Document was replaced or deleted during search; retry the query.",
            ));
        }
    }
    Ok(())
}
