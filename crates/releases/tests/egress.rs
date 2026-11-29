//! Streaming public egress accounting against PostgreSQL (MW_TEST_DATABASE_URL):
//! aborted responses refund reserved `in_flight` bytes, partial reads commit only yielded bytes,
//! and concurrent `in_flight` reservations still cap parallel transfer bursts.

mod support;

use axum::http::StatusCode;
use http_body_util::BodyExt;
use support::{Env, app_host, env_with, release, unique};

const BLOB_BYTES: usize = 100 * 1024;
static SETUP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn payload() -> Vec<u8> {
    (0..BLOB_BYTES).map(|i| (i % 251) as u8).collect()
}

async fn setup(budget: u64) -> (Env, String, String) {
    // Serialize `releases::init` startup cleanup and fixture upload across parallel tests
    // sharing one per-binary database.
    let _guard = SETUP_LOCK.lock().await;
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
