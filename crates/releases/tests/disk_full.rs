//! A storage write that fails partway through an upload's extraction. Its own test binary: it
//! lowers the process file-size limit (`RLIMIT_FSIZE`), which every file write in the process
//! obeys. A write past that limit fails with `EFBIG`, the portable way to fail a real write
//! without root or a small volume; the server treats it like a full disk (`staging_failed`).

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use rustix::process::{Resource, Rlimit, Signal, getrlimit, setrlimit};
use support::{env, release, unique};
use tokio::signal::unix::{SignalKind, signal};

#[tokio::test]
async fn a_storage_write_failure_mid_extraction_leaves_nothing_and_frees_the_release_id() {
    let app = unique("f");
    let e = env(&[(&app, "public")]).await;
    // Zeros compress well, so the received archive stays under the limit and only the extracted
    // 64 KiB file crosses it.
    let big = vec![0u8; 64 * 1024];
    let files: &[(&str, &[u8])] = &[("index.html", b"<html></html>"), ("big.bin", &big)];
    let archive = release(&app, "v1", files);
    assert!(archive.len() < 16 * 1024);

    // Without a handler, a write past the limit kills the process (SIGXFSZ) instead of failing.
    let _xfsz = signal(SignalKind::from_raw(Signal::XFSZ.as_raw())).unwrap();
    let before = getrlimit(Resource::Fsize);
    let limited = Rlimit {
        current: Some(16 * 1024),
        maximum: before.maximum,
    };
    setrlimit(Resource::Fsize, limited).unwrap();
    let failed = e.upload(&app, archive.clone()).await;
    setrlimit(Resource::Fsize, before).unwrap();

    assert_eq!(
        failed.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{:?}",
        failed.body
    );
    assert_eq!(failed.json()["error"]["code"], "storage_pressure");
    let staging = &e.kernel.config.staging_dir;
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0, "staging is empty");
    assert!(!e.kernel.config.artifacts_dir.join(&app).join("v1").exists());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM releases WHERE app_id = $1")
        .bind(&app)
        .fetch_one(&e.kernel.db)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a server-side write failure records no release row");

    let again = e.upload(&app, archive).await;
    assert_eq!(again.status, StatusCode::CREATED, "{:?}", again.body);
}
