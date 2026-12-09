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
                if !s.is_serving() {
                    let _ = tokio::time::timeout(LOCK_LOSS_CLEANUP_TIMEOUT, &mut service).await;
                }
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
        .bind(OWNER_LOCK_ID)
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

    #[tokio::test]
    async fn run_with_startup_respects_expired_deadline_and_pre_cancel() {
        let lazy = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap();
        let started = std::time::Instant::now();
        let err = run_with_startup(&lazy, Some(expired), None, async {
            panic!("service should not run when deadline expired");
        })
        .await
        .unwrap_err();
        assert!(err.contains("startup budget elapsed"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));

        let future_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let started = std::time::Instant::now();
        let (tx, rx) = tokio::sync::watch::channel(true);
        let pre_cancelled = crate::shutdown::Shutdown::from_receiver(rx);
        let cancelled = run_with_startup(&lazy, Some(future_deadline), Some(&pre_cancelled), async {
            panic!("service should not run when cancelled");
        })
        .await;
        drop(tx);
        assert_eq!(cancelled, Ok(()));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn lock_loss_triggers_shutdown_so_service_cleans_up_before_exit() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let base = std::env::var("MW_TEST_DATABASE_BASE")
            .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/".into());
        let url = format!("{base}mw_server_instance_lock_loss");
        kernel::test_db::create_database(&url, false).await;
        let db = PgPool::connect(&url).await.unwrap();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_flag = Arc::clone(&cleaned_up);
        let shutdown = crate::shutdown::Shutdown::manual();
        let owner_shutdown = shutdown.clone();
        let service_shutdown = owner_shutdown.clone();
        let owner_db = db.clone();
        let owner = tokio::spawn(async move {
            run_with_startup(&owner_db, None, Some(&owner_shutdown), async move {
                started_tx.send(()).unwrap();
                service_shutdown.wait().await;
                tokio::time::sleep(Duration::from_millis(2200)).await;
                cleaned_flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();

        let stopped = sqlx::query_scalar::<_, bool>(
            "SELECT pg_catalog.pg_terminate_backend(pid, 5000)
             FROM pg_catalog.pg_locks
             WHERE database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())
               AND locktype = 'advisory' AND classid = $1::int::oid AND objid = $2::int::oid
               AND objsubid = 2 AND mode = 'ExclusiveLock' AND granted",
        )
        .bind(LOCK_NAMESPACE)
        .bind(OWNER_LOCK_ID)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(stopped);

        let err = tokio::time::timeout(Duration::from_secs(10), owner)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.contains("serve lock"), "{err}");
        assert!(
            cleaned_up.load(Ordering::SeqCst),
            "service should observe shutdown and complete bounded cleanup before returning"
        );
    }

    #[tokio::test]
    async fn lock_loss_while_serving_drops_service_immediately_without_waiting() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let base = std::env::var("MW_TEST_DATABASE_BASE")
            .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/".into());
        let url = format!("{base}mw_server_instance_lock_serving_loss");
        kernel::test_db::create_database(&url, false).await;
        let db = PgPool::connect(&url).await.unwrap();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_flag = Arc::clone(&cleaned_up);
        let shutdown = crate::shutdown::Shutdown::manual();
        shutdown.mark_serving();
        let owner_shutdown = shutdown.clone();
        let service_shutdown = owner_shutdown.clone();
        let owner_db = db.clone();
        let owner = tokio::spawn(async move {
            run_with_startup(&owner_db, None, Some(&owner_shutdown), async move {
                started_tx.send(()).unwrap();
                service_shutdown.wait().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
                cleaned_flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();

        let stopped = sqlx::query_scalar::<_, bool>(
            "SELECT pg_catalog.pg_terminate_backend(pid, 5000)
             FROM pg_catalog.pg_locks
             WHERE database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())
               AND locktype = 'advisory' AND classid = $1::int::oid AND objid = $2::int::oid
               AND objsubid = 2 AND mode = 'ExclusiveLock' AND granted",
        )
        .bind(LOCK_NAMESPACE)
        .bind(OWNER_LOCK_ID)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(stopped);

        let err = tokio::time::timeout(Duration::from_secs(4), owner)
            .await
            .expect("lock loss while serving should exit immediately without 6s cleanup wait")
            .unwrap()
            .unwrap_err();
        assert!(err.contains("serve lock"), "{err}");
        assert!(
            !cleaned_up.load(Ordering::SeqCst),
            "serving process should drop service future immediately when lock is lost"
        );
    }

    #[tokio::test]
    async fn in_flight_paid_operation_shutdown_serializes_with_replacement_owner() {
        let base = std::env::var("MW_TEST_DATABASE_BASE")
            .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/".into());
        let url = format!("{base}mw_server_handoff_barrier");
        kernel::test_db::create_database(&url, false).await;
        let db = PgPool::connect(&url).await.unwrap();
        kernel::MIGRATOR.run(&db).await.unwrap();

        let (_, res_handle) = resources::init(crate::tests::kernel_on(&db)).await.unwrap();
        let (_, res_handle_stale) = resources::init(crate::tests::kernel_on(&db)).await.unwrap();

        async fn seed_reserved_op(db: &PgPool) -> String {
            sqlx::query_scalar(
                "WITH req AS (
                    INSERT INTO resource_requests
                        (id, app_id, principal_id, resource_id, operation, outcome)
                    VALUES (gen_random_uuid(), 'app', gen_random_uuid(), 'res', 'model.generate', 'started')
                    RETURNING id, principal_id
                ), op AS (
                    INSERT INTO paid_operations
                        (request_id, app_id, principal_id, resource_id, resource_revision, operation, period, state, est_tokens)
                    SELECT id, 'app', principal_id, 'res', 1, 'model.generate', CURRENT_DATE, 'reserved', 10
                    FROM req
                    RETURNING request_id::text
                )
                SELECT request_id FROM op",
            )
            .fetch_one(db)
            .await
            .unwrap()
        }

        let op_old = seed_reserved_op(&db).await;
        let mut blocker = db.begin().await.unwrap();
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        sqlx::query("SELECT 1 FROM paid_operations WHERE request_id = $1::uuid FOR UPDATE")
            .bind(&op_old)
            .fetch_one(&mut *blocker)
            .await
            .unwrap();

        let mut conn_a = PgConnection::connect(&url).await.unwrap();
        let fence_a = acquire_owner_lock(&mut conn_a).await.unwrap().unwrap();
        let old_shutdown = tokio::spawn(async move {
            res_handle
                .shutdown_fenced(Duration::from_secs(5), Some(fence_a))
                .await;
        });

        let block_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database()
                        AND $1 = ANY(pg_blocking_pids(pid))
                        AND query LIKE '%UPDATE paid_operations%'
                 )",
            )
            .bind(blocker_pid)
            .fetch_one(&db)
            .await
            .unwrap();
            if blocked {
                break;
            }
            assert!(
                tokio::time::Instant::now() < block_deadline,
                "fenced shutdown update never blocked on paid_operations row lock"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        conn_a.close().await.unwrap();

        let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let shutdown_b = crate::shutdown::Shutdown::manual();
        let owner_shutdown_b = shutdown_b.clone();
        let db_b = db.clone();
        let owner_b = tokio::spawn(async move {
            run_with_startup(&db_b, None, Some(&owner_shutdown_b), async move {
                entered_tx.send(()).unwrap();
                release_rx.await.unwrap();
                Ok(())
            })
            .await
        });

        let barrier_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database()
                        AND wait_event_type = 'Lock'
                        AND query LIKE '%pg_advisory_xact_lock%'
                 )",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(
                tokio::time::Instant::now() < barrier_deadline,
                "replacement owner never blocked on handoff barrier"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            entered_rx.try_recv().is_err(),
            "replacement owner entered service before in-flight shutdown write committed"
        );

        blocker.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), old_shutdown)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut entered_rx)
            .await
            .unwrap()
            .unwrap();

        let state_old: String =
            sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1::uuid")
                .bind(&op_old)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(state_old, "unresolved");

        let op_new = seed_reserved_op(&db).await;
        res_handle_stale
            .shutdown_fenced(Duration::from_secs(5), Some(fence_a))
            .await;
        let state_new: String =
            sqlx::query_scalar("SELECT state FROM paid_operations WHERE request_id = $1::uuid")
                .bind(&op_new)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            state_new, "reserved",
            "stale owner fence must not modify replacement owner's paid operations"
        );

        let _ = release_tx.send(());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), owner_b)
                .await
                .unwrap()
                .unwrap(),
            Ok(())
        );
    }
}
