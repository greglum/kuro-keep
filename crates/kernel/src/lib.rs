//! Shared foundation for every middleware crate: configuration, errors, request context,
//! authorization and audit. Kept small; behavior lives in the owning crates.

pub mod api_key;
pub mod audit;
pub mod authz;
pub mod config;
pub mod context;
pub mod csv;
pub mod env;
pub mod error;
pub mod extract;
pub mod id;
pub mod openapi;
pub mod operator_token;
pub mod ratelimit;
pub mod secret;
pub mod telemetry_config;
#[cfg(feature = "test-support")]
pub mod test_db;
pub mod trace_context;

use std::{future::Future, sync::Arc, time::Duration};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub use config::Config;
pub use error::{ApiError, ApiResult, Code};
pub use extract::{Body, Params, PathArgs, page_limit};

/// State shared by every handler. Crate-specific state lives in the owning crate's own type.
#[derive(Clone)]
pub struct Kernel {
    pub config: Arc<Config>,
    pub db: PgPool,
}

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Legacy and current SHA-384 checksums of `migrations/2014_guardrails.sql` across its
/// comment-only update. Both ends of the transition are pinned so any future edit to 2014 is never
/// silently accepted.
const LEGACY_2014_CHECKSUM_HEX: &str =
    "6e6849a57b0e6445225082824b6afc71fa4b53bba9a2717870e8d98da24367c205e319e5397fc648690bb7183656b48e";
const CURRENT_2014_CHECKSUM_HEX: &str =
    "19cabc969aa5cd57fe5b0e756a86db0a62710cac87aff3987cf3fda80e6d0664f7eb63718c7d586bd45a6e1e12fe5d16";

/// Reconcile the exact pinned comment-only migration 2014 checksum transition before `migrator`.
pub async fn reconcile_legacy_checksums(
    conn: &mut sqlx::PgConnection,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    let Some(current) = migrator.iter().find(|m| m.version == 2014) else {
        return Ok(());
    };
    let (Ok(old_bytes), Ok(expected_new_bytes)) = (
        hex::decode(LEGACY_2014_CHECKSUM_HEX),
        hex::decode(CURRENT_2014_CHECKSUM_HEX),
    ) else {
        return Ok(());
    };
    if current.checksum.as_ref() != expected_new_bytes.as_slice() {
        return Ok(());
    }
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = 2014 AND checksum = $2")
        .bind(expected_new_bytes.as_slice())
        .bind(old_bytes.as_slice())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The session `statement_timeout` for every control-database connection, so a stuck statement
/// cannot hold a pool connection or its locks forever. Request-path queries must finish inside
/// the 30-second default request timeout and retention prunes in small batches. Migrations set
/// their own limits on the connection they run on (`migrate` in the server binary). A
/// `SET LOCAL statement_timeout` (vector search) still overrides it per transaction.
/// The backup's snapshot transaction is idle, not one long statement, and the host's `pg_dump`
/// uses its own connection, so neither is bounded by this.
const CONTROL_STATEMENT_TIMEOUT: &str = "120s";
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY_INITIAL: Duration = Duration::from_millis(250);
const CONNECT_RETRY_MAX: Duration = Duration::from_secs(2);

fn is_permanent_sqlstate(code: Option<&str>) -> bool {
    matches!(code, Some("28000" | "28P01" | "28P02"))
}

fn is_permanent_connect_error(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Configuration(_) => true,
        sqlx::Error::Database(db_err) => is_permanent_sqlstate(db_err.code().as_deref()),
        _ => false,
    }
}

fn connect_error_summary(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(db) => match db.code() {
            Some(c) => format!("database error (SQLSTATE {c})"),
            None => "database error".into(),
        },
        sqlx::Error::Io(io) => format!("I/O error ({:?})", io.kind()),
        sqlx::Error::PoolTimedOut => "connection pool timed out".into(),
        sqlx::Error::Tls(_) => "TLS error".into(),
        sqlx::Error::Protocol(_) => "protocol error".into(),
        sqlx::Error::Configuration(_) => "invalid database configuration".into(),
        _ => "database connection error".into(),
    }
}

