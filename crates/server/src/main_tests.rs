#![allow(clippy::unwrap_used)]

use std::{borrow::Cow, sync::Arc, time::Duration};

use sqlx::{
    Connection, PgConnection, PgPool, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
};

use super::{
    cli, migrate, migration_bound, migration_limits, remaining_startup_budget, run, run_with_options,
    shutdown,
};

/// A migrator of one migration per statement, recorded in its own table so the real
/// migrations' history is untouched. Locking is off: a wait on the shared advisory lock would
/// also end a bounded run and hide whether the bound did.
fn migrator(table: &'static str, statements: &[&'static str]) -> Migrator {
    let migrations = statements.iter().zip(1..).map(|(sql, version)| {
        Migration::new(
            version,
            Cow::Borrowed("test"),
            MigrationType::Simple,
            sql.into_sql_str(),
            false,
        )
    });
    let mut migrator = Migrator::with_migrations(migrations.collect());
    migrator.set_locking(false);
    migrator.dangerous_set_table_name(table);
    migrator
}

async fn drop_tables(url: &str) {
    let mut conn = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql("DROP TABLE IF EXISTS _mw_test_bound_slow, _mw_test_bound_serve, _mw_test_bound_migrate")
        .execute(&mut conn)
        .await
        .unwrap();
}

/// A kernel on `db` for `run`; the config is never read before the migrations end. Each call
/// writes its own directory, so test runs from other worktrees cannot rewrite the file
/// while this one loads it.
fn kernel_on(db: &PgPool) -> kernel::Kernel {
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mw-server-migration-bound-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml = format!(
        r#"
        listen = "127.0.0.1:0"
        database_url = "env:MW_TEST_UNUSED"
        artifacts_dir = "{dir}/artifacts"
        staging_dir = "{dir}/staging"
        console_dir = "{dir}"
        connection_secrets_dir = "{dir}"
        dev_insecure_cookies = true
        [oidc]
        issuer = "http://127.0.0.1:9"
        client_id = "middleware-test"
        [[origins]]
        host = "console.localhost"
        kind = "management"
        public_url = "http://console.localhost"
        "#,
        dir = dir.display(),
    );
    let path = dir.join("middleware.toml");
    std::fs::write(&path, toml).unwrap();
    kernel::Kernel {
        config: Arc::new(kernel::Config::load(&path).unwrap()),
        db: db.clone(),
    }
}

/// The bound ends a run that outlasts it, though each statement stays inside the statement
/// timeout; `serve` runs its migrations under the 75 s bound (its check fails the run, so
/// it never starts serving) and `migrate` under none.
#[tokio::test]
async fn a_bounded_migration_run_stops_at_its_bound() {
    let url = kernel::test_db::test_database_url("postgres://postgres:dev@127.0.0.1:55432/mw_server");
    kernel::test_db::create_database(&url, false).await;
    drop_tables(&url).await;
    let db = PgPool::connect(&url).await.unwrap();

    let slow = migrator("_mw_test_bound_slow", &["SELECT pg_sleep(0.1)"; 4]);
    let started = std::time::Instant::now();
    let result = migrate(&db, &slow, Some(Duration::from_millis(200))).await;
    assert_eq!(result, Err("migrations did not finish within 200ms".into()));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    let serve = migrator(
        "_mw_test_bound_serve",
        &[
            "DO $$ BEGIN IF current_setting('statement_timeout')::interval > interval '0 seconds' \
             AND current_setting('statement_timeout')::interval <= interval '75 seconds' \
           THEN RAISE EXCEPTION 'bounded as serve'; END IF; END $$",
        ],
    );
    // Unbounded, the check passes and `serve` starts: the timeout then fails the test.
    let served = tokio::time::timeout(
        Duration::from_secs(10),
        run(kernel_on(&db), &serve, cli::DbCommand::Serve),
    )
    .await
    .expect("serve ran its migrations unbounded");
    assert!(
        served.as_ref().is_err_and(|e| e.contains("bounded as serve")),
        "{served:?}"
    );
    let unbounded = migrator(
        "_mw_test_bound_migrate",
        &[
            "DO $$ BEGIN IF current_setting('statement_timeout')::interval <> interval '0' \
           THEN RAISE EXCEPTION 'migrate ran its migrations bounded'; END IF; END $$",
        ],
    );
    assert_eq!(
        run(kernel_on(&db), &unbounded, cli::DbCommand::Migrate).await,
        Ok(())
    );
    // The timed-out connection may still be in the pool mid-statement.
    db.close().await;
    drop_tables(&url).await;
}

