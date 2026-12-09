//! Releases: artifact staging and validation, activation and rollback, release-pinned serving,
//! the public egress guard, operator previews, console static files, backup and the packer.
//! Release archive upload, validation, CAS activation, static serving, and egress quotas.

mod admin;
mod app_origin;
mod archive;
pub mod backup;
mod console;
mod db;
mod egress;
mod files;
mod hash;
pub mod headers;
mod manifest;
pub mod openapi;
pub mod pack;
mod preview;
mod receive;
mod reserve;
mod retention;
mod routing;
mod stage;
mod upload;

use std::sync::Arc;

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use kernel::{
    ApiResult, Kernel,
    audit::Actor,
    config::OriginKind,
    context::{RequestCtx, Session},
};
use sqlx::Acquire;

pub use app_origin::is_platform;
use egress::Egress;
pub use manifest::valid_release_id;
#[doc(hidden)]
pub use stage::mark_validated;

pub(crate) struct Shared {
    pub kernel: Kernel,
    pub egress: Arc<Egress>,
    pub manifests: db::ManifestCache,
    pub reservations: Arc<reserve::DiskReservations>,
}

/// Lets the server flush the egress counters after the HTTP drain on shutdown.
#[derive(Clone)]
pub struct Handle {
    egress: Arc<Egress>,
}

impl Handle {
    pub async fn flush(&self) {
        self.egress.flush().await;
    }
}

/// The routes this crate owns, split by time policy.
pub struct Routes {
    /// Every route but upload, and the fallback: the server puts them under the request timeout.
    pub bounded: Router<Kernel>,
    /// Release upload, which streams a large body and enforces its own read deadline.
    pub upload: Router<Kernel>,
}

/// The routes and the router fallback this crate owns, plus the handle the server uses to flush
/// egress counters on shutdown. Runs startup writes and starts the flusher, so call it only to
/// serve.
pub async fn init(kernel: Kernel) -> Result<(Routes, Handle), String> {
    init_with_cancel(kernel, std::future::pending()).await
}

/// Variant of [`init`] whose interrupted-upload staging-lock wait aborts cleanly when `cancel`
/// resolves on server shutdown.
pub async fn init_with_cancel(
    kernel: Kernel,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<(Routes, Handle), String> {
    let c = &kernel.config;
    for dir in [&c.artifacts_dir, &c.staging_dir] {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    clear_interrupted_uploads(&kernel, cancel).await?;
    let egress = Arc::new(Egress::new(
        kernel.db.clone(),
        c.limits.public_egress_budget_bytes,
    ));
    egress.spawn_flusher();
    let request_limit = DefaultBodyLimit::max(c.limits.request_body_bytes as usize);
    let shared = Arc::new(Shared {
        kernel: kernel.clone(),
        egress: egress.clone(),
        manifests: db::ManifestCache::default(),
        reservations: Arc::default(),
    });
    #[expect(
        clippy::disallowed_methods,
        reason = "streaming release uploads enforce their own byte cap in upload::upload"
    )]
    let upload = Router::new()
        .route(
            "/api/v1/admin/apps/{app}/releases",
            post(upload::upload).layer(DefaultBodyLimit::disable()),
        )
        .with_state(shared.clone());
    let bounded = Router::new()
        .route("/api/v1/admin/apps/{app}/releases", get(admin::list))
        .route(
            "/api/v1/admin/apps/{app}/activate",
            post(admin::activate).layer(request_limit),
        )
        .route(
            "/api/v1/admin/apps/{app}/releases/{release}/retire",
            post(admin::retire).layer(request_limit),
        )
        .route(
            "/api/v1/admin/previews",
            post(preview::create).layer(request_limit),
        )
        .fallback(fallback)
        .with_state(shared);
    Ok((Routes { bounded, upload }, Handle { egress }))
}