async fn retry_connect<T, E, Fut>(
    window: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
    cancel: impl Future<Output = ()>,
    is_permanent: impl Fn(&E) -> bool,
    describe_error: impl Fn(&E) -> String,
    mut attempt: impl FnMut(Duration) -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, E>>,
{
    let deadline = tokio::time::Instant::now() + window;
    let mut backoff = initial_backoff;
    let mut attempts: u32 = 0;
    tokio::pin!(cancel);
    loop {
        attempts = attempts.saturating_add(1);
        let now = tokio::time::Instant::now();
        let attempt_timeout = if window.is_zero() {
            CONNECT_ATTEMPT_TIMEOUT
        } else {
            let remaining = deadline.saturating_duration_since(now);
            CONNECT_ATTEMPT_TIMEOUT.min(remaining.max(Duration::from_millis(1)))
        };
        let res = tokio::select! {
            biased;
            () = &mut cancel => return Err("cancelled while connecting to the control database".into()),
            res = attempt(attempt_timeout) => res,
        };
        match res {
            Ok(val) => return Ok(val),
            Err(e) => {
                let reason = describe_error(&e);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if window.is_zero() || is_permanent(&e) || remaining <= backoff {
                    return Err(format!("cannot connect to the control database: {reason}"));
                }
                tracing::warn!(
                    attempt = attempts,
                    retry_in = ?backoff,
                    reason = %reason,
                    "control database unavailable at startup; retrying"
                );
                if !backoff.is_zero() {
                    tokio::select! {
                        biased;
                        () = &mut cancel => return Err("cancelled while connecting to the control database".into()),
                        () = tokio::time::sleep(backoff) => {}
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("cannot connect to the control database: {reason}"));
                }
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
        }
    }
}

impl Kernel {
    /// Startup errors are plain strings: printed once, then the process exits.
    pub async fn connect(config: Config) -> Result<Self, String> {
        Self::connect_with_retry(config, Duration::ZERO, std::future::pending()).await
    }

    /// Connect to the control database, retrying transient errors up to `window` unless `cancel`
    /// resolves. Missing secrets, invalid URLs, and SQL auth failures fail without retrying.
    pub async fn connect_with_retry(
        config: Config,
        window: Duration,
        cancel: impl Future<Output = ()>,
    ) -> Result<Self, String> {
        let url = config
            .database_url
            .resolve_blocking_pool()
            .await
            .map_err(|e| e.to_string())?;
        let options = url
            .expose()
            .parse::<PgConnectOptions>()
            .map_err(|_| "invalid control database URL".to_owned())?
            .options([("statement_timeout", CONTROL_STATEMENT_TIMEOUT)]);
        let db = retry_connect(
            window,
            CONNECT_RETRY_INITIAL,
            CONNECT_RETRY_MAX,
            cancel,
            is_permanent_connect_error,
            connect_error_summary,
            move |attempt_timeout| {
                let options = options.clone();
                async move {
                    let connect = PgPoolOptions::new()
                        .max_connections(16)
                        .acquire_timeout(CONNECT_ATTEMPT_TIMEOUT)
                        .connect_with(options);
                    tokio::time::timeout(attempt_timeout, connect)
                        .await
                        .unwrap_or(Err(sqlx::Error::PoolTimedOut))
                }
            },
        )
        .await?;
        Ok(Self {
            config: Arc::new(config),
            db,
        })
    }
}

/// SHA-256 hex digest helper used for tokens and keys.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data.as_ref()))
}

/// Choose between a live SQL filter clause and a typed no-op placeholder so PostgreSQL plans
/// indexed predicates instead of scanning a shared `$n IS NULL OR ...` branch.
pub fn optional_sql(sent: bool, present: &'static str, absent: &'static str) -> &'static str {
    if sent { present } else { absent }
}

