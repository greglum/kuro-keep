//! Release staging, shared by `POST /api/v1/admin/apps/{app}/releases` and the
//! `kurokeep release-stage` CLI: take the archive (streamed to staging and counted against
//! `upload_compressed_bytes`, or a local file checked against the same limit), extract and verify
//! it off the async runtime, claim the release id, make files read-only, rename into
//! `artifacts/<app>/<release>/`, then commit validation and its success audit together. Extraction
//! runs one upload at a time. Every rejection records a `rejected` row with a safe reason.
//! The active release never changes.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Code, Kernel, PathArgs,
    audit::{self, Actor},
    context::{ManagementSession, RequestCtx},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Shared, db,
    receive::{open_file, receive, staging_failed, upload_deadline},
    reserve::{Claim, DiskReservations, Refused, Reservation},
    stage,
};

pub(crate) const ACTION: &str = "release.upload";

pub(crate) enum Failure {
    Rejected {
        code: Code,
        reason: String,
        release: Option<String>,
        digest: Option<String>,
    },
    Internal(ApiError),
}

pub(crate) fn reject(reason: impl Into<String>, digest: Option<&str>) -> Failure {
    Failure::Rejected {
        code: Code::ValidationFailed,
        reason: reason.into(),
        release: None,
        digest: digest.map(str::to_owned),
    }
}

impl From<ApiError> for Failure {
    fn from(e: ApiError) -> Self {
        Self::Internal(e)
    }
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

/// Where the archive comes from.
pub(crate) enum Source {
    /// An HTTP request body, streamed to a staging file that is removed afterwards.
    Body(axum::body::Body),
    /// A file already on the host (the CLI). Read in place and never removed.
    File(PathBuf),
}

#[utoipa::path(post, path = "/api/v1/admin/apps/{app}/releases", tag = "releases", params(("app" = String, Path)), request_body(content = String, content_type = "application/gzip", description = "A tar or gzip release archive"), responses((status = 201, description = "The validated release", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn upload(
    State(st): State<Arc<Shared>>,
    ctx: RequestCtx,
    ManagementSession(session): ManagementSession,
    PathArgs(app): PathArgs<String>,
    req: Request,
) -> ApiResult<Response> {
    let k = &st.kernel;
    let actor = Actor::Principal {
        id: session.principal.id,
        request: ctx.id,
    };
    if !db::can_publish(k, session.principal.id, &app).await? {
        audit::refused_by(
            &k.db,
            actor,
            ACTION,
            ("app", &app),
            json!({"reason": "forbidden"}),
        )
        .await;
        return Err(ctx.err(Code::Forbidden));
    }
    let body = stage_release(k, &st.reservations, actor, &app, Source::Body(req.into_body())).await?;
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// Longest stored rejection reason, in characters. Reasons can quote names from the archive.
const MAX_REASON_CHARS: usize = 512;

/// The archive being staged. An uploaded one lives in the staging directory and is removed on
/// async completion via `ArchiveFile::remove`. `Drop` keeps a synchronous fallback for mid-body
/// disconnects, cancellation, or panics so cancelled uploads leave staging clean immediately. While
/// its body is still arriving it holds a disk reservation for the compressed limit, and for the
/// whole intake lifecycle it holds `_intake_lock` (dropped last, after the staging file is deleted).
struct ArchiveFile {
    path: PathBuf,
    owned: bool,
    receiving: Option<Reservation>,
    _intake_lock: Option<std::fs::File>,
}

impl ArchiveFile {
    /// Remove an owned staging file off the async worker and disarm the `Drop` fallback.
    async fn remove(mut self) {
        if self.owned {
            let _ = tokio::fs::remove_file(&self.path).await;
            self.owned = false;
        }
    }
}

impl Drop for ArchiveFile {
    fn drop(&mut self) {
        if self.owned {
            // Nothing to report: a missing file is already the wanted state, and restart clears
            // the staging directory anyway.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn acquire_intake_lock(
    k: &Kernel,
    actor: Actor,
    app: &str,
    exclusive: bool,
) -> ApiResult<std::fs::File> {
    let Some(lock) = stage::lock_intake(&k.config.artifacts_dir, exclusive).map_err(ApiError::internal)?
    else {
        refused(k, actor, app, "upload_in_progress").await;
        return Err(ApiError::with_message(
            Code::Overloaded,
            "Another release upload is in progress. Try again when it finishes.",
        ));
    };
    Ok(lock)
}

/// Stage and validate one archive for `app`, recording the release row and the audit event.
/// The caller has already authorized `actor`.
///
/// HTTP bodies hold a shared cross-process intake lock from reservation through archive removal
/// while `reservations` keeps concurrent server bodies and extraction from promising the same
/// free disk twice; CLI `release-stage` holds an exclusive intake lock so HTTP intake and CLI
/// staging never overlap across processes.
pub(crate) async fn stage_release(
    k: &Kernel,
    reservations: &Arc<DiskReservations>,
    actor: Actor,
    app: &str,
    source: Source,
) -> ApiResult<Value> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE id = $1)")
        .bind(app)
        .fetch_one(&k.db)
        .await?;
    if !exists {
        return Err(ApiError::new(Code::NotFound));
    }
    let l = &k.config.limits;
    let dir = &k.config.staging_dir;
    let upload_id = Uuid::now_v7();
    let (archive, received) = match source {
        Source::Body(body) => {
            let intake_lock = acquire_intake_lock(k, actor, app, false).await?;
            let claim = Claim::Body(actor.principal());
            let receiving =
                match reservations.reserve(dir, l.min_free_disk_bytes, l.upload_compressed_bytes, claim)? {
                    Ok(r) => r,
                    Err(why) => {
                        drop(intake_lock);
                        return Err(refuse_reservation(k, actor, app, why).await);
                    }
                };
            let path = k.config.staging_dir.join(format!("{upload_id}.archive"));
            // Created synchronously, before the guard that removes it exists: an async create
            // cancelled by a client disconnect could finish after the guard's drop and leave an
            // empty file behind. Opened read+write so extraction reads the same file descriptor
            // after rewinding.
            let created = std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path);
            let mut archive = ArchiveFile {
                path,
                owned: created.is_ok(),
                receiving: Some(receiving),
                _intake_lock: Some(intake_lock),
            };
            let idle = Duration::from_secs(l.request_timeout_secs);
            let total = upload_deadline(l.upload_compressed_bytes, l.request_timeout_secs);
            let received = match created {
                Ok(file) => {
                    let file = tokio::fs::File::from_std(file);
                    receive(body, file, l.upload_compressed_bytes, idle, total).await
                }
                Err(e) => Err(staging_failed(e)),
            };
            // What was written now counts against free disk directly.
            archive.receiving = None;
            (archive, received)
        }
        Source::File(path) => {
            let opened = open_file(&path, l.upload_compressed_bytes).await;
            let intake_lock = if opened.is_ok() {
                Some(acquire_intake_lock(k, actor, app, true).await?)
            } else {
                None
            };
            let archive = ArchiveFile {
                path,
                owned: false,
                receiving: None,
                _intake_lock: intake_lock,
            };
            (archive, opened)
        }
    };
    let (k, app, reservations) = (k.clone(), app.to_owned(), reservations.clone());
    tokio::spawn(async move { finish(&k, &reservations, actor, &app, upload_id, archive, received).await })
        .await
        .map_err(ApiError::internal)?
}

