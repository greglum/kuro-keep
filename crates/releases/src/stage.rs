//! Release staging execution under the deployment lock: extract and verify an archive off the
//! async runtime, claim the release id, make files read-only, rename into
//! `artifacts/<app>/<release>/`, and mark the release validated.

use std::{path::Path as FsPath, sync::Arc};

use kernel::{ApiError, ApiResult, Code, Kernel, audit::Actor};
use uuid::Uuid;

use crate::{
    archive::{self, Extracted},
    db,
    hash::digest_file,
    receive::staging_failed,
    reserve::{Claim, DiskReservations},
    upload::{Failure, refuse_reservation, refused},
};

pub(crate) type Staged = (String, String, Extracted);

/// Under the staging lock: reserve room for every unpacked byte, then extract, place, and remove
/// the staging directory. The outer `Err` is a refusal that records no release row.
pub(crate) async fn stage_locked(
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

/// Transition an unclaimed staged upload to `validated`. Returns `true` only when the row is
/// still `(state = 'staged', reason IS NULL)`, so a delayed validation cannot validate a row
/// claimed for restart cleanup.
pub async fn mark_validated(db: &sqlx::PgPool, upload_id: Uuid) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE releases SET state = 'validated', validated_at = now() \
         WHERE upload_id = $1 AND state = 'staged' AND reason IS NULL",
    )
    .bind(upload_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() == 1)
}

async fn stage(
    k: &Kernel,
    app: &str,
    upload_id: Uuid,
    archive_path: &FsPath,
    staging: &FsPath,
    actor: Actor,
) -> Result<Staged, Failure> {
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
        sqlx::query(
            "UPDATE releases SET state = 'rejected', reason = $2 \
             WHERE upload_id = $1 AND state = 'staged' AND reason IS NULL",
        )
        .bind(upload_id)
        .bind("the release could not be stored")
        .execute(&k.db)
        .await?;
        return Err(staging_failed(e));
    }
    match mark_validated(&k.db, upload_id).await {
        Ok(true) => Ok((release, digest, extracted)),
        Ok(false) => {
            // Startup reconciliation owns cleanup while `(state='staged', reason IS NOT NULL)`, or
            // already deleted the directory and released `(app, release)` to a newer upload once
            // `rejected`. Never delete `&target` here after losing the claim.
            tracing::warn!(
                app,
                release,
                "release upload lost its staged claim before validation; leaving placed path to reconciliation"
            );
            Err(Failure::Internal(ApiError::internal(
                "release upload was interrupted before validation",
            )))
        }
        Err(e) => {
            // An error does not prove the update did not commit (the reply can be lost after the
            // commit), so look again. Validated: keep the files. For any other state (`staged` or
            // `rejected`) or a read error, do not touch `&target`: startup reconciles claimed or
            // remaining `staged` rows, while `rejected` means startup already removed the old
            // directory and a newer upload may own `&target`.
            let state: Result<String, _> =
                sqlx::query_scalar("SELECT state FROM releases WHERE upload_id = $1")
                    .bind(upload_id)
                    .fetch_one(&k.db)
                    .await;
            match state.as_deref() {
                Ok("validated") => {
                    tracing::warn!(error = %e, app, release, "release validated although its update reported an error");
                    return Ok((release, digest, extracted));
                }
                Ok(other) => {
                    tracing::warn!(
                        error = %e,
                        state = other,
                        app,
                        release,
                        "release update outcome uncertain; leaving placed path to reconciliation"
                    );
                }
                Err(re) => {
                    tracing::error!(error = %re, app, release, "cannot read the state of an unvalidated release");
                }
            }
            Err(e.into())
        }
    }
}
