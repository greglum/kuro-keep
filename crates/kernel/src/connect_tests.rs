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

#[tokio::test]
async fn connect_rejects_overflow_window_and_expired_deadline_without_reading_secret() {
    let cfg: crate::Config = toml::from_str(
        r#"
        listen = "127.0.0.1:8080"
        database_url = "file:/nonexistent/kurokeep-connect-deadline-test"
        artifacts_dir = "/tmp/artifacts"
        staging_dir = "/tmp/staging"
        console_dir = "/tmp/console"
        [oidc]
        issuer = "https://issuer.example.test"
        client_id = "kurokeep"
        [[origins]]
        host = "console.localhost"
        kind = "management"
        public_url = "https://console.localhost"
        "#,
    )
    .expect("sample config");

    let overflow =
        crate::Kernel::connect_with_retry(cfg.clone(), std::time::Duration::MAX, std::future::ready(()))
            .await
            .err()
            .expect("overflow window must fail without panicking");
    assert!(overflow.contains("supported deadline range"), "{overflow}");

    let expired_deadline = tokio::time::Instant::now();
    let expired = crate::Kernel::connect_until(cfg, expired_deadline, std::future::pending())
        .await
        .err()
        .expect("expired deadline must fail without reading database secret");
    assert!(expired.contains("startup connect deadline elapsed"), "{expired}");
}