/// `kurokeep release-stage`: stage a local archive with the upload route's validation,
/// audited as the CLI. Prints the same body the route returns.
pub async fn stage_file(
    kernel: &Kernel,
    app: &str,
    archive: &std::path::Path,
) -> ApiResult<serde_json::Value> {
    let source = upload::Source::File(archive.to_path_buf());
    // `upload::stage_release` takes the exclusive cross-process intake lock so HTTP intake and CLI
    // staging never overlap across processes.
    let reservations = Arc::new(reserve::DiskReservations::default());
    upload::stage_release(kernel, &reservations, Actor::Cli, app, source).await
}

/// `kurokeep release-activate`: the route's compare-and-set, audited as the CLI. Returns the
/// new `release_version`.
pub async fn activate(kernel: &Kernel, app: &str, release: &str, expected_version: i64) -> ApiResult<i64> {
    admin::activate_release(kernel, Actor::Cli, app, release, expected_version).await
}

/// `kurokeep release-status`: active release, `release_version` and visibility. Read only.
pub async fn status(kernel: &Kernel, app: &str) -> ApiResult<serde_json::Value> {
    admin::app_head(kernel, app).await
}

const INTERRUPTED_REASON: &str = "upload interrupted by a restart";

async fn acquire_staging_lock(
    dir: &std::path::Path,
    mut cancel: impl std::future::Future<Output = ()> + Unpin,
) -> Result<std::fs::File, String> {
    loop {
        let path = dir.to_path_buf();
        let res = tokio::select! {
            biased;
            () = &mut cancel => return Err("shutdown signal received while waiting for release staging lock".into()),
            r = tokio::task::spawn_blocking(move || stage::lock_staging(&path, false)) => r,
        };
        match res
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot lock {}: {e}", dir.display()))?
        {
            Some(lock) => return Ok(lock),
            None => {
                tokio::select! {
                    biased;
                    () = &mut cancel => return Err("shutdown signal received while waiting for release staging lock".into()),
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
        }
    }
}

async fn run_recovery_step<T, E, Fut>(
    deadline: tokio::time::Instant,
    mut cancel: impl std::future::Future<Output = ()> + Unpin,
    fut: Fut,
) -> Result<Result<T, E>, String>
where
    Fut: std::future::Future<Output = Result<T, E>>,
{
    tokio::select! {
        biased;
        () = &mut cancel => Err("shutdown signal received during release recovery".into()),
        res = tokio::time::timeout_at(deadline, fut) => match res {
            Ok(inner) => Ok(inner),
            Err(_) => Err("release startup recovery timed out".into()),
        },
    }
}

async fn run_recovery_tx<'q>(
    db: &sqlx::PgPool,
    deadline: tokio::time::Instant,
    mut cancel: impl std::future::Future<Output = ()> + Unpin,
    action: &str,
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<(), String> {
    let mut conn = run_recovery_step(deadline, &mut cancel, db.acquire())
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
    conn.close_on_drop();
    let res = async {
        let mut tx = run_recovery_step(deadline, &mut cancel, conn.begin())
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        run_recovery_step(
            deadline,
            &mut cancel,
            sqlx::query("SET LOCAL client_connection_check_interval = '1s'").execute(&mut *tx),
        )
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
        run_recovery_step(deadline, &mut cancel, query.execute(&mut *tx))
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        run_recovery_step(deadline, &mut cancel, tx.commit())
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        Ok::<(), String>(())
    }
    .await;
    if res.is_err() {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), conn.close()).await;
        return res;
    }
    res
}

async fn claim_interrupted_uploads(
    db: &sqlx::PgPool,
    stale_ids: &[uuid::Uuid],
    deadline: tokio::time::Instant,
    cancel: impl std::future::Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        deadline,
        cancel,
        "claim interrupted uploads",
        sqlx::query(
            "UPDATE releases SET reason = $1 \
             WHERE upload_id = ANY($2) AND state = 'staged' AND reason IS NULL",
        )
        .bind(INTERRUPTED_REASON)
        .bind(stale_ids),
    )
    .await
}

