//! Release retention against a real PostgreSQL (MW_TEST_DATABASE_URL).

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use support::{app_host, env, release, unique};

#[tokio::test]
async fn prune_removes_files_and_manifests_of_long_retired_releases_only() {
    let app = unique("t");
    let e = env(&[(&app, "public")]).await;
    for rel in ["old", "recent", "live"] {
        let index = format!("<html>{rel}</html>");
        let archive = release(&app, rel, &[("index.html", index.as_bytes())]);
        assert_eq!(e.upload(&app, archive).await.status, StatusCode::CREATED);
    }
    assert_eq!(e.activate(&app, "live", 0).await.status, StatusCode::OK);
    for rel in ["old", "recent"] {
        assert_eq!(e.retire(&app, rel).await.status, StatusCode::OK);
    }
    sqlx::query(
        "UPDATE releases SET retired_at = now() - interval '31 days' WHERE app_id = $1 AND release_id = 'old'",
    )
    .bind(&app)
    .execute(&e.kernel.db)
    .await
    .unwrap();
    releases::prune(&e.kernel).await;
    let dir = e.kernel.config.artifacts_dir.join(&app);
    assert!(!dir.join("old").exists());
    assert!(dir.join("recent/index.html").exists());
    assert!(dir.join("live/index.html").exists());
    assert_eq!(e.get(&app_host(&app), "/").await.body, "<html>live</html>");
    // The long-retired row stays for history and keeps its id claimed, without its manifest.
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT release_id, state, manifest IS NULL FROM releases WHERE app_id = $1 ORDER BY 1",
    )
    .bind(&app)
    .fetch_all(&e.kernel.db)
    .await
    .unwrap();
    let want = [
        ("live", "validated", false),
        ("old", "retired", true),
        ("recent", "retired", false),
    ];
    assert_eq!(rows, want.map(|(r, s, n)| (r.to_owned(), s.to_owned(), n)));
}
