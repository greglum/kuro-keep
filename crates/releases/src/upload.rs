//! Release staging, shared by `POST /api/v1/admin/apps/{app}/releases` and the
//! `middleware release-stage` CLI: take the archive (streamed to staging and counted against
//! `upload_compressed_bytes`, or a local file checked against the same limit), extract and verify
//! it off the async runtime, claim the release id, make files read-only, rename into
//! `artifacts/<app>/<release>/`, then mark it validated. Extraction runs one upload at a time. Every
//! rejection records a `rejected` row with a safe reason; the active release never changes.

use std::{
    path::{Path as FsPath, PathBuf},
    sync::Arc,
    time::Duration,
};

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
    Shared,
    archive::{self, Extracted},
    db,
    hash::digest_file,
    receive::{check_file, receive, staging_failed, upload_deadline},
    reserve::{Claim, DiskReservations, Refused, Reservation},
};

const ACTION: &str = "release.upload";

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

/// The upload route's `201` body and the CLI's output.
pub(crate) fn staged_body(app: &str, release: &str, digest: &str, extracted: &Extracted) -> Value {
    json!({
        "app": app,
        "release": release,
        "state": "validated",
        "file_count": extracted.files.len(),
        "unpacked_bytes": extracted.unpacked_bytes,
        "archive_sha256": digest,
    })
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

/// The archive being staged. An uploaded one lives in the staging directory and is removed when
/// this is dropped, including when the client disconnects mid-body. While its body is still
/// arriving it also holds a disk reservation for the compressed limit.
struct ArchiveFile {
    path: PathBuf,
    owned: bool,
    receiving: Option<Reservation>,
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

/// Stage and validate one archive for `app`, recording the release row and the audit event.
/// The caller has already authorized `actor`.
///
/// The body is received without the staging lock, since receiving can take minutes and the
/// compressed limit bounds what it writes; `reservations` keeps concurrent bodies and the
/// extraction from promising the same free disk twice. Extraction, placement and cleanup then
/// run under the lock in their own task, which finishes even if the client goes away.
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
            let claim = Claim::Body(actor.principal());
            let receiving =
                match reservations.reserve(dir, l.min_free_disk_bytes, l.upload_compressed_bytes, claim)? {
                    Ok(r) => r,
                    Err(why) => return Err(refuse_reservation(k, actor, app, why).await),
                };
            let path = k.config.staging_dir.join(format!("{upload_id}.archive"));
            // Created synchronously, before the guard that removes it exists: an async create
            // cancelled by a client disconnect could finish after the guard's drop and leave an
            // empty file behind.
            let created = std::fs::File::create(&path);
            let mut archive = ArchiveFile {
                path,
                owned: true,
                receiving: Some(receiving),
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
            let checked = check_file(&path, l.upload_compressed_bytes).await;
            let archive = ArchiveFile {
                path,
                owned: false,
                receiving: None,
            };
            (archive, checked)
        }
    };
    let (k, app, reservations) = (k.clone(), app.to_owned(), reservations.clone());
    tokio::spawn(async move { finish(&k, &reservations, actor, &app, upload_id, archive, received).await })
        .await
        .map_err(ApiError::internal)?
}

async fn refused(k: &Kernel, actor: Actor, app: &str, reason: &str) {
    audit::refused_by(&k.db, actor, ACTION, ("app", app), json!({"reason": reason})).await;
}

