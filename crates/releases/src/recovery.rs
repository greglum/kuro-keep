//! Release startup directory initialization and interrupted-upload reconciliation, bounded to
//! shutdown grace so neither filesystem I/O nor PostgreSQL locks outlive startup or drop the
//! staging lock early.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kernel::Kernel;
use sqlx::Acquire;

use crate::{db, stage};

const INTERRUPTED_REASON: &str = "upload interrupted by a restart";

async fn check_cancel_or_deadline(
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("shutdown signal received during release recovery".into());
    }
    tokio::select! {
        biased;
        () = &mut cancel => return Err("shutdown signal received during release recovery".into()),
        () = std::future::ready(()) => {}
    }
    if tokio::time::Instant::now() >= deadline {
        return Err("release startup recovery timed out".into());
    }
    Ok(())
}

pub(crate) async fn ensure_dirs(
    dirs: &[&Path],
    grace: Duration,
    cancelled: &Arc<AtomicBool>,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + grace;
    for dir in dirs {
        check_cancel_or_deadline(deadline, cancelled, &mut cancel).await?;
        run_recovery_step(deadline, &mut cancel, tokio::fs::create_dir_all(dir))
            .await?
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    Ok(())
}

async fn acquire_staging_lock(
    dir: &Path,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<Arc<std::fs::File>, String> {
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
            Some(lock) => return Ok(Arc::new(lock)),
            None => {
                tokio::select! {
                    biased;
                    () = &mut cancel => return Err("shutdown signal received while waiting for release staging lock".into()),
                    () = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        }
    }
}

async fn run_recovery_step<T, E, Fut>(
    deadline: tokio::time::Instant,
    mut cancel: impl Future<Output = ()> + Unpin,
    fut: Fut,
) -> Result<Result<T, E>, String>
where
    Fut: Future<Output = Result<T, E>>,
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

enum BlockingOutcome<T> {
    Done(T),
    Cancelled,
    TimedOut,
}

fn run_if_before_deadline<T>(
    cancelled: &AtomicBool,
    aborted: &AtomicBool,
    deadline: std::time::Instant,
    work: impl FnOnce() -> T,
) -> BlockingOutcome<T> {
    if cancelled.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) {
        return BlockingOutcome::Cancelled;
    }
    if std::time::Instant::now() >= deadline {
        return BlockingOutcome::TimedOut;
    }
    BlockingOutcome::Done(work())
}

async fn run_blocking_under_lock<T, F>(
    lock: &Arc<std::fs::File>,
    deadline: tokio::time::Instant,
    cancelled: &Arc<AtomicBool>,
    mut cancel: impl Future<Output = ()> + Unpin,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    check_cancel_or_deadline(deadline, cancelled, &mut cancel).await?;
    // Hold the staging lock inside the blocking closure until removal finishes or the process
    // exits, so a cancelled delete can never drop the flock while still modifying files.
    let hold = Arc::clone(lock);
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_check = Arc::clone(&aborted);
    let cancelled_check = Arc::clone(cancelled);
    let deadline_std = deadline.into_std();
    let handle = tokio::task::spawn_blocking(move || {
        let _hold = hold;
        run_if_before_deadline(&cancelled_check, &aborted_check, deadline_std, work)
    });
    match run_recovery_step(deadline, &mut cancel, handle).await {
        Ok(Ok(BlockingOutcome::Done(val))) => Ok(val),
        Ok(Ok(BlockingOutcome::Cancelled)) => Err("shutdown signal received during release recovery".into()),
        Ok(Ok(BlockingOutcome::TimedOut)) => Err("release startup recovery timed out".into()),
        Ok(Err(e)) => Err(format!("filesystem removal task failed: {e}")),
        Err(e) => {
            aborted.store(true, Ordering::Release);
            Err(e)
        }
    }
}

async fn remove_under_lock(
    lock: &Arc<std::fs::File>,
    path: PathBuf,
    is_dir: bool,
    deadline: tokio::time::Instant,
    cancelled: &Arc<AtomicBool>,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<std::io::Result<()>, String> {
    run_blocking_under_lock(lock, deadline, cancelled, cancel, move || {
        if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
    })
    .await
}

async fn backend_still_present(db: &sqlx::PgPool, pid: i32) -> Option<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND pid = $1)",
    )
    .bind(pid)
    .fetch_one(db)
    .await
    .ok()
}

