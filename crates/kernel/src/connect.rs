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
        let deadline = tokio::time::Instant::now().checked_add(window).ok_or_else(|| {
            "control database connect retry window exceeds supported deadline range".to_owned()
        })?;
        Self::connect_inner(config, deadline, window.is_zero(), cancel).await
    }

    /// Connect to the control database until `deadline` unless `cancel` resolves.
    pub async fn connect_until(
        config: Config,
        deadline: tokio::time::Instant,
        cancel: impl Future<Output = ()>,
    ) -> Result<Self, String> {
        Self::connect_inner(config, deadline, false, cancel).await
    }

    async fn connect_inner(
        config: Config,
        deadline: tokio::time::Instant,
        single_shot: bool,
        cancel: impl Future<Output = ()>,
    ) -> Result<Self, String> {
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            () = cancel.as_mut() => {
                return Err("cancelled while connecting to the control database".into());
            }
            () = std::future::ready(()) => {}
        }
        if !single_shot && tokio::time::Instant::now() >= deadline {
            return Err("cannot connect to the control database: startup connect deadline elapsed".into());
        }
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
#[path = "connect_tests.rs"]
mod tests;
