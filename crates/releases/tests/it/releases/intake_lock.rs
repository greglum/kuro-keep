use std::time::Duration;

use axum::{body::Body, http::StatusCode};
use kernel::Code;
use rustix::fs::FlockOperation;

use super::{env, site, unique};

#[tokio::test]
async fn cli_stage_refuses_while_http_body_is_arriving_and_succeeds_after() {
    let app = unique("c");
    let e = env(&[(&app, "public")]).await;
    let v1 = site(&app, "v1");
    let dir = tempfile::tempdir().unwrap();
    let v2_path = dir.path().join("v2.tar.gz");
    std::fs::write(&v2_path, site(&app, "v2")).unwrap();

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let upload = e.upload_body(&app, Body::from_stream(stream));
    let probe = async {
        let staging = e.kernel.config.staging_dir.clone();
        tx.send(Ok(v1[..100].to_vec().into())).await.unwrap();
        let mut started = false;
        for _ in 0..500 {
            started = std::fs::read_dir(&staging).unwrap().flatten().any(|f| {
                f.file_name().to_string_lossy().ends_with(".archive")
                    && f.metadata().is_ok_and(|m| m.len() > 0)
            });
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started, "HTTP upload never started writing to staging");

        let err = releases::stage_file(&e.kernel, &app, &v2_path).await.unwrap_err();
        assert_eq!(err.code, Code::Overloaded, "{err:?}");
        let v2_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM releases WHERE app_id = $1 AND release_id = 'v2'")
                .bind(&app)
                .fetch_one(&e.kernel.db)
                .await
                .unwrap();
        assert_eq!(v2_rows, 0);

        tx.send(Ok(v1[100..].to_vec().into())).await.unwrap();
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, probe);
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);

    let staged = releases::stage_file(&e.kernel, &app, &v2_path).await.unwrap();
    assert_eq!(staged["release"], "v2");
    assert_eq!(staged["state"], "validated");
}

#[tokio::test]
async fn http_upload_refuses_while_cli_holds_intake_lock_and_concurrent_http_bodies_overlap() {
    let app = unique("h");
    let e = env(&[(&app, "public")]).await;

    let lock_path = e.kernel.config.artifacts_dir.join(".intake.lock");
    let cli_lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    rustix::fs::flock(&cli_lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    let busy = e.upload(&app, site(&app, "v0")).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE, "{:?}", busy.body);
    assert_eq!(busy.json()["error"]["code"], "overloaded");
    assert_eq!(
        std::fs::read_dir(&e.kernel.config.staging_dir).unwrap().count(),
        0
    );
    drop(cli_lock);

    let archive1 = site(&app, "v1");
    let archive2 = site(&app, "v2");
    let (tx1, rx1) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
    let (tx2, rx2) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
    let s1 = futures::stream::unfold(rx1, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let s2 = futures::stream::unfold(rx2, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let upload1 = e.upload_body(&app, Body::from_stream(s1));
    let upload2 = e.upload_body(&app, Body::from_stream(s2));

    let driver = async {
        let staging = e.kernel.config.staging_dir.clone();
        tx1.send(Ok(archive1[..100].to_vec().into())).await.unwrap();
        tx2.send(Ok(archive2[..100].to_vec().into())).await.unwrap();

        let archive_count = || {
            std::fs::read_dir(&staging)
                .unwrap()
                .flatten()
                .filter(|f| {
                    f.file_name().to_string_lossy().ends_with(".archive")
                        && f.metadata().is_ok_and(|m| m.len() > 0)
                })
                .count()
        };
        let mut both_arriving = false;
        for _ in 0..500 {
            if archive_count() == 2 {
                both_arriving = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            both_arriving,
            "expected two concurrent HTTP archives receiving under shared intake lock"
        );

        tx1.send(Ok(archive1[100..].to_vec().into())).await.unwrap();
        drop(tx1);

        let mut first_finished = false;
        for _ in 0..500 {
            if archive_count() == 1
                && let Ok(lock) = std::fs::File::open(&staging)
                && rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok()
            {
                first_finished = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            first_finished,
            "first upload did not release staging lock and archive file"
        );

        tx2.send(Ok(archive2[100..].to_vec().into())).await.unwrap();
        drop(tx2);
    };

    let (r1, r2, ()) = tokio::join!(upload1, upload2, driver);
    assert_eq!(r1.status, StatusCode::CREATED, "{:?}", r1.body);
    assert_eq!(r2.status, StatusCode::CREATED, "{:?}", r2.body);
}
