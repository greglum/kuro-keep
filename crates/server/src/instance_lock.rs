//! One serving process per control database, including startup recovery and shutdown.

use std::{future::Future, time::Duration};

use sqlx::{Connection, PgConnection, PgPool};

const LOCK_NAMESPACE: i32 = 0x4b55_524f; // KURO
const LOCK_ID: i32 = 0x4b45_4550; // KEEP
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Keep the advisory lock on a standalone session for the entire serving lifecycle. If
/// ownership cannot be confirmed, return immediately so the process exits without running
/// shutdown reconciliation for a database another process may now own.
pub(crate) async fn run(
    db: &PgPool,
    service: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let mut conn = tokio::time::timeout(
        CONNECT_TIMEOUT,
        PgConnection::connect_with(db.connect_options().as_ref()),
    )
    .await
    .map_err(|_| "timed out connecting the serve lock session")?
    .map_err(|e| format!("cannot connect the serve lock session: {e}"))?;
    let acquired = tokio::time::timeout(
        QUERY_TIMEOUT,
        sqlx::query_scalar::<_, bool>("SELECT pg_catalog.pg_try_advisory_lock($1, $2)")
            .bind(LOCK_NAMESPACE)
            .bind(LOCK_ID)
            .fetch_one(&mut conn),
    )
    .await
    .map_err(|_| "timed out acquiring the serve lock")?
    .map_err(|e| format!("cannot acquire the serve lock: {e}"))?;
    if !acquired {
        return Err("another kurokeep serve holds the lock for this control database".into());
    }

    tokio::select! {
        biased;
        error = watch(&mut conn) => Err(error),
        result = service => result,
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
            .bind(LOCK_ID)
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
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::future::pending;

    use super::*;

    #[tokio::test]
    async fn a_second_serve_is_refused_and_lock_loss_ends_the_owner() {
        let base = std::env::var("MW_TEST_DATABASE_BASE")
            .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/".into());
        let url = format!("{base}mw_server_instance_lock");
        kernel::test_db::create_database(&url, false).await;
        let db = PgPool::connect(&url).await.unwrap();

        let (started, start) = tokio::sync::oneshot::channel();
        let owner_db = db.clone();
        let owner = tokio::spawn(async move {
            run(&owner_db, async {
                started.send(()).unwrap();
                pending().await
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();

        let second = run(&db, async { panic!("second serve entered recovery") }).await;
        assert!(second.unwrap_err().contains("another kurokeep serve"));

        let stopped = sqlx::query_scalar::<_, bool>(
            "SELECT pg_catalog.pg_terminate_backend(pid, 5000)
             FROM pg_catalog.pg_locks
             WHERE database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())
               AND locktype = 'advisory' AND classid = $1::int::oid AND objid = $2::int::oid
               AND objsubid = 2 AND mode = 'ExclusiveLock' AND granted",
        )
        .bind(LOCK_NAMESPACE)
        .bind(LOCK_ID)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(stopped);
        let err = tokio::time::timeout(Duration::from_secs(5), owner)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.contains("serve lock"), "{err}");
        assert_eq!(run(&db, async { Ok(()) }).await, Ok(()));
    }
}
