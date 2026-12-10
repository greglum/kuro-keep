//! Streaming public egress accounting against PostgreSQL (MW_TEST_DATABASE_URL):
//! aborted responses refund reserved `in_flight` bytes, partial reads commit only yielded bytes,
//! and concurrent `in_flight` reservations still cap parallel transfer bursts.

use axum::http::StatusCode;
use http_body_util::BodyExt;

use crate::support::{Env, app_host, env_with, release, unique};

const BLOB_BYTES: usize = 100 * 1024;

fn payload() -> Vec<u8> {
    (0..BLOB_BYTES).map(|i| (i % 251) as u8).collect()
}

async fn setup(budget: u64) -> (Env, String, String) {
    let app = unique("eg");
    let e = env_with(&[(&app, "public")], |l| {
        l.upload_unpacked_bytes = 512 * 1024;
        l.public_egress_budget_bytes = budget;
    })
    .await;
    let blob = payload();
    let archive = release(&app, "r1", &[("index.html", b"hi"), ("media/blob.bin", &blob)]);
    assert_eq!(e.upload(&app, archive).await.status, StatusCode::CREATED);
    assert_eq!(e.activate(&app, "r1", 0).await.status, StatusCode::OK);
    let host = app_host(&app);
    (e, app, host)
}

async fn persisted_bytes(e: &Env, app: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1")
        .bind(app)
        .fetch_optional(&e.kernel.db)
        .await
        .expect("query public_egress")
}

#[tokio::test]
async fn aborted_gets_refund_in_flight_and_do_not_persist_egress() {
    let (e, app, host) = setup(150 * 1024).await;
    for _ in 0..5 {
        let resp = e.send_raw("GET", &host, "/media/blob.bin", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        drop(resp);
    }
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, None);

    let full = e.get(&host, "/media/blob.bin").await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.len(), BLOB_BYTES);
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(BLOB_BYTES as i64));
}

#[tokio::test]
async fn partial_stream_read_accounts_only_for_yielded_bytes() {
    let (e, app, host) = setup(150 * 1024).await;
    let resp = e.send_raw("GET", &host, "/media/blob.bin", &[]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let frame = body.frame().await.expect("first frame").expect("frame ok");
    let chunk = frame.into_data().expect("data chunk");
    assert_eq!(chunk.len(), 64 * 1024);
    drop(body);

    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(64 * 1024));

    // Remaining budget is 86 KiB: a full 100 KiB GET fails closed, while an exact 86 KiB range fits.
    let too_big = e.get(&host, "/media/blob.bin").await;
    assert_eq!(too_big.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(too_big.json()["error"]["code"], "egress_budget_exhausted");

    let end = (86 * 1024) - 1;
    let range = format!("bytes=0-{end}");
    let exact = e
        .send("GET", &host, "/media/blob.bin", &[("range", &range)], vec![])
        .await;
    assert_eq!(exact.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(exact.body.len(), 86 * 1024);
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(150 * 1024));
}

#[tokio::test]
async fn concurrent_in_flight_cap_blocks_excess_until_stream_drops() {
    let (e, _app, host) = setup(150 * 1024).await;
    let held = e.send_raw("GET", &host, "/media/blob.bin", &[]).await;
    assert_eq!(held.status(), StatusCode::OK);

    let blocked = e.get(&host, "/media/blob.bin").await;
    assert_eq!(blocked.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(blocked.json()["error"]["code"], "egress_budget_exhausted");

    drop(held);
    let resumed = e.get(&host, "/media/blob.bin").await;
    assert_eq!(resumed.status, StatusCode::OK);
    assert_eq!(resumed.body.len(), BLOB_BYTES);
}

#[tokio::test]
async fn completed_streams_persist_and_enforce_monthly_budget() {
    let (e, app, host) = setup(200 * 1024).await;
    for _ in 0..2 {
        let ok = e.get(&host, "/media/blob.bin").await;
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(ok.body.len(), BLOB_BYTES);
    }
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some((2 * BLOB_BYTES) as i64));

    let spent = e.get(&host, "/media/blob.bin").await;
    assert_eq!(spent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(spent.json()["error"]["code"], "egress_budget_exhausted");
}

#[tokio::test]
async fn fenced_flush_skips_upsert_after_advisory_lock_is_lost() {
    use sqlx::{Connection, PgConnection};

    let (e, app, host) = setup(150 * 1024).await;
    let first = e.get(&host, "/media/blob.bin").await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.body.len(), BLOB_BYTES);

    let mut lock_conn = PgConnection::connect_with(e.kernel.db.connect_options().as_ref())
        .await
        .expect("connect lock conn");
    let fence = kernel::serve_fence::acquire_owner_lock_with_keys(&mut lock_conn, 0x5445_5354, 1, 2)
        .await
        .expect("acquire advisory lock")
        .expect("advisory lock held");

    e.handle.flush_fenced(Some(fence)).await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(BLOB_BYTES as i64));

    let second = e
        .send(
            "GET",
            &host,
            "/media/blob.bin",
            &[("range", "bytes=0-1023")],
            vec![],
        )
        .await;
    assert_eq!(second.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(second.body.len(), 1024);

    let unlocked: bool = sqlx::query_scalar("SELECT pg_catalog.pg_advisory_unlock($1, $2)")
        .bind(fence.namespace)
        .bind(fence.owner_lock_id)
        .fetch_one(&mut lock_conn)
        .await
        .expect("unlock advisory lock");
    assert!(unlocked);

    e.handle.flush_fenced(Some(fence)).await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(BLOB_BYTES as i64));

    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some((BLOB_BYTES + 1024) as i64));
    lock_conn.close().await.expect("close lock conn");
}

