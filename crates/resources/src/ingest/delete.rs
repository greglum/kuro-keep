//! Two-phase destination-bound document deletion: revokes `document_grants` and records a
//! tombstone bound to `(resource_revision, store_system_id, store_database, store_schema)`
//! BEFORE deleting from pgvector. Retries refuse destination mismatches while retaining the
//! tombstone, and allow recovery if a newer monotonic revision points back to the original store.

use kernel::{
    ApiError, ApiResult, Code,
    audit::{self, Event},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    guard::{advance_document_generation, claim_mutable_store, lock_document},
    writer::{StoreIdentity, WriterOp, acquire_writer_permit, open_verified_writer_tx, read_db_identity},
};
use crate::{config::load_revision, search::pgvector, state::State};

#[derive(sqlx::FromRow)]
struct Tombstone {
    resource_revision: i32,
    store_system_id: i64,
    store_database: String,
    store_schema: String,
}

impl Tombstone {
    fn matches_store(&self, s: &StoreIdentity) -> bool {
        self.store_system_id == s.system_identifier
            && self.store_database == s.database
            && self.store_schema == s.schema
    }
}

pub async fn execute_delete(
    state: &State,
    actor: Uuid,
    ctx_id: Uuid,
    id: &str,
    corpus: &str,
    document_id: &str,
) -> ApiResult<Value> {
    let _permit = acquire_writer_permit(state).await?;

    // Phase 1: lock doc + resource, verify destination against any existing tombstone (or verify
    // document existence if new), revoke document_grants and persist tombstone BEFORE vector delete.
    let (target_rev, target_store) = {
        let mut tx = state.kernel.db.begin().await?;
        lock_document(&mut tx, id, corpus, document_id).await?;
        let cur_rev: Option<i32> =
            sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1 FOR SHARE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let cur_rev = cur_rev.ok_or_else(|| ApiError::new(Code::NotFound))?;

        let existing_marker: Option<Tombstone> = sqlx::query_as(
            "SELECT resource_revision, store_system_id, store_database, store_schema
               FROM corpus_document_deletions
              WHERE resource_id = $1 AND corpus = $2 AND document_id = $3 FOR UPDATE",
        )
        .bind(id)
        .bind(corpus)
        .bind(document_id)
        .fetch_optional(&mut *tx)
        .await?;

        let ctrl_id = read_db_identity(&mut tx).await?;
        let (_, cfg, _) = load_revision(&mut tx, id, cur_rev).await?;
        let (pool, mut wtx, store_id) = open_verified_writer_tx(
            state,
            id,
            cur_rev,
            &cfg,
            &ctrl_id,
            WriterOp::Delete,
            state.kernel.config.limits.sql_timeout_ms,
        )
        .await?;

        if let Some(marker) = &existing_marker {
            drop(wtx);
            pool.close().await;
            if !marker.matches_store(&store_id) {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    format!(
                        "Deletion is pending for revision {} (store {}.{}); save a revision targeting that store to finish cleanup.",
                        marker.resource_revision, marker.store_database, marker.store_schema
                    ),
                ));
            }
        } else {
            let exists = pgvector::document_exists_in(&mut wtx, &store_id.schema, corpus, document_id).await;
            drop(wtx);
            pool.close().await;
            if !exists? {
                return Err(ApiError::new(Code::NotFound));
            }
        }

        claim_mutable_store(&mut tx, &store_id, id).await?;

        // Advance per-document generation so any older pending/embedded upload that never wrote
        // to pgvector is permanently superseded and cannot resurrect this document.
        advance_document_generation(&mut tx, id, corpus, document_id).await?;

        let removed = sqlx::query(
            "DELETE FROM document_grants WHERE resource_id = $1 AND corpus = $2 AND document_id = $3",
        )
        .bind(id)
        .bind(corpus)
        .bind(document_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query(
            "INSERT INTO corpus_document_deletions (
                resource_id, resource_revision, store_system_id, store_database, store_schema,
                corpus, document_id, grants_removed
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (resource_id, corpus, document_id) DO UPDATE
               SET grants_removed = corpus_document_deletions.grants_removed + EXCLUDED.grants_removed",
        )
        .bind(id)
        .bind(cur_rev)
        .bind(store_id.system_identifier)
        .bind(&store_id.database)
        .bind(&store_id.schema)
        .bind(corpus)
        .bind(document_id)
        .bind(i64::try_from(removed).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        (cur_rev, store_id)
    };

    // Phase 2: re-lock doc + resource + tombstone, verify revision and verified store still match
    // the tombstone, delete from pgvector, clear tombstone and audit.
    let mut tx = state.kernel.db.begin().await?;
    lock_document(&mut tx, id, corpus, document_id).await?;
    let cur_rev: Option<i32> =
        sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1 FOR SHARE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let marker: Option<Tombstone> = sqlx::query_as(
        "SELECT resource_revision, store_system_id, store_database, store_schema
           FROM corpus_document_deletions
          WHERE resource_id = $1 AND corpus = $2 AND document_id = $3 FOR UPDATE",
    )
    .bind(id)
    .bind(corpus)
    .bind(document_id)
    .fetch_optional(&mut *tx)
    .await?;
    if cur_rev != Some(target_rev) || !marker.as_ref().is_some_and(|m| m.matches_store(&target_store)) {
        return Err(ApiError::with_message(
            Code::Conflict,
            "Vector resource destination changed during deletion; retry once destination matches tombstone.",
        ));
    }

    let ctrl_id = read_db_identity(&mut tx).await?;
    let (_, cfg, _) = load_revision(&mut tx, id, target_rev).await?;
    let (writer_pool, mut wtx, verified_store) = open_verified_writer_tx(
        state,
        id,
        target_rev,
        &cfg,
        &ctrl_id,
        WriterOp::Delete,
        state.kernel.config.limits.sql_timeout_ms,
    )
    .await?;
    if verified_store != target_store {
        drop(wtx);
        writer_pool.close().await;
        return Err(ApiError::with_message(
            Code::Conflict,
            "Verified vector store destination no longer matches pending deletion tombstone.",
        ));
    }
    if let Err(e) = claim_mutable_store(&mut tx, &verified_store, id).await {
        drop(wtx);
        writer_pool.close().await;
        return Err(e);
    }
    let del_res =
        match pgvector::delete_document_in(&mut wtx, &verified_store.schema, corpus, document_id).await {
            Ok(n) => wtx.commit().await.map(|()| n).map_err(|e| {
                ApiError::internal(format!(
                    "vector store delete commit failed: {}",
                    crate::state::db_kind(&e)
                ))
            }),
            Err(e) => {
                drop(wtx);
                Err(e)
            }
        };
    writer_pool.close().await;
    del_res?;

    let extra = sqlx::query(
        "DELETE FROM document_grants WHERE resource_id = $1 AND corpus = $2 AND document_id = $3",
    )
    .bind(id)
    .bind(corpus)
    .bind(document_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let prev: Option<i64> = sqlx::query_scalar(
        "DELETE FROM corpus_document_deletions
          WHERE resource_id = $1 AND corpus = $2 AND document_id = $3
          RETURNING grants_removed",
    )
    .bind(id)
    .bind(corpus)
    .bind(document_id)
    .fetch_optional(&mut *tx)
    .await?;
    let total_removed = prev
        .unwrap_or(0)
        .saturating_add(i64::try_from(extra).unwrap_or(0));

    let target = format!("{id}/{corpus}/{document_id}");
    let detail = json!({
        "resource": id,
        "corpus": corpus,
        "document_id": document_id,
        "grants_removed": total_removed,
    });
    audit::record(
        &mut *tx,
        Event::success(
            actor,
            ctx_id,
            "corpus_document.delete",
            ("corpus_document", &target),
            detail.clone(),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(detail)
}