async fn terminate_recovery_backend(
    db: &sqlx::PgPool,
    pid: i32,
    lock: &Arc<std::fs::File>,
    cleanup_deadline: tokio::time::Instant,
) {
    let rem = cleanup_deadline.saturating_duration_since(tokio::time::Instant::now());
    if !rem.is_zero() {
        let term_ms = (rem * 3 / 4).as_millis().clamp(1, 1500) as i64;
        let _ = tokio::time::timeout_at(
            cleanup_deadline,
            sqlx::query("SELECT pg_terminate_backend($1, $2)")
                .bind(pid)
                .bind(term_ms)
                .execute(db),
        )
        .await;
        if matches!(
            tokio::time::timeout_at(cleanup_deadline, backend_still_present(db, pid)).await,
            Ok(Some(false))
        ) {
            return;
        }
    }
    tracing::warn!(
        pid,
        "could not confirm recovery backend termination within recovery budget; keeping staging lock reaper until exit"
    );
    // Keep the staging lock held in the reaper until PostgreSQL confirms the backend exited
    // (or the runtime exits cleanly on process shutdown).
    let db = db.clone();
    let hold = Arc::clone(lock);
    drop(tokio::spawn(async move {
        let _hold = hold;
        loop {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query("SELECT pg_terminate_backend($1, 1000::bigint)")
                    .bind(pid)
                    .execute(&db),
            )
            .await;
            if matches!(
                tokio::time::timeout(Duration::from_millis(500), backend_still_present(&db, pid)).await,
                Ok(Some(false))
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }));
}

#[allow(clippy::too_many_arguments)]
async fn run_recovery_tx<'q>(
    db: &sqlx::PgPool,
    lock: &Arc<std::fs::File>,
    work_deadline: tokio::time::Instant,
    recovery_deadline: tokio::time::Instant,
    cleanup_reserve: Duration,
    cancelled: &Arc<AtomicBool>,
    mut cancel: impl Future<Output = ()> + Unpin,
    action: &str,
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<(), String> {
    check_cancel_or_deadline(work_deadline, cancelled, &mut cancel).await?;
    let mut conn = run_recovery_step(work_deadline, &mut cancel, db.acquire())
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
    conn.close_on_drop();
    let mut backend_pid: Option<i32> = None;
    let res = async {
        let mut tx = run_recovery_step(work_deadline, &mut cancel, conn.begin())
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        let pid: i32 = run_recovery_step(
            work_deadline,
            &mut cancel,
            sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *tx),
        )
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
        backend_pid = Some(pid);
        let query_ms = work_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis()
            .clamp(1, i32::MAX as u128);
        let limits = format!(
            "SET LOCAL lock_timeout = '{query_ms}ms'; \
             SET LOCAL statement_timeout = '{query_ms}ms'; \
             SET LOCAL idle_in_transaction_session_timeout = '5s'; \
             SET LOCAL client_connection_check_interval = '1s'"
        );
        run_recovery_step(
            work_deadline,
            &mut cancel,
            sqlx::raw_sql(sqlx::AssertSqlSafe(limits)).execute(&mut *tx),
        )
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
        run_recovery_step(work_deadline, &mut cancel, query.execute(&mut *tx))
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        check_cancel_or_deadline(work_deadline, cancelled, &mut cancel).await?;
        let remaining = recovery_deadline.saturating_duration_since(tokio::time::Instant::now());
        let commit_budget = (remaining / 2).min(cleanup_reserve / 2);
        if commit_budget.is_zero() {
            return Err("release startup recovery timed out".into());
        }
        tokio::time::timeout(commit_budget, tx.commit())
            .await
            .map_err(|_| "release startup recovery timed out".to_owned())?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        Ok::<(), String>(())
    }
    .await;
    if res.is_err() {
        let cleanup_deadline = recovery_deadline.min(tokio::time::Instant::now() + cleanup_reserve);
        let close_budget = cleanup_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(200));
        if !close_budget.is_zero() {
            let _ = tokio::time::timeout(close_budget, conn.close()).await;
        }
        if let Some(pid) = backend_pid {
            terminate_recovery_backend(db, pid, lock, cleanup_deadline).await;
        }
        return res;
    }
    tokio::select! {
        biased;
        () = &mut cancel => Err("shutdown signal received during release recovery".into()),
        () = std::future::ready(()) => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn claim_interrupted_uploads(
    db: &sqlx::PgPool,
    lock: &Arc<std::fs::File>,
    stale_ids: &[uuid::Uuid],
    work_deadline: tokio::time::Instant,
    recovery_deadline: tokio::time::Instant,
    cleanup_reserve: Duration,
    cancelled: &Arc<AtomicBool>,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        lock,
        work_deadline,
        recovery_deadline,
        cleanup_reserve,
        cancelled,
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

#[allow(clippy::too_many_arguments)]
async fn close_interrupted_upload(
    db: &sqlx::PgPool,
    lock: &Arc<std::fs::File>,
    upload_id: uuid::Uuid,
    work_deadline: tokio::time::Instant,
    recovery_deadline: tokio::time::Instant,
    cleanup_reserve: Duration,
    cancelled: &Arc<AtomicBool>,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        lock,
        work_deadline,
        recovery_deadline,
        cleanup_reserve,
        cancelled,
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
pub(crate) async fn clear_interrupted_uploads(
    kernel: &Kernel,
    cancelled: &Arc<AtomicBool>,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    let dir = &kernel.config.staging_dir;
    let grace = Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let initial_deadline = tokio::time::Instant::now() + grace;
    check_cancel_or_deadline(initial_deadline, cancelled, &mut cancel).await?;
    let lock = acquire_staging_lock(dir, &mut cancel).await?;
    let recovery_deadline = tokio::time::Instant::now() + grace;
    let cleanup_reserve = (grace / 4).min(Duration::from_secs(3));
    let work_deadline = recovery_deadline
        .checked_sub(cleanup_reserve)
        .unwrap_or(recovery_deadline);
    check_cancel_or_deadline(work_deadline, cancelled, &mut cancel).await?;
    let mut entries = run_recovery_step(work_deadline, &mut cancel, tokio::fs::read_dir(dir))
        .await?
        .map_err(|e| e.to_string())?;
    while let Some(e) = run_recovery_step(work_deadline, &mut cancel, entries.next_entry())
        .await?
        .map_err(|e| e.to_string())?
    {
        if e.file_name() == stage::INTAKE_LOCK_FILE {
            continue;
        }
        let p = e.path();
        let is_dir = run_recovery_step(work_deadline, &mut cancel, e.file_type())
            .await?
            .map(|t| t.is_dir())
            .unwrap_or(false);
        remove_under_lock(&lock, p.clone(), is_dir, work_deadline, cancelled, &mut cancel)
            .await?
            .map_err(|err| format!("cannot clear staging entry {}: {err}", p.display()))?;
    }
    // Commit the claim before deleting any artifact files: `reason IS NOT NULL` permanently
    // blocks a delayed `stage.rs` validation (`WHERE state = 'staged' AND reason IS NULL`),
    // while keeping `state = 'staged'` still holds `releases_app_release` so no new upload can
    // reuse `(app_id, release_id)` until directory removal succeeds and the row becomes
    // `rejected`. A crash or I/O error mid-cleanup leaves the row claimed for the next startup
    // to retry.
    check_cancel_or_deadline(work_deadline, cancelled, &mut cancel).await?;
    let stale_ids: Vec<uuid::Uuid> = run_recovery_step(
        work_deadline,
        &mut cancel,
        sqlx::query_scalar(
            "SELECT upload_id FROM releases WHERE state = 'staged' AND reason IS NULL ORDER BY upload_id",
        )
        .fetch_all(&kernel.db),
    )
    .await?
    .map_err(|e| format!("cannot list interrupted uploads to claim: {e}"))?;
    if !stale_ids.is_empty() {
        claim_interrupted_uploads(
            &kernel.db,
            &lock,
            &stale_ids,
            work_deadline,
            recovery_deadline,
            cleanup_reserve,
            cancelled,
            &mut cancel,
        )
        .await?;
    }
    check_cancel_or_deadline(work_deadline, cancelled, &mut cancel).await?;
    let claimed: Vec<(uuid::Uuid, String, Option<String>)> = run_recovery_step(
        work_deadline,
        &mut cancel,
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
            match remove_under_lock(&lock, target.clone(), true, work_deadline, cancelled, &mut cancel)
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
        close_interrupted_upload(
            &kernel.db,
            &lock,
            upload_id,
            work_deadline,
            recovery_deadline,
            cleanup_reserve,
            cancelled,
            &mut cancel,
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
