//! Two-lock advisory barrier serializing fenced pooled writes with serve ownership handoff.

use std::time::Duration;

use sqlx::{Connection, PgConnection, PgPool};

pub const LOCK_NAMESPACE: i32 = 0x4b55_524f; // KURO
pub const OWNER_LOCK_ID: i32 = 0x4b45_4550; // KEEP
pub const WRITE_FENCE_LOCK_ID: i32 = 0x4b45_4551;

/// Identifies the dedicated PostgreSQL backend holding the serve ownership advisory lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServeFence {
    pub pid: i32,
    pub backend_start: time::OffsetDateTime,
    pub namespace: i32,
    pub owner_lock_id: i32,
    pub write_fence_id: i32,
}

/// Try to acquire the exclusive session-level serve ownership advisory lock on `conn` and record
/// its `(pid, backend_start)` identity. Returns `Ok(None)` if another session holds it.
pub async fn acquire_owner_lock(conn: &mut PgConnection) -> Result<Option<ServeFence>, sqlx::Error> {
    acquire_owner_lock_with_keys(conn, LOCK_NAMESPACE, OWNER_LOCK_ID, WRITE_FENCE_LOCK_ID).await
}

/// Variant of [`acquire_owner_lock`] with caller-supplied advisory keys for test isolation.
pub async fn acquire_owner_lock_with_keys(
    conn: &mut PgConnection,
    namespace: i32,
    owner_lock_id: i32,
    write_fence_id: i32,
) -> Result<Option<ServeFence>, sqlx::Error> {
    let (pid, backend_start): (Option<i32>, Option<time::OffsetDateTime>) = sqlx::query_as(
        "SELECT CASE WHEN pg_catalog.pg_try_advisory_lock($1, $2)
                     THEN pg_catalog.pg_backend_pid()
                     ELSE NULL
                END,
                (SELECT a.backend_start
                   FROM pg_catalog.pg_stat_activity a
                  WHERE a.pid = pg_catalog.pg_backend_pid())",
    )
    .bind(namespace)
    .bind(owner_lock_id)
    .fetch_one(&mut *conn)
    .await?;
    let Some(pid) = pid else {
        return Ok(None);
    };
    let Some(backend_start) = backend_start else {
        return Err(sqlx::Error::Protocol(
            "missing pg_stat_activity.backend_start for serve lock session".into(),
        ));
    };
    Ok(Some(ServeFence {
        pid,
        backend_start,
        namespace,
        owner_lock_id,
        write_fence_id,
    }))
}

/// Acquire and immediately commit an exclusive transaction-scoped barrier lock so every prior
/// owner's in-flight `ShareLock` write transaction finishes or rolls back before returning.
pub async fn wait_for_previous_owner_writes(
    conn: &mut PgConnection,
    fence: ServeFence,
    timeout: Duration,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    let ms = timeout.as_millis().clamp(1, i32::MAX as u128);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL lock_timeout = '{ms}ms'")))
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock($1, $2)")
        .bind(fence.namespace)
        .bind(fence.write_fence_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Begin a PostgreSQL transaction, optionally applying local statement/lock bounds and fencing
/// against `fence` via a shared write-barrier lock held until commit or rollback.
pub async fn begin_fenced_tx<'a>(
    db: &'a PgPool,
    fence: Option<ServeFence>,
    tx_timeout: Option<Duration>,
) -> Result<Option<sqlx::Transaction<'a, sqlx::Postgres>>, sqlx::Error> {
    let mut tx = db.begin().await?;
    if let Some(t) = tx_timeout {
        let ms = t.as_millis().clamp(1, i32::MAX as u128);
        let limits = format!(
            "SET LOCAL lock_timeout = '{ms}ms'; \
             SET LOCAL statement_timeout = '{ms}ms'; \
             SET LOCAL idle_in_transaction_session_timeout = '{ms}ms'"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(limits))
            .execute(&mut *tx)
            .await?;
    }
    let Some(f) = fence else {
        return Ok(Some(tx));
    };
    if !fence_tx(&mut tx, f).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    Ok(Some(tx))
}

/// Acquire `ShareLock(K2)` on `tx` and check in a separate statement that `fence` still holds `K1`.
pub async fn fence_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fence: ServeFence,
) -> Result<bool, sqlx::Error> {
    // Acquire ShareLock before inspecting pg_locks in a separate round trip so ownership handoff
    // cannot interleave between checking ownership and committing the write.
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock_shared($1, $2)")
        .bind(fence.namespace)
        .bind(fence.write_fence_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
               FROM pg_catalog.pg_locks l
               JOIN pg_catalog.pg_stat_activity a ON a.pid = l.pid
              WHERE l.database = (
                        SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database()
                    )
                AND l.locktype = 'advisory'
                AND l.pid = $1
                AND a.backend_start = $2
                AND l.classid = $3::int4::oid
                AND l.objid = $4::int4::oid
                AND l.objsubid = 2
                AND l.mode = 'ExclusiveLock'
                AND l.granted
         )",
    )
    .bind(fence.pid)
    .bind(fence.backend_start)
    .bind(fence.namespace)
    .bind(fence.owner_lock_id)
    .fetch_one(&mut **tx)
    .await
}
