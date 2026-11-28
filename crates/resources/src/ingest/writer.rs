//! Bounded pgvector writer pool acquisition, secret-scope re-verification, distinct control-DB
//! identity enforcement (typed `system_identifier`), reader/writer store-identity parity,
//! effective read-only checks, and individual table privilege preflight.

use std::time::Duration;

use kernel::{ApiError, ApiResult, Code};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    config::{ResourceConfig, load_revision},
    state::{Client, State, db_kind},
};

#[derive(Clone, Copy)]
pub enum WriterOp {
    Upsert,
    Delete,
}

/// Typed cluster/database/role identity immune to session `DateStyle` or `TimeZone` settings.
#[derive(Clone, PartialEq, Eq)]
pub struct DbIdentity {
    pub system_identifier: i64,
    pub database: String,
    pub role: String,
}

/// Verified destination store identity (stable across primary + streaming read replicas and
/// across monotonic recovery revisions pointing back to the same store/schema).
#[derive(Clone, PartialEq, Eq)]
pub struct StoreIdentity {
    pub system_identifier: i64,
    pub database: String,
    pub schema: String,
}

pub async fn read_db_identity(conn: &mut PgConnection) -> ApiResult<DbIdentity> {
    let (sys_id, db, role): (i64, String, String) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()), current_database(), current_user",
    )
    .fetch_one(conn)
    .await?;
    Ok(DbIdentity {
        system_identifier: sys_id,
        database: db,
        role,
    })
}

pub async fn load_pgvector(state: &State, id: &str) -> ApiResult<(i32, bool, ResourceConfig)> {
    let mut conn = state.kernel.db.acquire().await?;
    let row: Option<(i32, bool)> =
        sqlx::query_as("SELECT current_revision, enabled FROM resources WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let (rev, enabled) = row.ok_or_else(|| ApiError::new(Code::NotFound))?;
    let (_, cfg, _) = load_revision(&mut conn, id, rev).await?;
    Ok((rev, enabled, cfg))
}

pub async fn acquire_writer_permit(state: &State) -> ApiResult<OwnedSemaphorePermit> {
    tokio::time::timeout(Duration::from_secs(5), state.writer_slots.clone().acquire_owned())
        .await
        .map_err(|_| ApiError::new(Code::Overloaded))?
        .map_err(|_| ApiError::new(Code::Unavailable))
}

/// Open a 1-connection writer pool under an already-held `writer_slots` permit, begin a
/// transaction immediately with `SET LOCAL statement_timeout`, and verify secret scope, distinct
/// control-DB/role identity, primary-only reader/writer store parity, effective
/// `transaction_read_only`, and every individual schema/table privilege INSIDE that exact
/// transaction so proxies or reconnects cannot route verification and mutation to different backends.
#[allow(clippy::too_many_arguments)]
pub async fn open_verified_writer_tx(
    state: &State,
    resource_id: &str,
    rev: i32,
    cfg: &ResourceConfig,
    ctrl_id: &DbIdentity,
    op: WriterOp,
    timeout_ms: u64,
) -> ApiResult<(PgPool, Transaction<'static, Postgres>, StoreIdentity)> {
    let ResourceConfig::Vector(v) = cfg else {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "Document ingestion applies to pgvector vector resources only.",
        ));
    };
    let Some((writer_url, schema)) = v.pgvector_writer() else {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "This pgvector resource has no writer_database_url configured.",
        )
        .fix("Save a resource revision with writer_database_url pointing to a writable pgvector role."));
    };
    cfg.check_database_ref(&state.kernel).await.map_err(|e| {
        ApiError::with_message(
            Code::Unavailable,
            e.message
                .unwrap_or_else(|| crate::config::RESERVED_SECRET.to_owned()),
        )
    })?;

    // Resolve the resource's reader store identity (`system_identifier` + `current_database()`),
    // requiring the reader to target the primary database (not a streaming read replica) so
    // visibility restrictions and deletions are immediately linearizable on subsequent searches.
    let Client::Pool(reader_pool) = state.client(resource_id, rev, cfg).await? else {
        return Err(ApiError::internal("vector resource built a non-pool client"));
    };
    let (reader_sys_id, reader_db, reader_in_recovery): (i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()),
                current_database(), pg_is_in_recovery()",
    )
    .fetch_one(&reader_pool)
    .await
    .map_err(|e| {
        ApiError::with_message(
            Code::Unavailable,
            format!("Cannot reach pgvector reader database ({}).", db_kind(&e)),
        )
    })?;
    if reader_in_recovery {
        return Err(ApiError::validation(
            "Mutable pgvector resources require database_url to target the primary database, not a read replica.",
        )
        .field("/writer_database_url"));
    }
    let reader_store = (reader_sys_id, reader_db);

    let pool = crate::sql::pg_pool(&state.kernel, writer_url, 1).await?;
    let mut wtx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            pool.close().await;
            return Err(ApiError::with_message(
                Code::Unavailable,
                format!("Cannot reach pgvector writer database ({}).", db_kind(&e)),
            ));
        }
    };
    if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL statement_timeout = {timeout_ms}"
    )))
    .execute(&mut *wtx)
    .await
    {
        drop(wtx);
        pool.close().await;
        return Err(ApiError::with_message(
            Code::Unavailable,
            format!("Cannot configure pgvector writer session ({}).", db_kind(&e)),
        ));
    }
    match verify_writer_conn(&mut wtx, schema, ctrl_id, &reader_store, op).await {
        Ok(()) => Ok((
            pool,
            wtx,
            StoreIdentity {
                system_identifier: reader_store.0,
                database: reader_store.1,
                schema: schema.to_owned(),
            },
        )),
        Err(e) => {
            drop(wtx);
            pool.close().await;
            Err(e)
        }
    }
}