async fn refuse_reservation(k: &Kernel, actor: Actor, app: &str, why: Refused) -> ApiError {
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
    received: Result<(), Failure>,
) -> ApiResult<Value> {
    let result = match received {
        Ok(()) => stage_locked(k, reservations, actor, app, upload_id, &archive.path).await?,
        Err(f) => Err(f),
    };
    drop(archive);
    match result {
        Ok((release, digest, extracted)) => {
            let detail =
                json!({"release": release, "archive_sha256": digest, "files": extracted.files.len()});
            audit::record(&k.db, actor.success(ACTION, ("app", app), detail)).await?;
            Ok(staged_body(app, &release, &digest, &extracted))
        }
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

type Staged = (String, String, Extracted);

/// Under the staging lock: reserve room for every unpacked byte, then extract, place, and remove
/// the staging directory. The outer `Err` is a refusal that records no release row.
async fn stage_locked(
    k: &Kernel,
    reservations: &Arc<DiskReservations>,
    actor: Actor,
    app: &str,
    upload_id: Uuid,
    archive: &FsPath,
) -> ApiResult<Result<Staged, Failure>> {
    let Some(_lock) = lock_staging(&k.config.staging_dir, false).map_err(ApiError::internal)? else {
        refused(k, actor, app, "upload_in_progress").await;
        return Err(ApiError::with_message(
            Code::Overloaded,
            "Another release upload is in progress. Try again when it finishes.",
        ));
    };
    let l = &k.config.limits;
    let dir = &k.config.staging_dir;
    let _unpacking = match reservations.reserve(
        dir,
        l.min_free_disk_bytes,
        l.upload_unpacked_bytes,
        Claim::Extraction,
    )? {
        Ok(r) => r,
        Err(why) => return Err(refuse_reservation(k, actor, app, why).await),
    };
    let staging = k.config.staging_dir.join(upload_id.to_string());
    let result = stage(k, app, upload_id, archive, &staging, actor).await;
    if tokio::fs::try_exists(&staging).await.unwrap_or(false) {
        let _ = tokio::fs::remove_dir_all(&staging).await;
    }
    Ok(result)
}

/// One release upload at a time per deployment: an exclusive, non-blocking `flock` on the staging
/// directory, kept while the returned handle lives. It covers the server and the
/// `release-stage` CLI alike (each opens the directory itself) and ends if the process dies.
/// `None` means another upload holds it; waiting would hold an admission permit, so uploads
/// refuse instead.
/// With `wait`, it blocks until the lock is free (run that off the async runtime).
pub(crate) fn lock_staging(dir: &FsPath, wait: bool) -> std::io::Result<Option<std::fs::File>> {
    use rustix::{fs::FlockOperation, io::Errno};
    let handle = std::fs::File::open(dir)?;
    let op = if wait {
        FlockOperation::LockExclusive
    } else {
        FlockOperation::NonBlockingLockExclusive
    };
    match rustix::fs::flock(&handle, op) {
        Ok(()) => Ok(Some(handle)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn stage(
    k: &Kernel,
    app: &str,
    upload_id: Uuid,
    archive_path: &FsPath,
    staging: &FsPath,
    actor: Actor,
) -> Result<(String, String, Extracted), Failure> {
    let limits = &k.config.limits;
    tokio::fs::create_dir(staging).await.map_err(staging_failed)?;
    let (src, dst, app_owned) = (archive_path.to_path_buf(), staging.to_path_buf(), app.to_owned());
    let lim = archive::Limits {
        max_files: limits.upload_max_files,
        max_unpacked: limits.upload_unpacked_bytes,
        max_path_len: kernel::config::UPLOAD_MAX_PATH_LEN,
    };
    let (digest, extracted, named) = tokio::task::spawn_blocking(move || {
        let digest = digest_file(&src).map(|f| f.sha256);
        let extracted = archive::extract(&src, &dst, &app_owned, &lim);
        let named = extracted
            .is_err()
            .then(|| archive::named_release(&dst, &app_owned))
            .flatten();
        (digest, extracted, named)
    })
    .await
    .map_err(ApiError::internal)?;
    let digest = digest.map_err(ApiError::internal)?;
    let extracted = extracted.map_err(|e| e.into_failure(named, &digest))?;
    let release = extracted.manifest.release.clone();
    let manifest = serde_json::to_value(&extracted.manifest).map_err(ApiError::internal)?;
    // The bound manifest (up to 8 MiB) grows the connection's send buffer, which a pooled
    // connection keeps until it closes (`shrink_buffers` would still leave the last large block
    // referenced), so this connection is closed rather than returned, as for manifest loads in
    // `db.rs`.
    let mut conn = k.db.acquire().await?;
    conn.close_on_drop();
    let claimed = sqlx::query(
        "INSERT INTO releases (upload_id, app_id, release_id, state, manifest, file_count, unpacked_bytes, archive_sha256, uploaded_by)
         VALUES ($1, $2, $3, 'staged', $4, $5, $6, $7, $8)",
    )
    .bind(upload_id)
    .bind(app)
    .bind(&release)
    .bind(&manifest)
    .bind(extracted.files.len() as i32)
    .bind(extracted.unpacked_bytes as i64)
    .bind(&digest)
    .bind(actor.principal())
    .execute(&mut *conn)
    .await;
    drop(conn);
    match claimed {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(Failure::Rejected {
                code: Code::Conflict,
                reason: "this release id is already used for the app".into(),
                release: Some(release),
                digest: Some(digest),
            });
        }
        Err(e) => return Err(e.into()),
    }
    // Files go read-only while still in staging, so the rename is the last filesystem step: a
    // failure before it leaves nothing under `artifacts/` (the caller removes staging).
    let target = db::release_dir(k, app, &release);
    let placed = async {
        let s = staging.to_path_buf();
        tokio::task::spawn_blocking(move || archive::make_read_only(&s))
            .await
            .map_err(std::io::Error::other)??;
        tokio::fs::create_dir_all(target.parent().unwrap_or(&k.config.artifacts_dir)).await?;
        if tokio::fs::try_exists(&target).await? {
            return Err(std::io::Error::other("artifact directory already exists"));
        }
        tokio::fs::rename(staging, &target).await
    }
    .await;
    if let Err(e) = placed {
        tracing::error!(error = %e, app, release, "release placement failed");
        sqlx::query("UPDATE releases SET state = 'rejected', reason = $2 WHERE upload_id = $1")
            .bind(upload_id)
            .bind("the release could not be stored")
            .execute(&k.db)
            .await?;
        return Err(staging_failed(e));
    }
    let validated =
        sqlx::query("UPDATE releases SET state = 'validated', validated_at = now() WHERE upload_id = $1")
            .bind(upload_id)
            .execute(&k.db)
            .await;
    if let Err(e) = validated {
        // An error does not prove the update did not commit (the reply can be lost after the
        // commit), so look again. Validated: the files must stay. Still staged: remove them; the
        // row keeps the id claimed until a restart rejects it. Unknown: keep both, and the restart
        // removes the placed files of a row it rejects.
        let state: Result<String, _> = sqlx::query_scalar("SELECT state FROM releases WHERE upload_id = $1")
            .bind(upload_id)
            .fetch_one(&k.db)
            .await;
        match state.as_deref() {
            Ok("validated") => {
                tracing::warn!(error = %e, app, release, "release validated although its update reported an error");
                return Ok((release, digest, extracted));
            }
            Ok(_) => {
                if let Err(rm) = tokio::fs::remove_dir_all(&target).await {
                    tracing::error!(error = %rm, app, release, "cannot remove an unvalidated release directory");
                }
            }
            Err(re) => {
                tracing::error!(error = %re, app, release, "cannot read the state of an unvalidated release")
            }
        }
        return Err(e.into());
    }
    Ok((release, digest, extracted))
}
