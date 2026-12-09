//! Release startup directory initialization and interrupted-upload reconciliation, bounded to
//! shutdown grace so neither filesystem I/O nor PostgreSQL locks outlive startup or drop the
//! staging lock early.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use kernel::Kernel;
use sqlx::Acquire;

use crate::{db, stage};

const INTERRUPTED_REASON: &str = "upload interrupted by a restart";

pub(crate) async fn ensure_dirs(
    dirs: &[&Path],
    grace: Duration,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + grace;
    for dir in dirs {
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

async fn run_blocking_under_lock<T, F>(
    lock: &Arc<std::fs::File>,
    deadline: tokio::time::Instant,
    cancel: impl Future<Output = ()> + Unpin,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // Hold the staging lock inside the blocking closure until removal finishes or the process
    // exits, so a cancelled delete can never drop the flock while still modifying files.
    let hold = Arc::clone(lock);
    let handle = tokio::task::spawn_blocking(move || {
        let _hold = hold;
        work()
    });
    run_recovery_step(deadline, cancel, handle)
        .await?
        .map_err(|e| format!("filesystem removal task failed: {e}"))
}

async fn remove_under_lock(
    lock: &Arc<std::fs::File>,
    path: PathBuf,
    is_dir: bool,
    deadline: tokio::time::Instant,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<std::io::Result<()>, String> {
    run_blocking_under_lock(lock, deadline, cancel, move || {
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

async fn terminate_recovery_backend(db: &sqlx::PgPool, pid: i32, lock: &Arc<std::fs::File>) {
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("SELECT pg_terminate_backend($1, 1500::bigint)")
            .bind(pid)
            .execute(db),
    )
    .await;
    if matches!(
        tokio::time::timeout(Duration::from_millis(500), backend_still_present(db, pid)).await,
        Ok(Some(false))
    ) {
        return;
    }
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

async fn run_recovery_tx<'q>(
    db: &sqlx::PgPool,
    lock: &Arc<std::fs::File>,
    deadline: tokio::time::Instant,
    mut cancel: impl Future<Output = ()> + Unpin,
    action: &str,
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<(), String> {
    let mut conn = run_recovery_step(deadline, &mut cancel, db.acquire())
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
    conn.close_on_drop();
    let mut backend_pid: Option<i32> = None;
    let res = async {
        let mut tx = run_recovery_step(deadline, &mut cancel, conn.begin())
            .await?
            .map_err(|e| format!("cannot {action}: {e}"))?;
        let pid: i32 = run_recovery_step(
            deadline,
            &mut cancel,
            sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *tx),
        )
        .await?
        .map_err(|e| format!("cannot {action}: {e}"))?;
        backend_pid = Some(pid);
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
        tokio::select! {
            biased;
            () = &mut cancel => return Err("shutdown signal received during release recovery".into()),
            () = std::future::ready(()) => {}
        }
        let commit_budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_secs(5));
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
        let _ = tokio::time::timeout(Duration::from_millis(200), conn.close()).await;
        if let Some(pid) = backend_pid {
            terminate_recovery_backend(db, pid, lock).await;
        }
        return res;
    }
    tokio::select! {
        biased;
        () = &mut cancel => Err("shutdown signal received during release recovery".into()),
        () = std::future::ready(()) => Ok(()),
    }
}

async fn claim_interrupted_uploads(
    db: &sqlx::PgPool,
    lock: &Arc<std::fs::File>,
    stale_ids: &[uuid::Uuid],
    deadline: tokio::time::Instant,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        lock,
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
    lock: &Arc<std::fs::File>,
    upload_id: uuid::Uuid,
    deadline: tokio::time::Instant,
    cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    run_recovery_tx(
        db,
        lock,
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
pub(crate) async fn clear_interrupted_uploads(
    kernel: &Kernel,
    mut cancel: impl Future<Output = ()> + Unpin,
) -> Result<(), String> {
    let dir = &kernel.config.staging_dir;
    let lock = acquire_staging_lock(dir, &mut cancel).await?;
    let recovery_deadline =
        tokio::time::Instant::now() + Duration::from_secs(kernel.config.limits.shutdown_grace_secs);
    let mut entries = run_recovery_step(recovery_deadline, &mut cancel, tokio::fs::read_dir(dir))
        .await?
        .map_err(|e| e.to_string())?;
    while let Some(e) = run_recovery_step(recovery_deadline, &mut cancel, entries.next_entry())
        .await?
        .map_err(|e| e.to_string())?
    {
        if e.file_name() == stage::INTAKE_LOCK_FILE {
            continue;
        }
        let p = e.path();
        let is_dir = run_recovery_step(recovery_deadline, &mut cancel, e.file_type())
            .await?
            .map(|t| t.is_dir())
            .unwrap_or(false);
        remove_under_lock(&lock, p.clone(), is_dir, recovery_deadline, &mut cancel)
            .await?
            .map_err(|err| format!("cannot clear staging entry {}: {err}", p.display()))?;
    }
    // Commit the claim before deleting any artifact files: `reason IS NOT NULL` permanently
    // blocks a delayed `stage.rs` validation (`WHERE state = 'staged' AND reason IS NULL`),
    // while keeping `state = 'staged'` still holds `releases_app_release` so no new upload can
    // reuse `(app_id, release_id)` until directory removal succeeds and the row becomes
    // `rejected`. A crash or I/O error mid-cleanup leaves the row claimed for the next startup
    // to retry.
    let stale_ids: Vec<uuid::Uuid> = run_recovery_step(
        recovery_deadline,
        &mut cancel,
        sqlx::query_scalar(
            "SELECT upload_id FROM releases WHERE state = 'staged' AND reason IS NULL ORDER BY upload_id",
        )
        .fetch_all(&kernel.db),
    )
    .await?
    .map_err(|e| format!("cannot list interrupted uploads to claim: {e}"))?;
    if !stale_ids.is_empty() {
        claim_interrupted_uploads(&kernel.db, &lock, &stale_ids, recovery_deadline, &mut cancel).await?;
    }
    let claimed: Vec<(uuid::Uuid, String, Option<String>)> = run_recovery_step(
        recovery_deadline,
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
            match remove_under_lock(&lock, target.clone(), true, recovery_deadline, &mut cancel).await? {
                Ok(()) => tracing::warn!(
                    app,
                    release,
                    "removed the files of an upload interrupted by a restart"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot remove {}: {e}", target.display())),
            }
        }
        close_interrupted_upload(&kernel.db, &lock, upload_id, recovery_deadline, &mut cancel).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    #[tokio::test]
    async fn ensure_dirs_honors_pretriggered_cancel() {
        let root = std::env::temp_dir().join(format!(
            "mw-releases-ensure-dirs-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let child = root.join("nested");
        let cancel = tokio::sync::Notify::new();
        let waiter = cancel.notified();
        tokio::pin!(waiter);
        cancel.notify_one();

        let err = super::ensure_dirs(&[&child], Duration::from_secs(5), waiter)
            .await
            .expect_err("pretriggered cancel stops directory setup");
        assert!(err.contains("shutdown"), "{err}");
        assert!(!child.exists());
    }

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
        let cancel = Arc::new(tokio::sync::Notify::new());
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
    async fn run_blocking_under_lock_keeps_staging_lock_until_task_finishes() {
        let dir = std::env::temp_dir().join(format!(
            "mw-releases-blocking-lock-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create staging dir");
        let lock = Arc::new(
            super::stage::lock_staging(&dir, false)
                .expect("lock staging")
                .expect("acquire staging lock"),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let notify = cancel.clone();
        let trigger = tokio::spawn(async move {
            let _ = started_rx.await;
            notify.notify_one();
        });
        let waiter = cancel.notified();
        tokio::pin!(waiter);
        let err = super::run_blocking_under_lock(
            &lock,
            tokio::time::Instant::now() + Duration::from_secs(10),
            waiter,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
        )
        .await
        .expect_err("cancel returns promptly");
        assert!(err.contains("shutdown"), "{err}");
        let _ = trigger.await;
        drop(lock);

        assert!(
            super::stage::lock_staging(&dir, false)
                .expect("contend check while task active")
                .is_none(),
            "staging lock must stay held while in-flight blocking task runs"
        );

        let _ = release_tx.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(reacquired) = super::stage::lock_staging(&dir, false).expect("post-task lock check") {
                drop(reacquired);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "staging lock never released after blocking task exited"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_recovery_step_expires_on_deadline() {
        let err = super::run_recovery_step(
            tokio::time::Instant::now() + Duration::from_millis(20),
            std::future::pending(),
            std::future::pending::<Result<(), &str>>(),
        )
        .await
        .expect_err("deadline stops stalled recovery step");
        assert!(err.contains("timed out"), "{err}");
    }
}