async fn verify_writer_conn(
    conn: &mut PgConnection,
    schema: &str,
    ctrl_id: &DbIdentity,
    reader_store: &(i64, String),
    op: WriterOp,
) -> ApiResult<()> {
    let (sys_id, db, role, ro): (i64, String, String, String) = sqlx::query_as(
        "SELECT (SELECT system_identifier::bigint FROM pg_control_system()),
                current_database(), current_user, current_setting('transaction_read_only')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| {
        ApiError::with_message(
            Code::Unavailable,
            format!("Cannot inspect pgvector writer database ({}).", db_kind(&e)),
        )
    })?;

    let writer_id = DbIdentity {
        system_identifier: sys_id,
        database: db.clone(),
        role,
    };
    if &writer_id == ctrl_id {
        return Err(ApiError::with_message(
            Code::Unavailable,
            "writer_database_url resolves to the control database role.",
        )
        .field("/writer_database_url"));
    }
    if (sys_id, db) != *reader_store {
        return Err(ApiError::validation(
            "writer_database_url and database_url do not target the same PostgreSQL vector store.",
        )
        .field("/writer_database_url"));
    }
    if ro.eq_ignore_ascii_case("on") {
        return Err(
            ApiError::validation("writer_database_url resolves to a read-only PostgreSQL role.")
                .field("/writer_database_url"),
        );
    }

    let priv_sql = match op {
        WriterOp::Upsert => {
            "SELECT has_schema_privilege(current_user, $1, 'USAGE')
                AND has_table_privilege(current_user, format('%I.corpora', $1), 'SELECT')
                AND has_table_privilege(current_user, format('%I.corpora', $1), 'INSERT')
                AND has_table_privilege(current_user, format('%I.corpora', $1), 'UPDATE')
                AND has_table_privilege(current_user, format('%I.documents', $1), 'SELECT')
                AND has_table_privilege(current_user, format('%I.documents', $1), 'INSERT')
                AND has_table_privilege(current_user, format('%I.documents', $1), 'UPDATE')
                AND has_table_privilege(current_user, format('%I.chunks', $1), 'SELECT')
                AND has_table_privilege(current_user, format('%I.chunks', $1), 'INSERT')
                AND has_table_privilege(current_user, format('%I.chunks', $1), 'DELETE')
                AND has_table_privilege(current_user, format('%I.ingest_receipts', $1), 'SELECT')
                AND has_table_privilege(current_user, format('%I.ingest_receipts', $1), 'INSERT')"
        }
        WriterOp::Delete => {
            "SELECT has_schema_privilege(current_user, $1, 'USAGE')
                AND has_table_privilege(current_user, format('%I.documents', $1), 'SELECT')
                AND has_table_privilege(current_user, format('%I.documents', $1), 'DELETE')"
        }
    };
    let ok: bool = sqlx::query_scalar(priv_sql)
        .bind(schema)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| {
            ApiError::with_message(
                Code::Unavailable,
                format!("Cannot verify pgvector writer tables ({}).", db_kind(&e)),
            )
        })?;
    if !ok {
        return Err(ApiError::validation(
            "writer_database_url role lacks required privileges on pgvector corpus tables.",
        )
        .field("/writer_database_url"));
    }
    Ok(())
}

/// Run a short read-only preflight inside a single verified writer transaction under a bounded
/// permit, rolling back the tx and closing the pool before releasing the permit.
pub async fn with_writer_preflight(
    state: &State,
    resource_id: &str,
    rev: i32,
    cfg: &ResourceConfig,
    ctrl_id: &DbIdentity,
    corpus: &str,
) -> ApiResult<(Option<crate::search::pgvector::CorpusMeta>, StoreIdentity)> {
    let _permit = acquire_writer_permit(state).await?;
    let (pool, mut wtx, store) = open_verified_writer_tx(
        state,
        resource_id,
        rev,
        cfg,
        ctrl_id,
        WriterOp::Upsert,
        state.kernel.config.limits.sql_timeout_ms,
    )
    .await?;
    let meta = crate::search::pgvector::corpus_meta(&mut *wtx, &store.schema, corpus).await;
    drop(wtx);
    pool.close().await;
    Ok((meta?, store))
}