#[tokio::test]
async fn in_flight_fenced_egress_flush_commits_before_handoff_barrier_releases() {
    use std::time::Duration;

    use sqlx::{Connection, PgConnection};

    let (e, app, host) = setup(200 * 1024).await;
    let first = e.get(&host, "/media/blob.bin").await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.body.len(), BLOB_BYTES);
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app).await, Some(BLOB_BYTES as i64));

    let second = e
        .send(
            "GET",
            &host,
            "/media/blob.bin",
            &[("range", "bytes=0-4095")],
            vec![],
        )
        .await;
    assert_eq!(second.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(second.body.len(), 4096);

    let mut conn_a = PgConnection::connect_with(e.kernel.db.connect_options().as_ref())
        .await
        .expect("connect conn_a");
    let fence_a = kernel::serve_fence::acquire_owner_lock_with_keys(&mut conn_a, 0x5445_5354, 3, 4)
        .await
        .expect("acquire owner A lock")
        .expect("owner A lock held");

    let mut blocker = e.kernel.db.begin().await.expect("begin blocker tx");
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .expect("blocker pid");
    sqlx::query("SELECT 1 FROM public_egress WHERE app_id = $1 FOR UPDATE")
        .bind(&app)
        .fetch_one(&mut *blocker)
        .await
        .expect("lock public_egress row");

    let h_old = e.handle.clone();
    let old_flush = tokio::spawn(async move { h_old.flush_fenced(Some(fence_a)).await });

    let block_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND $1 = ANY(pg_blocking_pids(pid))
                    AND query LIKE '%INSERT INTO public_egress%'
             )",
        )
        .bind(blocker_pid)
        .fetch_one(&e.kernel.db)
        .await
        .expect("poll blocked egress flush");
        if blocked {
            break;
        }
        assert!(
            tokio::time::Instant::now() < block_deadline,
            "fenced egress flush never blocked on public_egress row lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let unlocked_a: bool = sqlx::query_scalar("SELECT pg_catalog.pg_advisory_unlock($1, $2)")
        .bind(fence_a.namespace)
        .bind(fence_a.owner_lock_id)
        .fetch_one(&mut conn_a)
        .await
        .expect("unlock owner A advisory lock");
    assert!(unlocked_a);
    conn_a.close().await.expect("close owner A lock session");

    let mut conn_b = PgConnection::connect_with(e.kernel.db.connect_options().as_ref())
        .await
        .expect("connect conn_b");
    let fence_b = kernel::serve_fence::acquire_owner_lock_with_keys(&mut conn_b, 0x5445_5354, 3, 4)
        .await
        .expect("acquire owner B lock")
        .expect("owner B lock held");
    let barrier = tokio::spawn(async move {
        let res = kernel::serve_fence::wait_for_previous_owner_writes(
            &mut conn_b,
            fence_b,
            Duration::from_secs(10),
        )
        .await;
        (res, conn_b)
    });

    let barrier_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND pid = $1
                    AND wait_event_type = 'Lock'
                    AND query LIKE '%pg_advisory_xact_lock%'
             )",
        )
        .bind(fence_b.pid)
        .fetch_one(&e.kernel.db)
        .await
        .expect("poll barrier wait");
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < barrier_deadline,
            "handoff barrier never blocked on ShareLock from in-flight flush"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !barrier.is_finished(),
        "handoff barrier must wait while prior owner flush holds ShareLock"
    );

    blocker.commit().await.expect("commit blocker tx");
    tokio::time::timeout(Duration::from_secs(5), old_flush)
        .await
        .expect("old flush finishes after blocker commit")
        .expect("old flush joined");
    let (barrier_res, conn_b) = tokio::time::timeout(Duration::from_secs(5), barrier)
        .await
        .expect("barrier finishes after old flush commits")
        .expect("barrier joined");
    barrier_res.expect("barrier succeeded");

    assert_eq!(persisted_bytes(&e, &app).await, Some((BLOB_BYTES + 4096) as i64));

    let third = e
        .send(
            "GET",
            &host,
            "/media/blob.bin",
            &[("range", "bytes=0-1023")],
            vec![],
        )
        .await;
    assert_eq!(third.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(third.body.len(), 1024);

    e.handle.flush_fenced(Some(fence_a)).await;
    assert_eq!(
        persisted_bytes(&e, &app).await,
        Some((BLOB_BYTES + 4096) as i64),
        "stale owner A fence must skip flush once owner B holds K1"
    );
    conn_b.close().await.expect("close owner B lock session");
}

