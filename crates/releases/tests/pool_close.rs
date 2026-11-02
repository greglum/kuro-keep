//! The connections that carry a whole manifest close instead of going back to the pool, so a
//! pooled connection never keeps an 8 MiB buffer (MW_TEST_DATABASE_URL). The test pool has no
//! `min_connections`, so a closed connection is not replaced and the pool shrinks by one.

#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use sqlx::PgPool;
use support::{app_host, env, release, unique};

/// Leave `n` idle connections, so the next request reuses them rather than opening more.
async fn warm(db: &PgPool, n: usize) -> u32 {
    let mut held = Vec::new();
    for _ in 0..n {
        held.push(db.acquire().await.unwrap());
    }
    drop(held);
    assert!(settle(db, |idle, size| idle == size as usize).await);
    db.size()
}

/// Wait (bounded) until the pool's idle count and size satisfy `ok`; the pool returns and closes
/// connections on spawned tasks.
async fn settle(db: &PgPool, ok: impl Fn(usize, u32) -> bool) -> bool {
    for _ in 0..100 {
        if ok(db.num_idle(), db.size()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn upload_and_manifest_load_connections_close_instead_of_returning() {
    let app = unique("t");
    let e = env(&[(&app, "public")]).await;
    let db = &e.kernel.db;

    let before = warm(db, 4).await;
    let archive = release(&app, "r1", &[("index.html", b"<html></html>")]);
    assert_eq!(e.upload(&app, archive).await.status, StatusCode::CREATED);
    assert!(
        settle(db, |idle, size| size == before - 1 && idle == size as usize).await,
        "the upload's insert connection went back to the pool: size {} (was {before})",
        db.size()
    );

    assert_eq!(e.activate(&app, "r1", 0).await.status, StatusCode::OK);
    let before = warm(db, 4).await;
    // The first file served loads the manifest (a cache miss); activation does not.
    assert_eq!(e.get(&app_host(&app), "/").await.status, StatusCode::OK);
    assert!(
        settle(db, |idle, size| size == before - 1 && idle == size as usize).await,
        "the manifest load's connection went back to the pool: size {} (was {before})",
        db.size()
    );
}
