//! Control-database connection setup, bounded startup retries, and error classification.

use std::{future::Future, sync::Arc, time::Duration};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::{Config, Kernel};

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

async fn resolve_with_deadline<T, E, Fut>(
    deadline: tokio::time::Instant,
    single_shot: bool,
    mut cancel: impl Future<Output = ()> + Unpin,
    resolve: Fut,
) -> Result<T, String>
where
    E: std::fmt::Display,
    Fut: Future<Output = Result<T, E>>,
{
    let fut = async {
        if single_shot {
            resolve.await.map_err(|e| e.to_string())
        } else {
            tokio::time::timeout_at(deadline, resolve)
                .await
                .map_err(|_| "timed out reading control database secret".to_owned())?
                .map_err(|e| e.to_string())
        }
    };
    tokio::select! {
        biased;
        () = &mut cancel => Err("cancelled while connecting to the control database".into()),
        res = fut => res,
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn retry_connect<T, E, Fut>(
    window: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
    cancel: impl Future<Output = ()>,
    is_permanent: impl Fn(&E) -> bool,
    describe_error: impl Fn(&E) -> String,
    attempt: impl FnMut(Duration) -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, E>>,
{
    tokio::pin!(cancel);
    retry_connect_until(
        tokio::time::Instant::now() + window,
        window.is_zero(),
        initial_backoff,
        max_backoff,
        cancel,
        is_permanent,
        describe_error,
        attempt,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn retry_connect_until<T, E, Fut>(
    deadline: tokio::time::Instant,
    single_shot: bool,
    initial_backoff: Duration,
    max_backoff: Duration,
    cancel: impl Future<Output = ()> + Unpin,
    is_permanent: impl Fn(&E) -> bool,
    describe_error: impl Fn(&E) -> String,
    attempt: impl FnMut(Duration) -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, E>>,
{
    retry_connect_with_clock(
        deadline,
        single_shot,
        initial_backoff,
        max_backoff,
        tokio::time::Instant::now,
        tokio::time::sleep,
        cancel,
        is_permanent,
        describe_error,
        attempt,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn retry_connect_with_clock<T, E, Fut, SleepFut>(
    deadline: tokio::time::Instant,
    single_shot: bool,
    initial_backoff: Duration,
    max_backoff: Duration,
    now: impl Fn() -> tokio::time::Instant,
    mut sleep: impl FnMut(Duration) -> SleepFut,
    mut cancel: impl Future<Output = ()> + Unpin,
    is_permanent: impl Fn(&E) -> bool,
    describe_error: impl Fn(&E) -> String,
    mut attempt: impl FnMut(Duration) -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, E>>,
    SleepFut: Future<Output = ()>,
{
    let mut backoff = initial_backoff;
    let mut attempts: u32 = 0;
    let mut last_reason: Option<String> = None;
    loop {
        let attempt_timeout = if single_shot {
            CONNECT_ATTEMPT_TIMEOUT
        } else {
            let remaining = deadline.saturating_duration_since(now());
            if remaining.is_zero() {
                let reason = last_reason
                    .as_deref()
                    .unwrap_or("startup connect deadline elapsed");
                return Err(format!("cannot connect to the control database: {reason}"));
            }
            CONNECT_ATTEMPT_TIMEOUT.min(remaining)
        };
        attempts = attempts.saturating_add(1);
        let res = tokio::select! {
            biased;
            () = &mut cancel => return Err("cancelled while connecting to the control database".into()),
            res = attempt(attempt_timeout) => res,
        };
        match res {
            Ok(val) => return Ok(val),
            Err(e) => {
                let reason = describe_error(&e);
                last_reason = Some(reason.clone());
                let remaining = deadline.saturating_duration_since(now());
                if single_shot || is_permanent(&e) || remaining <= backoff {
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
                        () = sleep(backoff) => {}
                    }
                }
                if now() >= deadline {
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
        let deadline = tokio::time::Instant::now() + window;
        let single_shot = window.is_zero();
        tokio::pin!(cancel);
        let url = resolve_with_deadline(
            deadline,
            single_shot,
            cancel.as_mut(),
            config.database_url.resolve_blocking_pool(),
        )
        .await?;
        let options = url
            .expose()
            .parse::<PgConnectOptions>()
            .map_err(|_| "invalid control database URL".to_owned())?
            .options([("statement_timeout", CONTROL_STATEMENT_TIMEOUT)]);
        if !single_shot && tokio::time::Instant::now() >= deadline {
            return Err("cannot connect to the control database: startup connect deadline elapsed".into());
        }
        let db = retry_connect_until(
            deadline,
            single_shot,
            CONNECT_RETRY_INITIAL,
            CONNECT_RETRY_MAX,
            cancel.as_mut(),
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

#[cfg(test)]
mod tests {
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
        use std::sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        };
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

        let base = tokio::time::Instant::now();
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let now_elapsed = Arc::clone(&elapsed_ms);
        let now = move || base + Duration::from_millis(now_elapsed.load(Ordering::SeqCst));
        let sleep_elapsed = Arc::clone(&elapsed_ms);
        let sleep = move |d: Duration| {
            sleep_elapsed.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
            std::future::ready(())
        };
        let deadline = base + Duration::from_millis(60);
        let window_calls = AtomicUsize::new(0);
        let window_err: Result<(), String> = super::retry_connect_with_clock(
            deadline,
            false,
            Duration::from_millis(10),
            Duration::from_millis(10),
            now.clone(),
            sleep,
            std::future::pending(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |timeout| {
                let current = now();
                assert!(current < deadline, "attempt started at or after deadline");
                assert!(timeout <= deadline.saturating_duration_since(current));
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
        assert_eq!(window_calls.load(Ordering::SeqCst), 6);

        let expired_calls = AtomicUsize::new(0);
        let expired_err: Result<(), String> = super::retry_connect_until(
            base,
            false,
            Duration::from_millis(10),
            Duration::from_millis(10),
            std::future::pending(),
            |_: &&str| false,
            |e| (*e).to_owned(),
            |_| {
                expired_calls.fetch_add(1, Ordering::SeqCst);
                async move { Err("should not run") }
            },
        )
        .await;
        assert!(
            expired_err
                .expect_err("expired deadline fails")
                .contains("startup connect deadline elapsed")
        );
        assert_eq!(expired_calls.load(Ordering::SeqCst), 0);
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
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused")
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

    #[tokio::test]
    async fn resolve_with_deadline_cancels_and_times_out() {
        use std::time::{Duration, Instant};
        let cancel = tokio::sync::Notify::new();
        let started = Instant::now();
        let waiter = cancel.notified();
        tokio::pin!(waiter);
        cancel.notify_one();
        let err = super::resolve_with_deadline(
            tokio::time::Instant::now() + Duration::from_secs(10),
            false,
            waiter,
            std::future::pending::<Result<String, &str>>(),
        )
        .await
        .expect_err("cancel aborts stalled secret read");
        assert!(err.contains("cancelled"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));

        let err = super::resolve_with_deadline(
            tokio::time::Instant::now() + Duration::from_millis(20),
            false,
            std::future::pending(),
            std::future::pending::<Result<String, &str>>(),
        )
        .await
        .expect_err("deadline aborts stalled secret read");
        assert!(err.contains("timed out reading"), "{err}");
    }
}