/// Deserialize an optional nullable JSON field, distinguishing an omitted field (`None`),
/// an explicit `null` (`Some(None)`), and a value (`Some(Some(v))`).
pub fn nullable<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(d).map(Some)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[derive(Deserialize, PartialEq, Debug)]
    struct PatchSample {
        #[serde(default, deserialize_with = "super::nullable")]
        value: Option<Option<String>>,
    }

    #[test]
    fn nullable_distinguishes_omitted_null_and_present() {
        assert_eq!(
            serde_json::from_str::<PatchSample>("{}")
                .expect("omitted field")
                .value,
            None
        );
        assert_eq!(
            serde_json::from_str::<PatchSample>(r#"{"value":null}"#)
                .expect("explicit null")
                .value,
            Some(None)
        );
        assert_eq!(
            serde_json::from_str::<PatchSample>(r#"{"value":"m1"}"#)
                .expect("string value")
                .value,
            Some(Some("m1".into()))
        );
    }

    #[tokio::test]
    async fn retry_connect_succeeds_after_transient_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let res = super::retry_connect(
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(4),
            std::future::pending(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err("dns lookup failed")
                    } else {
                        Ok(42_u32)
                    }
                }
            },
        )
        .await;
        assert_eq!(res.expect("retries recover"), 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_connect_stops_immediately_on_permanent_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let res: Result<(), String> = super::retry_connect(
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(20),
            std::future::pending(),
            |permanent: &bool| *permanent,
            |_| "auth failed".into(),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Err(true) }
            },
        )
        .await;
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_connect_respects_deadline_and_zero_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let zero_calls = AtomicUsize::new(0);
        let zero_err: Result<(), String> = super::retry_connect(
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_millis(10),
            std::future::pending(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |timeout| {
                assert_eq!(timeout, super::CONNECT_ATTEMPT_TIMEOUT);
                zero_calls.fetch_add(1, Ordering::SeqCst);
                async move { Err("connection refused") }
            },
        )
        .await;
        assert!(
            zero_err
                .expect_err("zero window fails")
                .contains("connection refused")
        );
        assert_eq!(zero_calls.load(Ordering::SeqCst), 1);

        let window = Duration::from_millis(60);
        let deadline = tokio::time::Instant::now() + window;
        let window_calls = AtomicUsize::new(0);
        let window_err: Result<(), String> = super::retry_connect(
            window,
            Duration::from_millis(10),
            Duration::from_millis(10),
            std::future::pending(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |_| {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "attempt started at or after deadline"
                );
                window_calls.fetch_add(1, Ordering::SeqCst);
                async move { Err("still starting up") }
            },
        )
        .await;
        assert!(
            window_err
                .expect_err("window expiry fails")
                .contains("still starting up")
        );
        assert!(window_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn retry_connect_stops_promptly_when_cancelled() {
        use std::time::{Duration, Instant};
        // Cancelled during backoff sleep:
        let sleep_cancel = tokio::sync::Notify::new();
        let start = Instant::now();
        let err: Result<(), String> = super::retry_connect(
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(5),
            sleep_cancel.notified(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |_| {
                sleep_cancel.notify_one();
                async move { Err("transient failure") }
            },
        )
        .await;
        assert!(err.expect_err("cancel during backoff").contains("cancelled"));
        assert!(start.elapsed() < Duration::from_secs(1));

        // Cancelled while an attempt is in flight:
        let attempt_cancel = tokio::sync::Notify::new();
        let start = Instant::now();
        let err: Result<(), String> = super::retry_connect(
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(5),
            attempt_cancel.notified(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |_| {
                attempt_cancel.notify_one();
                std::future::pending::<Result<(), &str>>()
            },
        )
        .await;
        assert!(err.expect_err("cancel during attempt").contains("cancelled"));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn is_permanent_connect_error_classifies_auth_and_startup_codes() {
        assert!(super::is_permanent_connect_error(&sqlx::Error::Configuration(
            "bad url".into()
        )));
        assert!(!super::is_permanent_connect_error(&sqlx::Error::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused",)
        )));
        assert!(!super::is_permanent_connect_error(&sqlx::Error::PoolTimedOut));
        assert!(super::is_permanent_sqlstate(Some("28000")));
        assert!(super::is_permanent_sqlstate(Some("28P01")));
        assert!(super::is_permanent_sqlstate(Some("28P02")));
        assert!(!super::is_permanent_sqlstate(Some("57P03")));
        assert!(!super::is_permanent_sqlstate(Some("57P01")));
        assert!(!super::is_permanent_sqlstate(None));
    }

    #[test]
    fn connect_error_summary_redacts_inner_error_text() {
        let cfg = super::connect_error_summary(&sqlx::Error::Configuration(
            "postgres://user:SECRET_TOKEN_VALUE@host/db".into(),
        ));
        assert!(!cfg.contains("SECRET_TOKEN_VALUE"), "{cfg}");
        assert_eq!(cfg, "invalid database configuration");

        let io = super::connect_error_summary(&sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "secret-leak-sentinel",
        )));
        assert!(!io.contains("secret-leak-sentinel"), "{io}");
        assert!(io.contains("ConnectionRefused"), "{io}");

        assert_eq!(
            super::connect_error_summary(&sqlx::Error::PoolTimedOut),
            "connection pool timed out"
        );
    }
}
