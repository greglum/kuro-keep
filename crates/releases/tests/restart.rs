//! Server startup closes uploads a restart interrupted (docs/OPERATIONS.md). Its own test binary:
//! startup closes every `staged` row, so it must not run beside other tests' uploads.

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use support::{env, release, unique};

#[tokio::test]
async fn startup_clears_staging_and_closes_interrupted_uploads() {
    let app = unique("s");
    let e = env(&[(&app, "public")]).await;
    let upload = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO releases (upload_id, app_id, release_id, state) VALUES ($1, $2, 'v1', 'staged')",
    )
    .bind(upload)
    .bind(&app)
    .execute(&e.kernel.db)
    .await
    .unwrap();
    let staging = &e.kernel.config.staging_dir;
    std::fs::write(staging.join("body.tmp"), b"partial").unwrap();
    std::fs::create_dir_all(staging.join("extract/assets")).unwrap();
    std::fs::write(staging.join("extract/assets/app.js"), b"js").unwrap();
    // A crash after the staged tree moved into artifacts/ but before it was marked validated.
    let placed = e.kernel.config.artifacts_dir.join(&app).join("v1");
    std::fs::create_dir_all(&placed).unwrap();
    std::fs::write(placed.join("index.html"), b"old").unwrap();

    // A staged release, its upload still open, cannot be activated.
    let early = e.activate(&app, "v1", 0).await;
    assert_eq!(early.json()["error"]["code"], "validation_failed");
    assert_eq!(e.active_release(&app).await, None);

    releases::init(e.kernel.clone()).await.unwrap();

    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0, "staging is empty");
    assert!(
        !placed.exists(),
        "the interrupted upload's placed files are removed"
    );
    let (state, reason): (String, Option<String>) =
        sqlx::query_as("SELECT state, reason FROM releases WHERE upload_id = $1")
            .bind(upload)
            .fetch_one(&e.kernel.db)
            .await
            .unwrap();
    assert_eq!(state, "rejected");
    assert_eq!(reason.as_deref(), Some("upload interrupted by a restart"));
    // The release id is free again.
    let again = e
        .upload(&app, release(&app, "v1", &[("index.html", b"<html></html>")]))
        .await;
    assert_eq!(again.status, StatusCode::CREATED, "{:?}", again.body);
}