pub(crate) async fn refused(k: &Kernel, actor: Actor, app: &str, reason: &str) {
    audit::refused_by(&k.db, actor, ACTION, ("app", app), json!({"reason": reason})).await;
}

pub(crate) async fn refuse_reservation(k: &Kernel, actor: Actor, app: &str, why: Refused) -> ApiError {
    match why {
        Refused::Busy => {
            refused(k, actor, app, "uploads_receiving").await;
            ApiError::with_message(
                Code::Overloaded,
                "Too many release uploads are arriving at once. Try again when one finishes.",
            )
        }
        Refused::NoRoom => {
            refused(k, actor, app, "storage_pressure").await;
            ApiError::new(Code::StoragePressure)
        }
    }
}

async fn finish(
    k: &Kernel,
    reservations: &Arc<DiskReservations>,
    actor: Actor,
    app: &str,
    upload_id: Uuid,
    archive: ArchiveFile,
    received: Result<std::fs::File, Failure>,
) -> ApiResult<Value> {
    let result = match received {
        Ok(file) => stage::stage_locked(k, reservations, actor, app, upload_id, file).await,
        Err(f) => Ok(Err(f)),
    };
    archive.remove().await;
    match result? {
        Ok((release, digest, extracted)) => Ok(json!({
            "app": app,
            "release": release,
            "state": "validated",
            "file_count": extracted.files.len(),
            "unpacked_bytes": extracted.unpacked_bytes,
            "archive_sha256": digest,
        })),
        Err(Failure::Internal(e)) => Err(e),
        Err(Failure::Rejected {
            code,
            reason,
            release,
            digest,
        }) => {
            let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
            sqlx::query(
                "INSERT INTO releases (upload_id, app_id, release_id, state, reason, archive_sha256, uploaded_by)
                 VALUES ($1, $2, $3, 'rejected', $4, $5, $6)",
            )
            .bind(upload_id)
            .bind(app)
            .bind(&release)
            .bind(&reason)
            .bind(&digest)
            .bind(actor.principal())
            .execute(&k.db)
            .await?;
            refused(k, actor, app, &reason).await;
            Err(ApiError::with_message(code, reason))
        }
    }
}
