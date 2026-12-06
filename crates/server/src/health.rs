//! Health and readiness, on every origin, without detail.

use axum::{Router, extract::State, http::StatusCode, routing::get};
use kernel::Kernel;

pub fn router() -> Router<Kernel> {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
}

fn expected_migration_versions() -> Vec<i64> {
    kernel::MIGRATOR
        .iter()
        .filter(|m| m.migration_type.is_up_migration())
        .map(|m| m.version)
        .collect()
}

async fn ready(State(k): State<Kernel>) -> StatusCode {
    if !tokio::fs::metadata(&k.config.artifacts_dir)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let versions = expected_migration_versions();
    let expected = versions.len() as i64;
    let applied = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT version) FROM _sqlx_migrations WHERE success AND version = ANY($1)",
    )
    .bind(&versions)
    .fetch_one(&k.db)
    .await;
    if matches!(applied, Ok(count) if count == expected) {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
        time::{Duration, Instant},
    };

    use axum::{body::Body, http::Request};
    use serde_json::json;
    use sqlx::{PgPool, postgres::PgPoolOptions};
    use tower::ServiceExt;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_db_url(name: &str) -> String {
        let base = kernel::env::env_var_chain(&["KUROKEEP_TEST_DATABASE_URL", "MW_TEST_DATABASE_URL"])
            .unwrap_or_else(|| "postgres://postgres:dev@127.0.0.1:55432/mw_server".into());
        let (without_frag, frag) = match base.split_once('#') {
            Some((l, r)) => (l, Some(r)),
            None => (base.as_str(), None),
        };
        let (without_query, query) = match without_frag.split_once('?') {
            Some((l, r)) => (l, Some(r)),
            None => (without_frag, None),
        };
        let scheme_end = without_query.find("://").map(|i| i + 3).unwrap_or(0);
        let prefix = match without_query[scheme_end..].find('/') {
            Some(rel) => &without_query[..scheme_end + rel],
            None => without_query,
        };
        let mut out = format!("{prefix}/{name}");
        if let Some(q) = query {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = frag {
            out.push('#');
            out.push_str(f);
        }
        out
    }

    fn test_kernel(db: PgPool, artifacts_dir: &Path) -> Kernel {
        let cfg: kernel::Config = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "database_url": "env:MW_TEST_UNUSED",
            "artifacts_dir": artifacts_dir,
            "staging_dir": artifacts_dir,
            "console_dir": artifacts_dir,
            "connection_secrets_dir": std::env::temp_dir(),
            "dev_insecure_cookies": true,
            "oidc": { "issuer": "http://127.0.0.1:9", "client_id": "test" },
            "origins": [
                { "host": "console.localhost", "kind": "management", "public_url": "http://console.localhost" }
            ]
        }))
        .expect("config json");
        cfg.validate().expect("valid config");
        Kernel {
            config: Arc::new(cfg),
            db,
        }
    }

    async fn get_status(kernel: Kernel, path: &str) -> StatusCode {
        router()
            .with_state(kernel)
            .oneshot(Request::builder().uri(path).body(Body::empty()).expect("request"))
            .await
            .expect("router")
            .status()
    }

    #[tokio::test]
    async fn readyz_checks_artifacts_dir_and_exact_migration_versions() {
        let url = test_db_url("mw_health_readyz");
        kernel::test_db::create_database(&url, true).await;
        let db = PgPool::connect(&url).await.expect("connect test db");
        let dir = TempDir::new("kg-health-readyz");

        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/healthz").await,
            StatusCode::OK
        );
        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "unmigrated database must return 503"
        );

        kernel::MIGRATOR.run(&db).await.expect("migrate");
        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/readyz").await,
            StatusCode::OK
        );

        let missing_artifacts = dir.path().join("missing");
        assert_eq!(
            get_status(test_kernel(db.clone(), &missing_artifacts), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "missing artifacts_dir must return 503"
        );

        // Extra forward-compatible successful up-migrations must keep readiness green.
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES ($1, 'forward_compat_test', true, $2, 0)",
        )
        .bind(999_999_999_i64)
        .bind(&[0u8][..])
        .execute(&db)
        .await
        .expect("insert forward migration");
        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/readyz").await,
            StatusCode::OK
        );
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
            .bind(999_999_999_i64)
            .execute(&db)
            .await
            .expect("delete forward migration");

        let sample_version = expected_migration_versions()
            .into_iter()
            .next()
            .expect("at least one migration");
        sqlx::query("UPDATE _sqlx_migrations SET success = false WHERE version = $1")
            .bind(sample_version)
            .execute(&db)
            .await
            .expect("mark migration failed");
        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "failed migration row must return 503"
        );
        sqlx::query("UPDATE _sqlx_migrations SET success = true WHERE version = $1")
            .bind(sample_version)
            .execute(&db)
            .await
            .expect("restore migration success");

        // Same row count as expected, but one expected version is missing.
        sqlx::query("UPDATE _sqlx_migrations SET version = $1 WHERE version = $2")
            .bind(888_888_888_i64)
            .bind(sample_version)
            .execute(&db)
            .await
            .expect("swap migration version");
        assert_eq!(
            get_status(test_kernel(db.clone(), dir.path()), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "wrong migration version with matching count must return 503"
        );

        db.close().await;
    }

    #[tokio::test]
    async fn readyz_fails_in_single_acquire_timeout_when_pool_saturated() {
        let url = test_db_url("mw_health_readyz_pool");
        kernel::test_db::create_database(&url, true).await;
        // The 200 ms acquire timeout would also bound the first connect, which
        // can be slow on a busy runner. A lazy pool with `min_connections(1)`
        // opens its one connection in a background task under sqlx's own
        // long deadline, so only the readiness probe below runs under 200 ms.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy(&url)
            .expect("pool");
        let dir = TempDir::new("kg-health-pool");

        let held = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(conn) = pool.try_acquire() {
                    break conn;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pool opened its one connection");
        let started = Instant::now();
        let status = ready(State(test_kernel(pool.clone(), dir.path()))).await;
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(380),
            "expected single acquire timeout (~200ms), got {elapsed:?}"
        );

        drop(held);
        pool.close().await;
    }
}