/// `serve` runs migrations inside the deploy health window, so only it is bounded; the
/// operator's `migrate` and the other commands must not be cut at 75 s.
#[test]
fn only_serve_bounds_its_migrations() {
    assert_eq!(
        migration_bound(&cli::DbCommand::Serve),
        Some(Duration::from_secs(75))
    );
    for command in [
        cli::DbCommand::Migrate,
        cli::DbCommand::Operator(cli::OperatorCommand::BootstrapOperator {
            issuer: "i".into(),
            subject: "s".into(),
        }),
        cli::DbCommand::Operator(cli::OperatorCommand::Backup { out: "out".into() }),
        cli::DbCommand::Operator(cli::OperatorCommand::ReleaseStage {
            app: "app".into(),
            archive: "archive.tar.gz".into(),
        }),
        cli::DbCommand::Operator(cli::OperatorCommand::ReleaseStatus { app: "app".into() }),
    ] {
        assert_eq!(migration_bound(&command), None, "{command:?}");
    }
    let bounded = migration_limits(migration_bound(&cli::DbCommand::Serve));
    assert!(bounded.contains("statement_timeout = 75000;"), "{bounded}");
    let unbounded = migration_limits(None);
    assert!(unbounded.contains("statement_timeout = 0;"), "{unbounded}");
    for limits in [bounded, unbounded] {
        assert!(limits.contains("lock_timeout = '30s'"), "{limits}");
        assert!(
            limits.contains("client_connection_check_interval = '1s'"),
            "{limits}"
        );
    }
    let now = tokio::time::Instant::now();
    assert_eq!(
        remaining_startup_budget(now + Duration::from_secs(30), now),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        remaining_startup_budget(now.checked_sub(Duration::from_secs(1)).unwrap(), now),
        None
    );
}

#[tokio::test]
async fn run_with_options_stops_on_expired_deadline_or_triggered_shutdown() {
    let url = kernel::test_db::test_database_url("postgres://postgres:dev@127.0.0.1:55432/mw_server");
    kernel::test_db::create_database(&url, false).await;
    let db = PgPool::connect(&url).await.unwrap();
    let probe = migrator(
        "_mw_test_bound_skip",
        &["DO $$ BEGIN RAISE EXCEPTION 'migration ran unexpectedly'; END $$"],
    );

    let expired = tokio::time::Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap();
    let expired_err = run_with_options(
        kernel_on(&db),
        &probe,
        cli::DbCommand::Migrate,
        Some(expired),
        shutdown::Shutdown::never(),
    )
    .await
    .unwrap_err();
    assert!(expired_err.contains("startup budget elapsed"), "{expired_err}");

    let (tx, rx) = tokio::sync::watch::channel(false);
    tx.send(true).unwrap();
    let cancelled_res = run_with_options(
        kernel_on(&db),
        &probe,
        cli::DbCommand::Migrate,
        Some(tokio::time::Instant::now() + Duration::from_secs(60)),
        shutdown::Shutdown::from_receiver(rx),
    )
    .await;
    assert_eq!(cancelled_res, Ok(()));
    db.close().await;
}

#[test]
fn bounded_runtime_shutdown_returns_despite_stalled_blocking_task() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let started = std::time::Instant::now();
    super::run_on_bounded_runtime(
        async move {
            drop(tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }));
            let _ = started_rx.await;
        },
        Duration::from_millis(50),
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let _ = release_tx.send(());
}