#[tokio::test]
async fn handoff_barrier_stays_blocked_after_upsert_until_fenced_tx_commits() {
    use std::time::Duration;

    use sqlx::{Connection, PgConnection};
    use time::OffsetDateTime;

    let (e, app, _host) = setup(200 * 1024).await;
    let month = OffsetDateTime::now_utc().date();
    let month = month.replace_day(1).unwrap_or(month);

    let mut conn_a = PgConnection::connect_with(e.kernel.db.connect_options().as_ref())
        .await
        .expect("connect conn_a");
    let fence_a = kernel::serve_fence::acquire_owner_lock_with_keys(&mut conn_a, 0x5445_5354, 5, 6)
        .await
        .expect("acquire owner A lock")
        .expect("owner A lock held");

    let mut tx =
        kernel::serve_fence::begin_fenced_tx(&e.kernel.db, Some(fence_a), Some(Duration::from_secs(10)))
            .await
            .expect("begin fenced tx")
            .expect("owner A holds lock");
    sqlx::query(
        "INSERT INTO public_egress (app_id, month, bytes) VALUES ($1, $2, $3)
         ON CONFLICT (app_id, month) DO UPDATE
            SET bytes = GREATEST(public_egress.bytes, EXCLUDED.bytes)",
    )
    .bind(&app)
    .bind(month)
    .bind(8192_i64)
    .execute(&mut *tx)
    .await
    .expect("execute upsert before commit");

    let unlocked_a: bool = sqlx::query_scalar("SELECT pg_catalog.pg_advisory_unlock($1, $2)")
        .bind(fence_a.namespace)
        .bind(fence_a.owner_lock_id)
        .fetch_one(&mut conn_a)
        .await
        .expect("unlock owner A advisory lock");
    assert!(unlocked_a);
    conn_a.close().await.expect("close owner A lock session");

    let mut conn_b = PgConnection::connect_with(e.kernel.db.connect_options().as_ref())
        .await
        .expect("connect conn_b");
    let fence_b = kernel::serve_fence::acquire_owner_lock_with_keys(&mut conn_b, 0x5445_5354, 5, 6)
        .await
        .expect("acquire owner B lock")
        .expect("owner B lock held");
    let barrier = tokio::spawn(async move {
        let res = kernel::serve_fence::wait_for_previous_owner_writes(
            &mut conn_b,
            fence_b,
            Duration::from_secs(10),
        )
        .await;
        (res, conn_b)
    });

    let barrier_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND pid = $1
                    AND wait_event_type = 'Lock'
                    AND query LIKE '%pg_advisory_xact_lock%'
             )",
        )
        .bind(fence_b.pid)
        .fetch_one(&e.kernel.db)
        .await
        .expect("poll barrier wait after completed upsert");
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < barrier_deadline,
            "handoff barrier never blocked while uncommitted fenced tx held ShareLock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !barrier.is_finished(),
        "handoff barrier must remain blocked after upsert completes until tx commits"
    );

    tx.commit().await.expect("commit fenced tx");
    let (barrier_res, conn_b) = tokio::time::timeout(Duration::from_secs(5), barrier)
        .await
        .expect("barrier completes after fenced tx commits")
        .expect("barrier joined");
    barrier_res.expect("barrier succeeded");
    assert_eq!(persisted_bytes(&e, &app).await, Some(8192));
    conn_b.close().await.expect("close owner B lock session");
}

