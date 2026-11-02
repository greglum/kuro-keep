//! The release list dates the live release from its latest activation (MW_TEST_DATABASE_URL).

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use serde_json::Value;
use support::{env, release, unique};

fn since(list: &Value, rel: &str) -> Value {
    let items = list["items"].as_array().unwrap();
    items.iter().find(|i| i["release"] == rel).unwrap()["active_since"].clone()
}

#[tokio::test]
async fn active_since_follows_a_rollback() {
    let app = unique("t");
    let e = env(&[(&app, "public")]).await;
    for rel in ["r1", "r2"] {
        let archive = release(&app, rel, &[("index.html", b"<html></html>")]);
        assert_eq!(e.upload(&app, archive).await.status, StatusCode::CREATED);
    }
    assert_eq!(e.activate(&app, "r1", 0).await.status, StatusCode::OK);
    assert_eq!(e.activate(&app, "r2", 1).await.status, StatusCode::OK);
    let list = e.releases(&app).await;
    assert!(
        since(&list, "r2").is_i64() && since(&list, "r1").is_null(),
        "{list}"
    );

    // Rollback: r1 is dated from now, not from its first activation, which still gates
    // `/_r/r1/` serving.
    assert_eq!(e.activate(&app, "r1", 2).await.status, StatusCode::OK);
    let (moved, first_kept): (bool, bool) = sqlx::query_as(
        "SELECT last_activated_at > activated_at, activated_at IS NOT NULL
           FROM releases WHERE app_id = $1 AND release_id = 'r1'",
    )
    .bind(&app)
    .fetch_one(&e.kernel.db)
    .await
    .unwrap();
    assert!(moved && first_kept);
    let list = e.releases(&app).await;
    assert!(
        since(&list, "r1").is_i64() && since(&list, "r2").is_null(),
        "{list}"
    );
}
