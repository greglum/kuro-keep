//! Health and readiness, on every origin, without detail.

use axum::{Router, extract::State, http::StatusCode, routing::get};
use kernel::Kernel;

pub fn router() -> Router<Kernel> {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
}

async fn ready(State(k): State<Kernel>) -> StatusCode {
    let db = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&k.db)
        .await
        .is_ok();
    let expected = kernel::MIGRATOR
        .iter()
        .filter(|m| m.migration_type.is_up_migration())
        .count() as i64;
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(&k.db)
        .await
        .unwrap_or(-1);
    let migrated = applied == expected;
    let writable = tokio::fs::metadata(&k.config.artifacts_dir)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if db && migrated && writable {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