#[tokio::test]
async fn flush_fenced_within_does_not_starve_other_apps_when_one_row_is_locked() {
    use std::time::Duration;

    use time::OffsetDateTime;

    let app_a = format!("a-{}", unique("eg"));
    let app_b = format!("z-{}", unique("eg"));
    let e = env_with(&[(&app_a, "public"), (&app_b, "public")], |l| {
        l.upload_unpacked_bytes = 512 * 1024;
        l.public_egress_budget_bytes = 200 * 1024;
    })
    .await;
    let blob = payload();
    for app in [&app_a, &app_b] {
        let archive = release(app, "r1", &[("index.html", b"hi"), ("media/blob.bin", &blob)]);
        assert_eq!(e.upload(app, archive).await.status, StatusCode::CREATED);
        assert_eq!(e.activate(app, "r1", 0).await.status, StatusCode::OK);
    }

    let host_a = app_host(&app_a);
    let host_b = app_host(&app_b);
    let seed = e
        .send(
            "GET",
            &host_a,
            "/media/blob.bin",
            &[("range", "bytes=0-1023")],
            vec![],
        )
        .await;
    assert_eq!(seed.status, StatusCode::PARTIAL_CONTENT);
    e.handle.flush().await;
    assert_eq!(persisted_bytes(&e, &app_a).await, Some(1024));

    let month = OffsetDateTime::now_utc().date();
    let month = month.replace_day(1).unwrap_or(month);
    let mut blocker = e.kernel.db.begin().await.expect("begin blocker tx");
    let locked_bytes: i64 =
        sqlx::query_scalar("SELECT bytes FROM public_egress WHERE app_id = $1 AND month = $2 FOR UPDATE")
            .bind(&app_a)
            .bind(month)
            .fetch_one(&mut *blocker)
            .await
            .expect("lock app_a public_egress row");
    assert_eq!(locked_bytes, 1024);

    for host in [&host_a, &host_b] {
        let resp = e
            .send(
                "GET",
                host,
                "/media/blob.bin",
                &[("range", "bytes=0-2047")],
                vec![],
            )
            .await;
        assert_eq!(resp.status, StatusCode::PARTIAL_CONTENT);
    }

    let started = std::time::Instant::now();
    e.handle
        .flush_fenced_within(None, Duration::from_millis(700))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "bounded flush must finish promptly"
    );
    assert_eq!(
        persisted_bytes(&e, &app_b).await,
        Some(2048),
        "writable app counter must flush even when an earlier app row stays locked"
    );

    blocker.rollback().await.expect("rollback blocker");
    assert_eq!(persisted_bytes(&e, &app_a).await, Some(1024));
}
