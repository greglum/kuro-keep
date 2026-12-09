//! Stage a release under the deployment lock. Extract and verify the archive off the async
//! runtime, claim the release id, make the files read-only, and move them into
//! `artifacts/<app>/<release>/`. Commit validation and its success audit together.

use std::{path::Path as FsPath, sync::Arc};

use kernel::{
    ApiError, ApiResult, Code, Kernel,
    audit::{self, Actor},
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    archive::{self, Extracted},
    db,
    hash::digest_file,
    receive::staging_failed,
    reserve::{Claim, DiskReservations},
    upload::{ACTION, Failure, refuse_reservation, refused},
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

/// Intake lock file under `artifacts_dir`: HTTP uploads hold a shared flock while a body
/// arrives and until its archive file is removed; CLI `release-stage` holds an exclusive flock
/// across space reservation and extraction so both processes never promise the same free bytes.
pub(crate) const INTAKE_LOCK_FILE: &str = ".intake.lock";

fn try_flock(
    handle: std::fs::File,
    op: rustix::fs::FlockOperation,
) -> std::io::Result<Option<std::fs::File>> {
    use rustix::io::Errno;
    match rustix::fs::flock(&handle, op) {
        Ok(()) => Ok(Some(handle)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Non-blocking cross-process lock on `artifacts_dir/.intake.lock`: shared when `exclusive` is
/// `false` (HTTP upload intake) or exclusive when `true` (CLI `release-stage`). The inode is
/// distinct from `staging_dir` even when both paths point to the same directory and is never
/// unlinked, so callers on separate processes contend on one inode cleanly.
pub(crate) fn lock_intake(artifacts_dir: &FsPath, exclusive: bool) -> std::io::Result<Option<std::fs::File>> {
    use rustix::fs::FlockOperation;
    use std::{fs::OpenOptions, io::ErrorKind};

    let path = artifacts_dir.join(INTAKE_LOCK_FILE);
    let handle = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            std::fs::create_dir_all(artifacts_dir)?;
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)
            {
                Ok(f) => f,
                Err(ce) if ce.kind() == ErrorKind::PermissionDenied => std::fs::File::open(&path)?,
                Err(ce) => return Err(ce),
            }
        }
        Err(e) => return Err(e),
    };
    let op = if exclusive {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    try_flock(handle, op)
}

/// One release upload at a time per deployment: an exclusive, non-blocking `flock` on the staging
/// directory, kept while the returned handle lives. It covers the server and the
/// `release-stage` CLI alike (each opens the directory itself) and ends if the process dies.
/// `None` means another upload holds it; waiting would hold an admission permit, so uploads
/// refuse instead.
/// With `wait`, it blocks until the lock is free (run that off the async runtime).
pub(crate) fn lock_staging(dir: &FsPath, wait: bool) -> std::io::Result<Option<std::fs::File>> {
    use rustix::fs::FlockOperation;
    let handle = std::fs::File::open(dir)?;
    let op = if wait {
        FlockOperation::LockExclusive
    } else {
        FlockOperation::NonBlockingLockExclusive
    };
    try_flock(handle, op)
}

/// Mark a staged upload as validated and record its success audit in one transaction.
/// Return `false` if the row has left `staged` or startup has claimed it for cleanup.
pub async fn mark_validated(
    db: &sqlx::PgPool,
    upload_id: Uuid,
    event: audit::Event<'_>,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let done = sqlx::query(
        "UPDATE releases SET state = 'validated', validated_at = now() \
         WHERE upload_id = $1 AND state = 'staged' AND reason IS NULL",
    )
    .bind(upload_id)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    audit::record(&mut *tx, event).await?;
    tx.commit().await?;
    Ok(true)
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
    let detail = json!({"release": release, "archive_sha256": digest, "files": extracted.files.len()});
    match mark_validated(&k.db, upload_id, actor.success(ACTION, ("app", app), detail)).await {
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
            // The commit reply can be lost. A `validated` row confirms both validation and
            // its success audit committed. Leave the files in place in all cases. Startup
            // handles `staged` rows, and a newer upload may already own a `rejected` row's path.
            let state: Result<String, _> =
                sqlx::query_scalar("SELECT state FROM releases WHERE upload_id = $1")
                    .bind(upload_id)
                    .fetch_one(&k.db)
                    .await;
            match state.as_deref() {
                Ok("validated") => {
                    tracing::warn!(error = %e, app, release, "release validation and audit committed despite a transaction error");
                    return Ok((release, digest, extracted));
                }
                Ok(other) => {
                    tracing::warn!(
                        error = %e,
                        state = other,
                        app,
                        release,
                        "release validation failed; leaving placed path to reconciliation"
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn intake_lock_allows_concurrent_shared_and_excludes_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let s1 = lock_intake(dir.path(), false)
            .unwrap()
            .expect("first shared lock");
        let s2 = lock_intake(dir.path(), false)
            .unwrap()
            .expect("second shared lock");
        assert!(
            lock_intake(dir.path(), true).unwrap().is_none(),
            "exclusive lock must be refused while shared locks are held"
        );
        drop(s1);
        assert!(
            lock_intake(dir.path(), true).unwrap().is_none(),
            "exclusive lock must stay refused until last shared lock drops"
        );
        // Taking an exclusive staging lock on the same directory does not conflict with the
        // shared intake lock because `.intake.lock` has its own inode.
        let staging = lock_staging(dir.path(), false)
            .unwrap()
            .expect("staging lock on same directory succeeds while shared intake is held");
        drop((staging, s2));

        let ex = lock_intake(dir.path(), true)
            .unwrap()
            .expect("exclusive lock succeeds");
        assert!(
            lock_intake(dir.path(), false).unwrap().is_none(),
            "shared lock must be refused while exclusive lock is held"
        );
        assert!(
            lock_intake(dir.path(), true).unwrap().is_none(),
            "second exclusive lock must be refused while exclusive lock is held"
        );
        drop(ex);
        assert!(lock_intake(dir.path(), false).unwrap().is_some());
    }
}
