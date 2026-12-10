//! One serving process per control database, including startup recovery and shutdown.

use std::{future::Future, time::Duration};

use kernel::serve_fence::{
    LOCK_NAMESPACE, OWNER_LOCK_ID, acquire_owner_lock, wait_for_previous_owner_writes,
};
use sqlx::{Connection, PgConnection, PgPool};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_LOSS_CLEANUP_TIMEOUT: Duration = Duration::from_secs(6);
const SERVING_LOCK_LOSS_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const HANDOFF_BARRIER_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
async fn run(db: &PgPool, service: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    run_with_startup(db, None, None, service).await
}

/// Keep the advisory lock on a standalone session for the entire serving lifecycle. If
/// ownership cannot be confirmed, trigger shutdown and await bounded service cleanup so any
/// in-flight recovery finishes rollback and lock release before the process exits. Bounds lock
/// setup to `startup_deadline` and returns cleanly if `shutdown` resolves before acquiring it.
pub(crate) async fn run_with_startup(
    db: &PgPool,
    startup_deadline: Option<tokio::time::Instant>,
    shutdown: Option<&crate::shutdown::Shutdown>,
    service: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let cancel = async {
        match shutdown {
            Some(s) => s.wait().await,
            None => std::future::pending().await,
        }
    };
    let budget = |cap: Duration| -> Result<Duration, String> {
        match startup_deadline {
            None => Ok(cap),
            Some(deadline) => {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    Err("startup budget elapsed before acquiring the serve lock".into())
                } else {
                    Ok(cap.min(left))
                }
            }
        }
    };
    tokio::pin!(cancel);
    let connect_budget = budget(CONNECT_TIMEOUT)?;
    let options = db.connect_options();
    let connect_res = tokio::select! {
        biased;
        () = &mut cancel => return Ok(()),
        res = tokio::time::timeout(
            connect_budget,
            PgConnection::connect_with(options.as_ref()),
        ) => res,
    };
    let mut conn = connect_res
        .map_err(|_| "timed out connecting the serve lock session")?
        .map_err(|e| format!("cannot connect the serve lock session: {e}"))?;
    let query_budget = budget(QUERY_TIMEOUT)?;
    let lock_res = tokio::select! {
        biased;
        () = &mut cancel => return Ok(()),
        res = tokio::time::timeout(query_budget, acquire_owner_lock(&mut conn)) => res,
    };
    let fence = lock_res
        .map_err(|_| "timed out acquiring the serve lock")?
        .map_err(|e| format!("cannot acquire the serve lock: {e}"))?
        .ok_or_else(|| "another kurokeep serve holds the lock for this control database".to_owned())?;
    let barrier_budget = budget(HANDOFF_BARRIER_TIMEOUT)?;
    let barrier_res = tokio::select! {
        biased;
        () = &mut cancel => return Ok(()),
        res = tokio::time::timeout(
            barrier_budget,
            wait_for_previous_owner_writes(&mut conn, fence, barrier_budget),
        ) => res,
    };
    barrier_res
        .map_err(|_| "timed out waiting for previous serve writes to finish")?
        .map_err(|e| format!("cannot drain previous serve writes: {e}"))?;
    if let Some(s) = shutdown {
        s.set_serve_fence(fence);
    }

    tokio::pin!(service);
    tokio::select! {
        biased;
        error = watch(&mut conn) => {
            if let Some(s) = shutdown {
                s.trigger_lock_loss();
                let cleanup_limit = if s.is_serving() {
                    SERVING_LOCK_LOSS_CLEANUP_TIMEOUT
                } else {
                    LOCK_LOSS_CLEANUP_TIMEOUT
                };
                let _ = tokio::time::timeout(cleanup_limit, &mut service).await;
            }
            Err(error)
        }
        result = &mut service => result,
    }
}

async fn watch(conn: &mut PgConnection) -> String {
    let mut tick = tokio::time::interval(CHECK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let held = tokio::time::timeout(
            QUERY_TIMEOUT,
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_locks
                    WHERE locktype = 'advisory' AND pid = pg_catalog.pg_backend_pid()
                      AND classid = $1::int::oid AND objid = $2::int::oid AND objsubid = 2
                      AND mode = 'ExclusiveLock' AND granted
                )",
            )
            .bind(LOCK_NAMESPACE)
            .bind(OWNER_LOCK_ID)
            .fetch_one(&mut *conn),
        )
        .await;
        match held {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return "lost the serve lock for the control database".into(),
            Ok(Err(e)) => return format!("cannot confirm the serve lock: {e}"),
            Err(_) => return "timed out checking the serve lock".into(),
        }
    }
}

#[cfg(test)]
#[path = "instance_lock_tests.rs"]
mod tests;
