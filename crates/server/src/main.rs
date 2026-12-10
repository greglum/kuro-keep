//! `kurokeep` binary: `serve`, `migrate`, and operator commands.

mod admission;
mod cli;
mod health;
mod instance_lock;
mod management_headers;
mod openapi;
mod origin_paths;
mod shutdown;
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
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

fn run_on_bounded_runtime<F: std::future::Future<Output = ()>>(future: F, shutdown_timeout: Duration) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fail(format!("cannot start async runtime: {e}")));
    runtime.block_on(future);
    runtime.shutdown_timeout(shutdown_timeout);
}

fn main() {
    run_on_bounded_runtime(async_main(), RUNTIME_SHUTDOWN_TIMEOUT);
}

async fn async_main() {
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
            if matches!(db_cmd, cli::DbCommand::Serve) {
                let shutdown = shutdown::Shutdown::install();
                let startup_deadline = tokio::time::Instant::now() + SERVE_MIGRATION_TIMEOUT;
                let connect_deadline = tokio::time::Instant::now()
                    .checked_add(SERVE_CONNECT_WINDOW)
                    .map_or(startup_deadline, |d| startup_deadline.min(d));
                let kernel = match Kernel::connect_until(config, connect_deadline, shutdown.wait()).await {
                    Ok(kernel) => kernel,
                    Err(_) if shutdown.is_triggered() => {
                        tracing::info!("shutdown signal received before control database connected");
                        return;
                    }
                    Err(e) => fail(e),
                };
                run_with_options(
                    kernel,
                    &kernel::MIGRATOR,
                    db_cmd,
                    Some(startup_deadline),
                    shutdown,
                )
                .await
                .unwrap_or_else(|e| fail(e));
            } else {
                let kernel = Kernel::connect(config).await.unwrap_or_else(|e| fail(e));
                run(kernel, &kernel::MIGRATOR, db_cmd)
                    .await
                    .unwrap_or_else(|e| fail(e));
            }
        }
    }
}

/// Run `migrator` under `command`'s bound, then `command`, so the bound and the command come
/// from the same parsed command value.
async fn run(kernel: Kernel, migrator: &Migrator, command: cli::DbCommand) -> Result<(), String> {
    let deadline = migration_bound(&command).map(|d| tokio::time::Instant::now() + d);
    run_with_options(kernel, migrator, command, deadline, shutdown::Shutdown::never()).await
}

