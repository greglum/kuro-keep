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
    let c = &kernel.config;
    for dir in [&c.artifacts_dir, &c.staging_dir] {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    clear_interrupted_uploads(&kernel).await?;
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
    // The CLI is its own process and cannot see the server's reservations, nor the server its
    // extraction. It keeps room for one server body arriving meanwhile: free disk must cover
    // `min_free_disk_bytes + upload_compressed_bytes + upload_unpacked_bytes`.
    let slack = kernel.config.limits.upload_compressed_bytes;
    let reservations = Arc::new(reserve::DiskReservations::new(db::free_disk_bytes, slack));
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

/// Uploads interrupted by a restart never finished validation. Their staging files go, and their
/// rows are closed so the id is free unless the artifact directory already exists. Both happen
/// under the staging lock, waiting for a `release-stage` CLI upload already in progress, so a
/// restart never removes its files or closes its `staged` row. Assumes no other server process
/// uses this staging directory (deploys stop the old server first; docs/OPERATIONS.md).
async fn clear_interrupted_uploads(kernel: &Kernel) -> Result<(), String> {
    let dir = &kernel.config.staging_dir;
    let path = dir.clone();
    let _lock = tokio::task::spawn_blocking(move || stage::lock_staging(&path, true))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("cannot lock {}: {e}", dir.display()))?;
    let mut entries = tokio::fs::read_dir(dir).await.map_err(|e| e.to_string())?;
    while let Some(e) = entries.next_entry().await.map_err(|e| e.to_string())? {
        let p = e.path();
        let removed = if e.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
            tokio::fs::remove_dir_all(&p).await
        } else {
            tokio::fs::remove_file(&p).await
        };
        removed.map_err(|err| format!("cannot clear staging entry {}: {err}", p.display()))?;
    }
    // Commit the claim before deleting any artifact files: `reason IS NOT NULL` permanently
    // blocks a delayed `stage.rs` validation (`WHERE state = 'staged' AND reason IS NULL`),
    // while keeping `state = 'staged'` still holds `releases_app_release` so no new upload can
    // reuse `(app_id, release_id)` until directory removal succeeds and the row becomes
    // `rejected`. A crash or I/O error mid-cleanup leaves the row claimed for the next startup
    // to retry.
    sqlx::query("UPDATE releases SET reason = $1 WHERE state = 'staged' AND reason IS NULL")
        .bind(INTERRUPTED_REASON)
        .execute(&kernel.db)
        .await
        .map_err(|e| format!("cannot claim interrupted uploads: {e}"))?;
    let claimed: Vec<(uuid::Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT upload_id, app_id, release_id FROM releases \
         WHERE state = 'staged' AND reason = $1 ORDER BY upload_id",
    )
    .bind(INTERRUPTED_REASON)
    .fetch_all(&kernel.db)
    .await
    .map_err(|e| format!("cannot list interrupted uploads: {e}"))?;
    for (upload_id, app, release) in claimed {
        if let Some(release) = release {
            let target = db::release_dir(kernel, &app, &release);
            match tokio::fs::remove_dir_all(&target).await {
                Ok(()) => tracing::warn!(
                    app,
                    release,
                    "removed the files of an upload interrupted by a restart"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot remove {}: {e}", target.display())),
            }
        }
        sqlx::query(
            "UPDATE releases SET state = 'rejected' \
             WHERE upload_id = $1 AND state = 'staged' AND reason = $2",
        )
        .bind(upload_id)
        .bind(INTERRUPTED_REASON)
        .execute(&kernel.db)
        .await
        .map_err(|e| format!("cannot close interrupted upload {upload_id}: {e}"))?;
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
