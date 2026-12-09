//! Bounded PostgreSQL backend identity check and termination reaper for failed release recovery.

use std::{sync::Arc, time::Duration};

async fn backend_still_present(
    db: &sqlx::PgPool,
    pid: i32,
    backend_start: time::OffsetDateTime,
) -> Option<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM pg_stat_activity
              WHERE datname = current_database()
                AND pid = $1
                AND backend_start = $2
         )",
    )
    .bind(pid)
    .bind(backend_start)
    .fetch_one(db)
    .await
    .ok()
}

pub(super) async fn terminate_recovery_backend(
    db: &sqlx::PgPool,
    pid: i32,
    backend_start: time::OffsetDateTime,
    lock: &Arc<std::fs::File>,
    cleanup_deadline: tokio::time::Instant,
) {
    const TERM_SQL: &str = "SELECT pg_catalog.pg_terminate_backend(a.pid, $3)
                              FROM pg_stat_activity a
                             WHERE a.datname = current_database()
                               AND a.pid = $1
                               AND a.backend_start = $2";
    let rem = cleanup_deadline.saturating_duration_since(tokio::time::Instant::now());
    if !rem.is_zero() {
        let term_ms = (rem * 3 / 4).as_millis().clamp(1, 1500) as i64;
        let _ = tokio::time::timeout_at(
            cleanup_deadline,
            sqlx::query(TERM_SQL)
                .bind(pid)
                .bind(backend_start)
                .bind(term_ms)
                .execute(db),
        )
        .await;
        if matches!(
            tokio::time::timeout_at(cleanup_deadline, backend_still_present(db, pid, backend_start),).await,
            Ok(Some(false))
        ) {
            return;
        }
    }
    tracing::warn!(
        pid,
        "could not confirm recovery backend termination within recovery budget; keeping staging lock reaper until exit"
    );
    // Keep the staging lock held in the reaper until PostgreSQL confirms the backend exited
    // (or the runtime exits cleanly on process shutdown).
    let db = db.clone();
    let hold = Arc::clone(lock);
    drop(tokio::spawn(async move {
        let _hold = hold;
        loop {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query(TERM_SQL)
                    .bind(pid)
                    .bind(backend_start)
                    .bind(1000_i64)
                    .execute(&db),
            )
            .await;
            if matches!(
                tokio::time::timeout(
                    Duration::from_millis(500),
                    backend_still_present(&db, pid, backend_start),
                )
                .await,
                Ok(Some(false))
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }));
}