async fn run_with_options(
    kernel: Kernel,
    migrator: &Migrator,
    command: cli::DbCommand,
    startup_deadline: Option<tokio::time::Instant>,
    shutdown: shutdown::Shutdown,
) -> Result<(), String> {
    let serve_db = matches!(command, cli::DbCommand::Serve).then(|| kernel.db.clone());
    let lock_cancel = shutdown.clone();
    let execute = async {
        if shutdown.is_triggered() {
            return Ok(());
        }
        let migration_limit = match startup_deadline {
            None => None,
            Some(deadline) => match remaining_startup_budget(deadline, tokio::time::Instant::now()) {
                Some(left) => Some(left),
                None => {
                    return Err("migration failed: startup budget elapsed before migrations".into());
                }
            },
        };
        let migrate_res = tokio::select! {
            biased;
            () = shutdown.wait() => return Ok(()),
            res = migrate(&kernel.db, migrator, migration_limit) => res,
        };
        migrate_res.map_err(|e| format!("migration failed: {e}"))?;
        if shutdown.is_triggered() {
            return Ok(());
        }
        match command {
            cli::DbCommand::Migrate => {
                println!("migrations applied");
                Ok(())
            }
            cli::DbCommand::Serve => serve(kernel, shutdown, startup_deadline).await,
            cli::DbCommand::Operator(op) => cli::run(&kernel, op).await,
        }
    };
    match serve_db {
        Some(db) => instance_lock::run_with_startup(&db, startup_deadline, Some(&lock_cancel), execute).await,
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
    let shutdown = shutdown::Shutdown::never();
    match build_app(kernel, &shutdown, None).await? {
        Some(parts) => Ok(parts),
        None => Err("app initialization cancelled".into()),
    }
}

async fn build_app(
    kernel: Kernel,
    shutdown: &shutdown::Shutdown,
    startup_deadline: Option<tokio::time::Instant>,
) -> Result<Option<(Router, releases::Handle, resources::Handle)>, String> {
    if shutdown.is_triggered() {
        return Ok(None);
    }
    let limits = &kernel.config.limits;
    let grace = Duration::from_secs(limits.shutdown_grace_secs);
    let serve_fence = shutdown.serve_fence();
    let access_fut = async {
        match startup_deadline {
            Some(d) => {
                if tokio::time::Instant::now() >= d {
                    return Err("startup budget elapsed during access initialization".into());
                }
                match tokio::time::timeout_at(d, access::init(kernel.clone())).await {
                    Ok(res) => res,
                    Err(_) => Err("startup budget elapsed during access initialization".into()),
                }
            }
            None => access::init(kernel.clone()).await,
        }
    };
    let access_routes = tokio::select! {
        biased;
        () = shutdown.wait() => return Ok(None),
        res = access_fut => res?,
    };
    if shutdown.is_triggered() {
        return Ok(None);
    }
    let (resource_routes, resources_handle) =
        match resources::init_with_cancel(kernel.clone(), shutdown.wait(), serve_fence, startup_deadline)
            .await
        {
            Ok(pair) => pair,
            Err(_) if shutdown.is_triggered() => return Ok(None),
            Err(e) => return Err(e),
        };
    if shutdown.is_triggered() {
        resources_handle.abort_startup(grace).await;
        return Ok(None);
    }
    let (releases, handle) = match releases::init_with_cancel(
        kernel.clone(),
        shutdown.wait(),
        shutdown.triggered_flag(),
        serve_fence,
        startup_deadline,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            resources_handle.abort_startup(grace).await;
            if shutdown.is_triggered() {
                return Ok(None);
            }
            return Err(e);
        }
    };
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
    Ok(Some((router, handle, resources_handle)))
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

async fn serve(
    kernel: Kernel,
    shutdown: shutdown::Shutdown,
    startup_deadline: Option<tokio::time::Instant>,
) -> Result<(), String> {
    let addr = kernel.config.listen;
    let grace = Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let serve_fence = shutdown.serve_fence();
    let Some((router, releases, resources)) = build_app(kernel.clone(), &shutdown, startup_deadline).await?
    else {
        return Ok(());
    };
    if shutdown.is_triggered() {
        resources.abort_startup(grace).await;
        return Ok(());
    }
    let bind_res = match startup_deadline {
        Some(d) => {
            if tokio::time::Instant::now() >= d {
                Err("startup budget elapsed before binding listen socket".into())
            } else {
                match tokio::time::timeout_at(d, tokio::net::TcpListener::bind(addr)).await {
                    Ok(res) => res.map_err(|e| e.to_string()),
                    Err(_) => Err("startup budget elapsed before binding listen socket".into()),
                }
            }
        }
        None => tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| e.to_string()),
    };
    let listener = match bind_res {
        Ok(listener) => listener,
        Err(e) => {
            resources.abort_startup(grace).await;
            return Err(e);
        }
    };
    if let Some(d) = startup_deadline
        && tokio::time::Instant::now() >= d
    {
        drop(listener);
        resources.abort_startup(grace).await;
        return Err("startup budget elapsed before serving traffic".into());
    }
    shutdown.mark_serving();
    tokio::spawn(retention(kernel.clone()));
    // `tap_io` only supplies the `SocketAddr` connect info, which axum implements for
    // `TcpListener` and `TapIo` listeners.
    let listener = write_stall::StallListener::new(listener, CLIENT_WRITE_STALL).tap_io(|_| {});
    tracing::info!(%addr, "listening");
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.wait_owned());
    // After the signal, in-flight requests get `grace`; then the egress counters flush (also
    // within `grace`, so a slow control database cannot hold shutdown), then paid owners drain
    // and open operations are marked unresolved, never silently released.
    tokio::select! {
        biased;
        () = shutdown.wait_lock_loss() => {
            resources.abort_startup(grace).await;
            return Ok(());
        }
        result = server => result.map_err(|e| e.to_string())?,
        _ = async {
            shutdown.wait().await;
            tokio::time::sleep(grace).await;
        } => {
            tracing::warn!("shutdown grace elapsed with requests still open");
        }
    }
    if shutdown.is_lock_lost() {
        // Another server may already own the control database; stop local resources without
        // flushing egress counters or marking open paid operations unresolved.
        resources.abort_startup(grace).await;
        return Ok(());
    }
    tokio::select! {
        biased;
        () = shutdown.wait_lock_loss() => {
            resources.abort_startup(grace).await;
            return Ok(());
        }
        res = tokio::time::timeout(grace, releases.flush_fenced_within(serve_fence, grace)) => {
            if res.is_err() {
                tracing::warn!(
                    "egress flush did not finish within the shutdown grace; counts since the last flush are lost"
                );
            }
        }
    }
    if shutdown.is_lock_lost() {
        resources.abort_startup(grace).await;
        return Ok(());
    }
    tokio::select! {
        biased;
        () = shutdown.wait_lock_loss() => {
            resources.abort_startup(grace).await;
            return Ok(());
        }
        () = resources.shutdown_fenced(grace, serve_fence) => {}
    }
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

fn remaining_startup_budget(deadline: tokio::time::Instant, now: tokio::time::Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(now);
    (!left.is_zero()).then_some(left)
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
    let run = async {
        let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(migration_limits(bound)))
            .execute(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
        let inner = async {
            kernel::reconcile_legacy_checksums(&mut conn, migrator)
                .await
                .map_err(|e| e.to_string())?;
            migrator.run(&mut *conn).await.map_err(|e| e.to_string())
        }
        .await;
        let reset = sqlx::raw_sql(
            "RESET statement_timeout; RESET lock_timeout; RESET client_connection_check_interval",
        )
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string());
        match (inner, reset) {
            (Err(e), _) => Err(e),
            (Ok(()), Err(e)) => Err(e),
            (Ok(()), Ok(_)) => Ok(()),
        }
    };
    match bound {
        None => run.await,
        Some(bound) => tokio::time::timeout(bound, run)
            .await
            .map_err(|_| format!("migrations did not finish within {bound:?}"))?,
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
