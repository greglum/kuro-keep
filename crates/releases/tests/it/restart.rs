//! Server startup closes uploads a restart interrupted (docs/OPERATIONS.md). Each fixture
//! runs against its own isolated database, so startup recovery only sees that test's rows.

#![allow(clippy::unwrap_used)]

use axum::http::StatusCode;
use kernel::audit::Actor;
use serde_json::json;
use uuid::Uuid;

use crate::support::{env, release, unique};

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

#[tokio::test]
async fn interrupted_cleanup_blocks_delayed_validation_and_retries_on_restart() {
    let app = unique("r");
    let e = env(&[(&app, "public")]).await;
    let reason = "upload interrupted by a restart";

    // Row 1 simulates a crash after startup committed its claim, before removing `artifacts/<app>/v1`.
    let claimed_with_files = uuid::Uuid::new_v4();
    // Row 2 simulates a crash after removing `artifacts/<app>/v2`, before marking `rejected`.
    let claimed_without_files = uuid::Uuid::new_v4();
    for (upload_id, rel) in [(claimed_with_files, "v1"), (claimed_without_files, "v2")] {
        sqlx::query(
            "INSERT INTO releases (upload_id, app_id, release_id, state, reason) \
             VALUES ($1, $2, $3, 'staged', $4)",
        )
        .bind(upload_id)
        .bind(&app)
        .bind(rel)
        .bind(reason)
        .execute(&e.kernel.db)
        .await
        .expect("insert claimed interrupted row");
    }
    let placed_v1 = e.kernel.config.artifacts_dir.join(&app).join("v1");
    std::fs::create_dir_all(&placed_v1).expect("create placed v1 dir");
    std::fs::write(placed_v1.join("index.html"), b"old").expect("write placed v1 file");

    // Delayed validation from either interrupted upload must not transition to `validated`.
    for (upload_id, rel) in [(claimed_with_files, "v1"), (claimed_without_files, "v2")] {
        let event = Actor::Cli.success("release.upload", ("app", &app), json!({"release": rel}));
        let validated = releases::mark_validated(&e.kernel.db, upload_id, event)
            .await
            .expect("execute production validation");
        assert!(!validated, "claimed row must block delayed production validation");
        let state: String = sqlx::query_scalar("SELECT state FROM releases WHERE upload_id = $1")
            .bind(upload_id)
            .fetch_one(&e.kernel.db)
            .await
            .expect("read claimed row state");
        assert_eq!(state, "staged");
    }
    assert_eq!(success_audits(&e.kernel.db, &app).await, 0);

    // While still in `(state='staged', reason=INTERRUPTED_REASON)`, `releases_app_release` blocks
    // re-uploading either release id until cleanup completes.
    for rel in ["v1", "v2"] {
        let blocked = e
            .upload(&app, release(&app, rel, &[("index.html", b"<html></html>")]))
            .await;
        assert_eq!(blocked.status, StatusCode::CONFLICT, "{:?}", blocked.body);
    }

    // Next startup resumes cleanup for claimed rows, deletes any remaining files, and marks them `rejected`.
    releases::init(e.kernel.clone())
        .await
        .expect("restart reconciliation succeeds");

    assert!(
        !placed_v1.exists(),
        "claimed interrupted upload files are removed on retry"
    );
    for upload_id in [claimed_with_files, claimed_without_files] {
        let (state, stored_reason): (String, Option<String>) =
            sqlx::query_as("SELECT state, reason FROM releases WHERE upload_id = $1")
                .bind(upload_id)
                .fetch_one(&e.kernel.db)
                .await
                .expect("fetch reconciled row");
        assert_eq!(state, "rejected");
        assert_eq!(stored_reason.as_deref(), Some(reason));
    }

    // Both release ids are free for re-upload once reconciliation finishes.
    for rel in ["v1", "v2"] {
        let ok = e
            .upload(&app, release(&app, rel, &[("index.html", b"<html></html>")]))
            .await;
        assert_eq!(ok.status, StatusCode::CREATED, "{:?}", ok.body);
    }
}

#[tokio::test]
async fn upload_validation_rolls_back_when_audit_insert_fails() {
    let app = unique("r");
    let e = env(&[(&app, "public")]).await;
    let db = &e.kernel.db;
    let placed = e.kernel.config.artifacts_dir.join(&app).join("v1");

    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION reject_upload_audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.action = 'release.upload' AND NEW.outcome = 'success' THEN
                 RAISE EXCEPTION 'test rejects successful release upload audit';
             END IF;
             RETURN NEW;
         END;
         $$;
         DROP TRIGGER IF EXISTS reject_upload_audit ON audit_events;
         CREATE TRIGGER reject_upload_audit BEFORE INSERT ON audit_events FOR EACH ROW
         EXECUTE FUNCTION reject_upload_audit()",
    )
    .execute(db)
    .await
    .unwrap();

    let failed = e
        .upload(&app, release(&app, "v1", &[("index.html", b"<html></html>")]))
        .await;
    assert_eq!(
        failed.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{:?}",
        failed.body
    );
    let (upload_id, state): (Uuid, String) =
        sqlx::query_as("SELECT upload_id, state FROM releases WHERE app_id = $1 AND release_id = 'v1'")
            .bind(&app)
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(state, "staged");
    assert!(placed.is_dir());
    assert_eq!(success_audits(db, &app).await, 0);

    sqlx::raw_sql("DROP TRIGGER reject_upload_audit ON audit_events; DROP FUNCTION reject_upload_audit()")
        .execute(db)
        .await
        .unwrap();

    releases::init(e.kernel.clone()).await.unwrap();
    assert!(!placed.exists());
    let state: String = sqlx::query_scalar("SELECT state FROM releases WHERE upload_id = $1")
        .bind(upload_id)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(state, "rejected");

    let retried = e
        .upload(&app, release(&app, "v1", &[("index.html", b"<html></html>")]))
        .await;
    assert_eq!(retried.status, StatusCode::CREATED, "{:?}", retried.body);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM releases WHERE app_id = $1 AND release_id = 'v1' AND upload_id <> $2",
    )
    .bind(&app)
    .bind(upload_id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(state, "validated");
    assert_eq!(success_audits(db, &app).await, 1);
}

async fn success_audits(db: &sqlx::PgPool, app: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'release.upload' AND target_id = $1 AND outcome = 'success'",
    )
    .bind(app)
    .fetch_one(db)
    .await
    .unwrap()
}
