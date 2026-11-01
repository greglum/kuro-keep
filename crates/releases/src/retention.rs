//! Disk retention for release artifacts. A retired release never serves again: activation needs a
//! `validated` release, and `/_r/<release>/` serves only validated ones. Once a release has been
//! retired for `retention_days`, its directory under `artifacts/<app>/` is removed. Active,
//! validated (including pinned) and staged releases are never touched. Rejected uploads normally
//! leave no directory, since staging is removed on every path; the exception is a placement that
//! failed after the rename, which an operator removes by hand.
//!
//! The scan starts from the directories on disk, so a removed directory is never revisited and
//! rows need no marker. At most `retention_batch` directories go per run.

use kernel::Kernel;

use crate::db;

pub(crate) async fn remove_retired(kernel: &Kernel) {
    let l = &kernel.config.limits;
    let mut budget = i64::from(l.retention_batch);
    let days = i32::try_from(l.retention_days).unwrap_or(i32::MAX);
    let apps: Vec<String> = match sqlx::query_scalar("SELECT id FROM apps ORDER BY id")
        .fetch_all(&kernel.db)
        .await
    {
        Ok(apps) => apps,
        Err(e) => {
            tracing::warn!(error = %e, "release artifact retention failed");
            return;
        }
    };
    for app in apps {
        if budget <= 0 {
            break;
        }
        let on_disk = match release_dirs(&kernel.config.artifacts_dir.join(&app)).await {
            Ok(names) if names.is_empty() => continue,
            Ok(names) => names,
            Err(e) => {
                tracing::warn!(error = %e, app, "release artifact retention could not list releases");
                continue;
            }
        };
        let expired: Vec<String> = match sqlx::query_scalar(
            "SELECT r.release_id FROM releases r JOIN apps a ON a.id = r.app_id
              WHERE r.app_id = $1 AND r.state = 'retired' AND r.release_id = ANY($2)
                AND r.retired_at < now() - make_interval(days => $3)
                AND r.release_id IS DISTINCT FROM a.active_release
              ORDER BY r.upload_id LIMIT $4",
        )
        .bind(&app)
        .bind(&on_disk)
        .bind(days)
        .bind(budget)
        .fetch_all(&kernel.db)
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, app, "release artifact retention failed");
                continue;
            }
        };
        for release in expired {
            budget -= 1;
            // `release` equals a directory name read above, so the path stays under the app's.
            let dir = db::release_dir(kernel, &app, &release);
            // remove_dir_all removes a symlink itself and never follows it.
            match tokio::fs::remove_dir_all(&dir).await {
                Ok(()) => tracing::info!(app, release, "removed retired release files"),
                Err(e) => tracing::warn!(error = %e, app, release, "could not remove retired release files"),
            }
        }
    }
}

/// Names of the release directories under one app's artifact directory; none if it is missing.
async fn release_dirs(dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    while let Some(e) = entries.next_entry().await? {
        if e.file_type().await?.is_dir()
            && let Ok(name) = e.file_name().into_string()
        {
            names.push(name);
        }
    }
    Ok(names)
}
