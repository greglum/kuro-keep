//! `kurokeep` binary: `serve`, `migrate`, and operator commands.

mod admission;
mod cli;
mod health;
mod instance_lock;
mod management_headers;
mod openapi;
mod origin_paths;
mod telemetry;
mod write_stall;

use std::{net::SocketAddr, time::Duration};

use axum::{Router, middleware, serve::ListenerExt};
use kernel::{Config, Kernel, context::resolve_origin};
use sqlx::{PgPool, migrate::Migrator};
use tower_http::{limit::RequestBodyLimitLayer, timeout::TimeoutLayer};

const USAGE: &str = "usage: kurokeep <command> --config <path> [args]
commands:
  serve | migrate | check-config
  bootstrap-operator <issuer> <subject>
  mint-operator-token <issuer> <subject> <name> [--scopes csv] [--ttl-hours N]
  backup <out-dir> | verify-backup <dir>
  pack <dist-dir> <app> <release> <spec.json> <out.tar.gz>     (no config needed)
  load-corpus <resource> <corpus.json> <writer-secret-ref>
  app-ensure <app> <display_name> <public|protected> [--header-policy file.json]
  release-stage <app> <archive.tar.gz> | release-status <app>
  release-activate <app> <release> --expected-version N";

const SERVE_CONNECT_WINDOW: Duration = Duration::from_secs(60);

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    telemetry::init_tracing();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(invocation) = cli::parse_invocation(&args).unwrap_or_else(|e| fail(e)) else {
        usage()
    };
    let (config_flag, parsed) = match invocation {
        cli::Command::Pack(rest) => return cli::pack(&rest).unwrap_or_else(|e| fail(e)),
        cli::Command::VerifyBackup(rest) => return cli::verify_backup(&rest).unwrap_or_else(|e| fail(e)),
        cli::Command::WithConfig { config_flag, command } => (config_flag, command),
    };
    if std::env::var_os("KUROGATE_ENV").is_some() {
        fail("KUROGATE_ENV has been removed; use KUROKEEP_ENV.")
    }
    let config_path = config_flag
        .or_else(|| kernel::env::env_path_chain(&["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"]));
    let config = Config::load(&config_path.unwrap_or_else(|| usage())).unwrap_or_else(|e| fail(e));
    telemetry::validate_runtime_env(&config).unwrap_or_else(|e| fail(e));
    match parsed {
        cli::ConfigCommand::CheckConfig => println!("config ok"),
        cli::ConfigCommand::Db(db_cmd) => {
            let kernel = match db_cmd {
                cli::DbCommand::Serve => {
                    Kernel::connect_with_retry(config, SERVE_CONNECT_WINDOW, shutdown_signal()).await
                }
                _ => Kernel::connect(config).await,
            }
            .unwrap_or_else(|e| fail(e));
            run(kernel, &kernel::MIGRATOR, db_cmd)
                .await
                .unwrap_or_else(|e| fail(e));
        }
    }
}

/// Run `migrator` under `command`'s bound, then `command`, so the bound and the command come
/// from the same parsed command value.
async fn run(kernel: Kernel, migrator: &Migrator, command: cli::DbCommand) -> Result<(), String> {
    let serve_db = matches!(command, cli::DbCommand::Serve).then(|| kernel.db.clone());
    let execute = async {
        migrate(&kernel.db, migrator, migration_bound(&command))
            .await
            .map_err(|e| format!("migration failed: {e}"))?;
        match command {
            cli::DbCommand::Migrate => {
                println!("migrations applied");
                Ok(())
            }
            cli::DbCommand::Serve => serve(kernel).await,
            cli::DbCommand::Operator(op) => cli::run(&kernel, op).await,
        }
    };
    match serve_db {
        Some(db) => instance_lock::run(&db, execute).await,
        None => execute.await,
    }
}

fn fail(e: impl std::fmt::Display) -> ! {
    tracing::error!(error = %e, "command failed");
    eprintln!("error: {e}");
    std::process::exit(1)
}

/// Body and time limits apply to every route, the release fallback included, except release
/// upload, which streams and enforces its own size limit and read deadline. Origin layers wrap
/// everything.
pub async fn app(kernel: Kernel) -> Result<(Router, releases::Handle, resources::Handle), String> {
    let limits = &kernel.config.limits;
    let access_routes = access::init(kernel.clone()).await?;
    let (resource_routes, resources_handle) = resources::init(kernel.clone()).await?;
    let (releases, handle) = releases::init(kernel.clone()).await?;
    let bounded = Router::new()
        .merge(health::router())
        .merge(openapi::router())
        .merge(access_routes)
        .merge(resource_routes)
        .merge(releases.bounded)
        .layer(RequestBodyLimitLayer::new(limits.request_body_bytes as usize))
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(limits.request_timeout_secs),
        ));
    // Outermost first: origin resolution (cheap, no I/O), then the origin header sets, so every
    // management-origin and app-origin response carries them, including admission 503s and
    // session or CSRF refusals, then admission, then sessions.
    let router = wrap_origin_layers(
        bounded.merge(releases.upload),
        kernel,
        admission::Slots::new(kernel::config::MAX_CONCURRENT_REQUESTS),
    )?;
    Ok((router, handle, resources_handle))
}

pub(crate) fn wrap_origin_layers(
    routes: Router<Kernel>,
    kernel: Kernel,
    slots: admission::Slots,
) -> Result<Router, String> {
    Ok(routes
        .layer(middleware::from_fn_with_state(
            access::ApiKeyAuthState::new(kernel.clone()),
            access::api_key_layer,
        ))
        .layer(middleware::from_fn(origin_paths::guard))
        .layer(middleware::from_fn_with_state(
            access::SessionState::new(kernel.clone()),
            access::session_layer,
        ))
        .layer(middleware::from_fn_with_state(slots, admission::limit))
        .layer(middleware::from_fn_with_state(
            management_headers::policy(&kernel.config)?,
            management_headers::apply,
        ))
        .layer(middleware::from_fn(telemetry::access_log))
        .layer(middleware::from_fn_with_state(kernel.clone(), resolve_origin))
        .with_state(kernel))
}

