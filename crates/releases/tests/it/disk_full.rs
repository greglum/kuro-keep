//! A storage write that fails partway through an upload's extraction. It lowers the process
//! file-size limit (`RLIMIT_FSIZE`), which every file write in the process obeys, under an
//! exclusive fixture lock so concurrent tests in this binary never race the lowered limit.
//! A write past that limit fails with `EFBIG`, the portable way to fail a real write without
//! root or a small volume; the server treats it like a full disk (`staging_failed`).

#![allow(clippy::unwrap_used)]

use axum::http::StatusCode;
use rustix::process::{Resource, Rlimit, Signal, getrlimit, setrlimit};
use tokio::signal::unix::{SignalKind, signal};

use crate::support::{env_exclusive, release, unique};

struct FsizeGuard(Rlimit);

impl FsizeGuard {
    fn lower(bytes: u64) -> Self {
        let before = getrlimit(Resource::Fsize);
        let limited = Rlimit {
            current: Some(bytes),
            maximum: before.maximum,
        };
        setrlimit(Resource::Fsize, limited).unwrap();
        Self(before)
    }
}

impl Drop for FsizeGuard {
    fn drop(&mut self) {
        let _ = setrlimit(
            Resource::Fsize,
            Rlimit {
                current: self.0.current,
                maximum: self.0.maximum,
            },
        );
    }
}

#[tokio::test]
async fn a_storage_write_failure_mid_extraction_leaves_nothing_and_frees_the_release_id() {
    let app = unique("f");
    let (e, _exclusive) = env_exclusive(&[(&app, "public")]).await;
    // Zeros compress well, so the received archive stays under the limit and only the extracted
    // 64 KiB file crosses it.
    let big = vec![0u8; 64 * 1024];
    let files: &[(&str, &[u8])] = &[("index.html", b"<html></html>"), ("big.bin", &big)];
    let archive = release(&app, "v1", files);
    assert!(archive.len() < 16 * 1024);

    // Without a handler, a write past the limit kills the process (SIGXFSZ) instead of failing.
    let _xfsz = signal(SignalKind::from_raw(Signal::XFSZ.as_raw())).unwrap();
    let failed = {
        let _fsize = FsizeGuard::lower(16 * 1024);
        e.upload(&app, archive.clone()).await
    };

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
