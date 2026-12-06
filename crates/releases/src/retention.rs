//! Retention for release records and artifacts. A retired release never serves again: activation
//! needs a `validated` release, and `/_r/<release>/` and previews serve only validated ones. Once
//! a release has been retired for `retention_days`, its directory under `artifacts/<app>/` is
//! removed and its row's `manifest` is cleared; the row stays, so the release list and audit keep
//! its history and its release id stays claimed. Active, validated (including pinned) and staged
//! releases are never touched. Rejected uploads leave no directory for retention: staging is
//! removed on every path, and a placement whose `validated` write fails after the rename is
//! cleaned up (files removed, row rejected) at the next start while its row is still `staged`. If
//! the write had committed, the row is `validated` and the release is kept like any other.
//!
//! The directory scan starts from the directories on disk, so a removed directory is never
//! revisited and rows need no marker. At most `retention_batch` directories go per run. The
//! manifest is cleared by age alone, so a directory removed by hand loses its manifest too.

use std::time::{Duration, Instant};

use kernel::Kernel;

use crate::db;

/// Each statement stops after this long so one hourly run has a finite cost; the rest waits for
/// the next run.
const PRUNE_BUDGET: Duration = Duration::from_secs(120);

/// Expired preview records, rejected upload rows older than `retention_days`, and the manifests
/// of releases retired longer than that. Each statement repeats in `retention_batch` batches
/// until one comes back short, so a backlog drains however fast rows arrive.
pub(crate) async fn prune_rows(kernel: &Kernel) {
    let l = &kernel.config.limits;
    let batch = i64::from(l.retention_batch);
    let days = i32::try_from(l.retention_days).unwrap_or(i32::MAX);
    // `ctid = ANY(ARRAY(...))` runs the bounded select once and touches only its rows (a TID
    // scan), where `key IN (subquery)` may hash-join a scan of the whole table per batch.
    let statements = [
        (
            "preview_tokens",
            "DELETE FROM preview_tokens WHERE ctid = ANY(ARRAY(SELECT ctid FROM preview_tokens
               WHERE expires_at < now() LIMIT $1))",
        ),
        (
            "preview_access",
            "DELETE FROM preview_access WHERE ctid = ANY(ARRAY(SELECT ctid FROM preview_access
               WHERE expires_at < now() LIMIT $1))",
        ),
        (
            "rejected releases",
            "DELETE FROM releases WHERE ctid = ANY(ARRAY(SELECT ctid FROM releases
               WHERE state = 'rejected' AND created_at < now() - make_interval(days => $2) LIMIT $1))",
        ),
        (
            "retired manifests",
            "UPDATE releases SET manifest = NULL WHERE ctid = ANY(ARRAY(SELECT r.ctid FROM releases r
               WHERE r.state = 'retired' AND r.manifest IS NOT NULL
                 AND r.retired_at < now() - make_interval(days => $2)
                 AND NOT EXISTS (SELECT 1 FROM apps a WHERE a.id = r.app_id AND a.active_release = r.release_id)
               LIMIT $1))",
        ),
    ];
    for (table, sql) in statements {
        let deadline = Instant::now() + PRUNE_BUDGET;
        let mut total = 0u64;
        loop {
            let q = sqlx::query(sql).bind(batch);
            let q = if sql.contains("$2") { q.bind(days) } else { q };
            match q.execute(&kernel.db).await {
                Ok(r) => {
                    total += r.rows_affected();
                    if (r.rows_affected() as i64) < batch {
                        break;
                    }
                    if Instant::now() >= deadline {
                        tracing::warn!(table, "release retention prune hit its time budget");
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, table, "release retention prune failed");
                    break;
                }
            }
        }
        if total > 0 {
            tracing::info!(table, rows = total, "release retention pruned");
        }
    }
}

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
