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
mod recovery;
mod reserve;
mod retention;
mod routing;
mod stage;
mod upload;

use std::sync::{Arc, atomic::AtomicBool};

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

    pub async fn flush_fenced(&self, fence: Option<kernel::serve_fence::ServeFence>) {
        self.egress.flush_fenced(fence).await;
    }

    pub async fn flush_fenced_within(
        &self,
        fence: Option<kernel::serve_fence::ServeFence>,
        retry_window: std::time::Duration,
    ) {
        self.egress.flush_fenced_within(fence, retry_window).await;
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
    init_with_cancel(
        kernel,
        std::future::pending(),
        Arc::new(AtomicBool::new(false)),
        None,
        None,
    )
    .await
}

/// Variant of [`init`] whose interrupted-upload staging-lock wait aborts cleanly when `cancel`
/// resolves or `cancelled` latches on server shutdown, bounds startup to `startup_deadline`, and
/// fences egress flushes on `fence`.
pub async fn init_with_cancel(
    kernel: Kernel,
    cancel: impl std::future::Future<Output = ()>,
    cancelled: Arc<AtomicBool>,
    fence: Option<kernel::serve_fence::ServeFence>,
    startup_deadline: Option<tokio::time::Instant>,
) -> Result<(Routes, Handle), String> {
    let c = &kernel.config;
    tokio::pin!(cancel);
    recovery::ensure_dirs(
        &[&c.artifacts_dir, &c.staging_dir],
        std::time::Duration::from_secs(c.limits.shutdown_grace_secs),
        &cancelled,
        cancel.as_mut(),
        startup_deadline,
    )
    .await?;
    recovery::clear_interrupted_uploads(&kernel, &cancelled, cancel.as_mut(), fence, startup_deadline)
        .await?;
    let egress = Arc::new(Egress::new_fenced(
        kernel.db.clone(),
        c.limits.public_egress_budget_bytes,
        fence,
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