async fn serve(kernel: Kernel) -> Result<(), String> {
    let addr = kernel.config.listen;
    let grace = Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let (router, releases, resources) = app(kernel.clone()).await?;
    tokio::spawn(retention(kernel.clone()));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    // `tap_io` only supplies the `SocketAddr` connect info, which axum implements for
    // `TcpListener` and `TapIo` listeners.
    let listener = write_stall::StallListener::new(listener, CLIENT_WRITE_STALL).tap_io(|_| {});
    tracing::info!(%addr, "listening");
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());
    // After the signal, in-flight requests get `grace`; then the egress counters flush (also
    // within `grace`, so a slow control database cannot hold shutdown), then paid owners drain
    // and open operations are marked unresolved, never silently released.
    tokio::select! {
        result = server => result.map_err(|e| e.to_string())?,
        _ = async { shutdown_signal().await; tokio::time::sleep(grace).await } => {
            tracing::warn!("shutdown grace elapsed with requests still open");
        }
    }
    if tokio::time::timeout(grace, releases.flush()).await.is_err() {
        tracing::warn!(
            "egress flush did not finish within the shutdown grace; counts since the last flush are lost"
        );
    }
    resources.shutdown(grace).await;
    Ok(())
}

/// Hourly bounded retention across the owning crates.
async fn retention(kernel: Kernel) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tick.tick().await;
        access::prune(&kernel).await;
        releases::prune(&kernel).await;
        resources::prune(&kernel).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

/// Longest the migrations `serve` runs at startup may take, as a whole and per statement. The
/// port opens only after them, and `deploy/compose.yaml`'s healthcheck (start_period 30 s, then
/// 5 failed probes 15 s apart) marks the container unhealthy at about 105 s, before
/// `deploy/host/apply-release.sh`'s 180-second `--wait-timeout`; Kubernetes' startup probe allows
/// 120 s. 75 s leaves room for the rest of startup inside the shorter window, so a stuck
/// migration fails the deploy, whose rollback then runs, instead of running on in a container
/// migration that needs longer runs unbounded with `kurokeep migrate` in a maintenance window,
/// with the old image stopped (see `docs/OPERATIONS.md`).
const SERVE_MIGRATION_TIMEOUT: Duration = Duration::from_secs(75);

/// Only `serve` bounds its migrations: it runs inside a deploy's health window. `migrate`, the
/// operator's path for a long backfill, and the other commands run them unbounded.
fn migration_bound(command: &cli::DbCommand) -> Option<Duration> {
    matches!(command, cli::DbCommand::Serve).then_some(SERVE_MIGRATION_TIMEOUT)
}

/// The session limits `migrate` sets: `bound` per statement (0 turns the statement timeout
/// off), 30 s for lock waits, and a 1 s check for a client that went away, so a statement still
/// running when a timed-out `serve` exits is cancelled by the server within a second instead of
/// running on with the migration lock (PostgreSQL 14 or later).
fn migration_limits(bound: Option<Duration>) -> String {
    let statement = bound.map_or(0, |b| b.as_millis());
    format!(
        "SET statement_timeout = {statement}; SET lock_timeout = '30s'; \
         SET client_connection_check_interval = '1s'"
    )
}

/// How long a response write may make no progress before the connection is closed
/// (`write_stall`). The clock runs only while the socket is full; a client reading below roughly
/// 30 KB/s behind Caddy can still be cut. The value matches nginx's default `send_timeout`.
const CLIENT_WRITE_STALL: Duration = Duration::from_secs(60);

/// Run migrations on one control connection in place of the pool's request `statement_timeout`
/// (see kernel): bounded by `bound` (the whole run and each statement) when given, else
/// unbounded. Lock waits stop after 30 s either way: the migration advisory lock another
/// instance holds, or a table lock a long query holds, fails the run instead of queueing every
/// request behind it. RESET returns the connection to the pool's defaults; after a timeout the
/// connection is mid-statement, so it is not reused: the error ends the process.
async fn migrate(db: &PgPool, migrator: &Migrator, bound: Option<Duration>) -> Result<(), String> {
    let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(migration_limits(bound)))
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    let run = async {
        kernel::reconcile_legacy_checksums(&mut conn, migrator)
            .await
            .map_err(|e| e.to_string())?;
        migrator.run(&mut *conn).await.map_err(|e| e.to_string())
    };
    let result = match bound {
        None => run.await,
        Some(bound) => tokio::time::timeout(bound, run)
            .await
            .map_err(|_| format!("migrations did not finish within {bound:?}"))?,
    };
    sqlx::raw_sql("RESET statement_timeout; RESET lock_timeout; RESET client_connection_check_interval")
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    result
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::{borrow::Cow, sync::Arc, time::Duration};

    use sqlx::{
        Connection, PgConnection, PgPool, SqlSafeStr,
        migrate::{Migration, MigrationType, Migrator},
    };

    use super::{cli, migrate, migration_bound, migration_limits, run};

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
        sqlx::raw_sql(
            "DROP TABLE IF EXISTS _mw_test_bound_slow, _mw_test_bound_serve, _mw_test_bound_migrate",
        )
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
                "DO $$ BEGIN IF current_setting('statement_timeout')::interval = interval '75 seconds' \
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
    }
}