async fn close_interrupted_upload(
    db: &sqlx::PgPool,
    upload_id: uuid::Uuid,
    deadline: tokio::time::Instant,
    cancel: impl std::future::Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        deadline,
        cancel,
        "close interrupted upload",
        sqlx::query(
            "UPDATE releases SET state = 'rejected' \
             WHERE upload_id = $1 AND state = 'staged' AND reason = $2",
        )
        .bind(upload_id)
        .bind(INTERRUPTED_REASON),
    )
    .await
}

/// Uploads interrupted by a restart never finished validation. Their staging files go, and their
/// rows are closed so the id is free unless the artifact directory already exists. Both happen
/// under the staging lock, waiting for a `release-stage` CLI upload already in progress, so a
/// restart never removes its files or closes its `staged` row. Assumes no other server process
/// uses this staging directory (deploys stop the old server first; docs/OPERATIONS.md).
async fn clear_interrupted_uploads(
    kernel: &Kernel,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    tokio::pin!(cancel);
    let dir = &kernel.config.staging_dir;
    let _lock = acquire_staging_lock(dir, cancel.as_mut()).await?;
    let recovery_deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let mut entries = run_recovery_step(recovery_deadline, cancel.as_mut(), tokio::fs::read_dir(dir))
        .await?
        .map_err(|e| e.to_string())?;
    while let Some(e) = run_recovery_step(recovery_deadline, cancel.as_mut(), entries.next_entry())
        .await?
        .map_err(|e| e.to_string())?
    {
        if e.file_name() == stage::INTAKE_LOCK_FILE {
            continue;
        }
        let p = e.path();
        let is_dir = run_recovery_step(recovery_deadline, cancel.as_mut(), e.file_type())
            .await?
            .map(|t| t.is_dir())
            .unwrap_or(false);
        let removed = if is_dir {
            run_recovery_step(recovery_deadline, cancel.as_mut(), tokio::fs::remove_dir_all(&p)).await?
        } else {
            run_recovery_step(recovery_deadline, cancel.as_mut(), tokio::fs::remove_file(&p)).await?
        };
        removed.map_err(|err| format!("cannot clear staging entry {}: {err}", p.display()))?;
    }
    // Commit the claim before deleting any artifact files: `reason IS NOT NULL` permanently
    // blocks a delayed `stage.rs` validation (`WHERE state = 'staged' AND reason IS NULL`),
    // while keeping `state = 'staged'` still holds `releases_app_release` so no new upload can
    // reuse `(app_id, release_id)` until directory removal succeeds and the row becomes
    // `rejected`. A crash or I/O error mid-cleanup leaves the row claimed for the next startup
    // to retry.
    let stale_ids: Vec<uuid::Uuid> = run_recovery_step(
        recovery_deadline,
        cancel.as_mut(),
        sqlx::query_scalar(
            "SELECT upload_id FROM releases WHERE state = 'staged' AND reason IS NULL ORDER BY upload_id",
        )
        .fetch_all(&kernel.db),
    )
    .await?
    .map_err(|e| format!("cannot list interrupted uploads to claim: {e}"))?;
    if !stale_ids.is_empty() {
        claim_interrupted_uploads(&kernel.db, &stale_ids, recovery_deadline, cancel.as_mut()).await?;
    }
    let claimed: Vec<(uuid::Uuid, String, Option<String>)> = run_recovery_step(
        recovery_deadline,
        cancel.as_mut(),
        sqlx::query_as(
            "SELECT upload_id, app_id, release_id FROM releases \
             WHERE state = 'staged' AND reason = $1 ORDER BY upload_id",
        )
        .bind(INTERRUPTED_REASON)
        .fetch_all(&kernel.db),
    )
    .await?
    .map_err(|e| format!("cannot list interrupted uploads: {e}"))?;
    for (upload_id, app, release) in claimed {
        if let Some(release) = release {
            let target = db::release_dir(kernel, &app, &release);
            match run_recovery_step(
                recovery_deadline,
                cancel.as_mut(),
                tokio::fs::remove_dir_all(&target),
            )
            .await?
            {
                Ok(()) => tracing::warn!(
                    app,
                    release,
                    "removed the files of an upload interrupted by a restart"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot remove {}: {e}", target.display())),
            }
        }
        close_interrupted_upload(&kernel.db, upload_id, recovery_deadline, cancel.as_mut()).await?;
    }
    Ok(())
}

/// Dispatch by origin kind. Only reached when no explicit route matched.
async fn fallback(State(st): State<Arc<Shared>>, ctx: RequestCtx, req: Request) -> Response {
    let session = req.extensions().get::<Option<Session>>().cloned().flatten();
    let (parts, _body) = req.into_parts();
    match ctx.origin.kind {
        OriginKind::Management => console::serve(&st.kernel, &ctx, &parts).await,
        OriginKind::App => app_origin::serve(&st, &ctx, session, &parts).await,
        OriginKind::Preview => preview::serve(&st, &ctx, &parts).await,
    }
    .into_response()
}

/// Retention: expired preview records, old rejected uploads, and the manifests and files of
/// releases retired more than `retention_days` ago, in bounded batches.
pub async fn prune(kernel: &Kernel) {
    retention::prune_rows(kernel).await;
    retention::remove_retired(kernel).await;
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn acquire_staging_lock_cancels_while_held_and_succeeds_when_released() {
        let dir = std::env::temp_dir().join(format!(
            "mw-releases-staging-lock-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create staging dir");

        let holder = super::stage::lock_staging(&dir, false)
            .expect("initial lock call")
            .expect("holder acquires non-blocking lock");
        let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = cancel.clone();
        let waiter = cancel.notified();
        tokio::pin!(waiter);
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            notify.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let started = Instant::now();
        let err = super::acquire_staging_lock(&dir, waiter)
            .await
            .expect_err("held lock should cancel cleanly");
        assert!(err.contains("shutdown"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
        trigger.abort();

        drop(holder);
        let acquired = tokio::time::timeout(
            Duration::from_secs(1),
            super::acquire_staging_lock(&dir, std::future::pending()),
        )
        .await
        .expect("acquire completes within timeout")
        .expect("lock succeeds once holder drops");
        drop(acquired);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_recovery_step_cancels_and_times_out_while_holding_and_releasing_lock() {
        let dir = std::env::temp_dir().join(format!(
            "mw-releases-recovery-step-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create staging dir");

        let cancel = tokio::sync::Notify::new();
        {
            let _held = super::stage::lock_staging(&dir, false)
                .expect("lock staging")
                .expect("acquire staging lock");
            assert!(
                super::stage::lock_staging(&dir, false)
                    .expect("contend check")
                    .is_none(),
                "staging lock should be held during recovery step"
            );
            let waiter = cancel.notified();
            tokio::pin!(waiter);
            cancel.notify_one();
            let err = super::run_recovery_step(
                tokio::time::Instant::now() + Duration::from_secs(10),
                waiter,
                std::future::pending::<Result<(), &str>>(),
            )
            .await
            .expect_err("cancel stops recovery step");
            assert!(err.contains("shutdown"), "{err}");
        }
        let reacquired = super::stage::lock_staging(&dir, false)
            .expect("post-cancel lock check")
            .expect("staging lock released after scope exits");
        drop(reacquired);

        let err = super::run_recovery_step(
            tokio::time::Instant::now() + Duration::from_millis(20),
            std::future::pending(),
            std::future::pending::<Result<(), &str>>(),
        )
        .await
        .expect_err("deadline stops stalled recovery step");
        assert!(err.contains("timed out"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
